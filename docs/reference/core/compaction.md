---
title: Compaction
description: Automatic and manual conversation compaction into structured summaries.
---

Conversation compaction shrinks older turns into a structured `<compaction-summary>` message when a long session approaches the model context window, while preserving recent turns verbatim and keeping critical state deterministic.

## Triggers

Compaction runs either automatically or on demand:

- **Automatic**: Controlled by `[compaction]` in `config.toml` (`enabled = true` by default). After a turn finishes, `ox` checks latest-turn context usage against the effective threshold `min(window * auto_compact_pct / 100, window - reserve_tokens)` (defaults: `auto_compact_pct = 85`, `reserve_tokens = 16384`).
- **Manual**: Run `/compact [focus]` in the TUI at any time. Optional `focus` text is appended to the summarizer input as user focus instructions.

See [Configuration](configuration.md#compaction) for the full `[compaction]` schema and [Commands](../tui/commands.md) for slash command usage.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a split index `(to_summarize, to_keep)`:

- Each message is estimated at `chars / 4` tokens plus `256` tokens per attachment.
- `ox` accumulates at least `keep_recent_tokens` (default `20000`) of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary (`index > 0`), so `ToolCall` / `ToolResult` pairs are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

Critical session state is reconstructed deterministically alongside the model-generated summary:

- **System prompt (`Request.system`)**: Refreshed from disk on compaction and sent outside the compacted message history, keeping system prompt sections, `AGENTS.md`, project memory index, and `always` skills current.
- **Active on-demand skills (`<active-skills>`)**: `ox` collects skill names from `load_skill` tool calls, `<skill name="...">` tags, and any prior `<active-skills>` block, reloads their bodies from disk (skipping `always` skills), formats them within a `16,000`-character budget (`MAX_PRESERVED_SKILLS_CHARS`) using fair water-filling allocation, and passes the block to the compaction plugin via `active_skills`. Small skills stay intact while oversized skills are truncated with `\n[truncated]`, and skills whose allocated budget falls below `64` characters are recorded as `load_skill("<name>")` pointers. After compaction, `loaded_skills` is reset so `on_files` and `on_tools` skills re-fire when matching activity recurs.
- **Tool outputs in the summarizer transcript**: `ox-plugin-compaction` allocates a `64,000`-character shared budget across `ToolResult` bodies via fair water-filling allocation, keeping small outputs intact and truncating oversized outputs with `\n[truncated]`.
- **File tracking (`<modified-files>` and `<read-files>`)**: `ox-plugin-compaction` extracts modified files (`write`, `edit`, `multi_edit`, `patch`, `apply_patch`) and read files (`read`, `view`, `read_file`) directly from tool calls in the compacted prefix, merges them with any prior summary lists, and omits paths present in `<modified-files>` from `<read-files>`.

## Plugin Dispatch and Customization

`ox-core` delegates summarization to the active compaction plugin via `compaction/compact`, forwarding the compacted prefix, any prior summary, workspace `cwd`, configured prompt overrides, optional focus and `PreCompact` hook guidance, and the formatted `<active-skills>` block. The official [`ox-plugin-compaction`](../extensions/official-plugins.md#ox-plugin-compaction) plugin ([crate README](../../../plugins/ox-plugin-compaction/README.md)) is auto-enabled when installed and wraps its response in `<compaction-summary>...</compaction-summary>`, and `ox-core` ensures the `<compaction-summary>` framing is present before persisting or inserting the summary into active history.

When no compaction plugin is available, manual `/compact` returns an unavailable error, and automatic compaction logs a warning and continues without compacting.

When a later compaction sees a leading `<compaction-summary>`, `ox-plugin-compaction` switches to an incremental merge prompt so the summary updates across cycles while dropping obsolete details.

`ox-plugin-compaction` resolves its system prompt in precedence order (highest to lowest):

1. `<cwd>/.ox/prompts/compact.md`
2. `[compaction].prompt_file` (relative paths resolve against `<cwd>`)
3. `[compaction].prompt`
4. Default initial or incremental template

Custom compaction prompts support [Template Placeholders](system-prompt.md#template-placeholders) (`{{default}}`, `{{cwd}}`, and `{{model}}`).

Additional customization hooks into the same pipeline:

- **Runtime focus**: `/compact <focus>` appends user focus instructions to the summarizer transcript.
- **Hooks**: `PreCompact` command hooks can supply extra compaction guidance. See [Hooks](../extensions/hooks.md).
- **Custom compaction plugin**: Any plugin advertising `"compaction": true` and handling `compaction/compact` can replace `ox-plugin-compaction`. See [Plugin Protocol](../extensions/plugin-protocol.md#compactioncompact).

## Non-Destructive Session History

Compaction appends a boundary record to the SQLite `compactions` table while leaving all original rows in `messages` intact.

Session resume loads the latest compaction summary followed by messages after that boundary, and `/rewind` and `/fork` continue to operate cleanly across compaction boundaries. See [Sessions](sessions.md) for the SQLite schema and rewind semantics.
