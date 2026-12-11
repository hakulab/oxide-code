---
title: Compaction
description: Automatic and manual conversation compaction into structured summaries.
---

Conversation compaction shrinks older turns into a structured `<compaction-summary>` message when a long session approaches the model context window, while preserving recent turns verbatim and keeping critical state deterministic.

Each compaction pass runs through six steps:

1. Trigger automatically when context usage crosses the threshold, or manually via `/compact`.
2. Run `PreCompact` hooks to gather optional guidance.
3. Walk backward to find a safe user-turn cut point.
4. Rebuild active on-demand skills (`<active-skills>`).
5. Dispatch `compaction/compact` to the active compaction plugin.
6. Persist the new `compactions` epoch and refresh the system prompt.

## Triggers

Compaction runs either automatically or on demand:

- **Automatic**: Controlled by `[compaction]` in `config.toml` (`enabled = true` by default). After a turn finishes, `ox` checks latest-turn context usage against the effective threshold (defaults: `auto_compact_pct = 85`, `reserve_tokens = 16384`):

  ```text
  min(window * auto_compact_pct / 100, window - reserve_tokens)
  ```

- **Manual**: Run `/compact [focus]` in the TUI at any time. Optional `focus` text is forwarded to the active compaction plugin as user focus instructions.

See [Configuration] for the full `[compaction]` schema and [Commands] for slash command usage.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a split index `(to_summarize, to_keep)`:

- Each message is estimated at `chars / 4` tokens plus `256` tokens per attachment.
- `ox` accumulates at least `keep_recent_tokens` (default `20000`) of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary (`index > 0`), so `ToolCall` / `ToolResult` pairs are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

Critical session state is reconstructed deterministically alongside the model-generated summary:

- **System prompt (`Request.system`)**: Refreshed from disk on compaction and sent outside the compacted message history, keeping system prompt sections, `AGENTS.md`, project memory index, and `always` skills current.

- **Active on-demand skills (`<active-skills>`)**: Rebuilt and passed to the compaction plugin via `active_skills`:

  1. Collects skill names from `load_skill` tool calls, `<skill name="...">` tags, and any prior `<active-skills>` block, then reloads their bodies from disk (skipping `always` skills).
  2. Formats the reloaded bodies within a `16,000`-character budget (`MAX_PRESERVED_SKILLS_CHARS`) using fair water-filling allocation.
  3. Keeps small skills intact, truncates oversized skills with `\n[truncated]`, and records skills whose allocated budget falls below `64` characters as `load_skill("<name>")` pointers.
  4. Resets `loaded_skills` after compaction so `on_files` and `on_tools` skills re-fire when matching activity recurs.

## Plugin Dispatch and Customization

`ox-core` delegates summarization to the active compaction plugin via `compaction/compact`, forwarding:

- The compacted message prefix and any prior summary.
- The workspace `cwd`.
- Configured prompt overrides (`[compaction].prompt_file` and `[compaction].prompt`).
- Optional user focus and `PreCompact` hook guidance.
- The formatted `<active-skills>` block.

Before persisting or inserting the returned summary into active history, `ox-core` ensures the `<compaction-summary>` framing is present.

When no compaction plugin is available, manual `/compact` returns an unavailable error, and automatic compaction logs a warning and continues without compacting.

The official [`ox-plugin-compaction`][ox-plugin-compaction] plugin is auto-enabled when installed and handles tool-output budgeting, file tracking, incremental merge prompts, and prompt resolution.

Additional customization hooks into the same pipeline:

- **Runtime focus**: `/compact <focus>` forwards user focus instructions in `compaction/compact`.
- **Hooks**: `PreCompact` command hooks can supply extra compaction guidance. See [Hooks].
- **Custom compaction plugin**: Any plugin advertising `"compaction": true` and handling `compaction/compact` can replace `ox-plugin-compaction`. See [Plugin Methods].

## Non-Destructive Session History

Compaction appends a boundary record to the SQLite `compactions` table while leaving all original rows in `messages` intact.

Session resume loads the latest compaction summary followed by messages after that boundary, and `/rewind` and `/fork` continue to operate cleanly across compaction boundaries. See [Sessions] for the SQLite schema and rewind semantics.

[Commands]: ../tui/commands.md
[Configuration]: configuration.md#compaction
[Hooks]: ../extensions/hooks.md
[ox-plugin-compaction]: ../../../plugins/ox-plugin-compaction/README.md
[Plugin Methods]: ../extensions/plugin-methods.md#compactioncompact
[Sessions]: sessions.md
