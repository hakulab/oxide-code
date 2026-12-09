---
title: Compaction
description: Automatic and manual conversation compaction into structured summaries.
---

Conversation compaction shrinks older turns into a structured `<compaction-summary>` message when a long session approaches the model context window, while preserving recent turns verbatim and keeping core session state deterministic. `ox-core` manages triggers, cut points, state preservation, and session boundaries, delegating summarization itself to an out-of-process compaction plugin such as [`ox-plugin-compaction`](../../../plugins/ox-plugin-compaction/README.md).

## Triggers

Compaction runs either automatically or on demand:

- **Automatic**: Controlled by `[compaction]` in `config.toml` (`enabled = true` by default). After a turn finishes, `ox` checks latest-turn context usage against the effective threshold `min(window * auto_compact_pct / 100, window - reserve_tokens)` (defaults: `auto_compact_pct = 85`, `reserve_tokens = 16384`).
- **Manual**: Run `/compact [focus]` in the TUI at any time. Optional `focus` text is forwarded to the active compaction plugin as user focus instructions.

See [Configuration](configuration.md#compaction) for the full `[compaction]` schema and [Commands](../tui/commands.md) for slash command usage.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a split index `(to_summarize, to_keep)`:

- Each message is estimated at `chars / 4` tokens plus `256` tokens per attachment.
- `ox` accumulates at least `keep_recent_tokens` (default `20000`) of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary (`index > 0`), so `ToolCall` / `ToolResult` pairs are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

`ox-core` reconstructs critical session state deterministically alongside the plugin-generated summary:

- **System prompt (`Request.system`)**: Refreshed from disk on compaction and sent outside the compacted message history, keeping system prompt sections, `AGENTS.md`, project memory index, and `always` skills current.
- **Active on-demand skills (`<active-skills>`)**: `ox` collects skill names from `load_skill` tool calls, `<skill name="...">` tags, and any prior `<active-skills>` block, reloads their bodies from disk (skipping `always` skills), formats them within a `16,000`-character budget (`MAX_PRESERVED_SKILLS_CHARS`) using fair water-filling allocation, and passes the block to the compaction plugin via `active_skills`. Small skills stay intact while oversized skills are truncated with `\n[truncated]`, and skills whose allocated budget falls below `64` characters are recorded as `load_skill("<name>")` pointers. After compaction, `loaded_skills` is reset so `on_files` and `on_tools` skills re-fire when matching activity recurs.

## Plugin Dispatch and Customization

`ox-core` delegates summarization to the active compaction plugin via [`compaction/compact`](../extensions/plugin-protocol.md#compactioncompact), forwarding the compacted prefix (`messages`), any prior summary (`previous_summary`), workspace `cwd`, configured prompt overrides (`prompt_file` and `prompt_override`), optional user `focus`, `PreCompact` `hook_guidance`, `trigger`, active `model`, and the formatted `<active-skills>` block (`active_skills`). If the plugin returns an unwrapped summary body, `ox-core` wraps it in `<compaction-summary>...</compaction-summary>` before persisting or inserting the summary into active history.

When no compaction plugin is available, manual `/compact` returns an unavailable error, and automatic compaction logs a warning and continues without compacting.

Compaction supports three core extension points:

- **Runtime focus**: `/compact <focus>` forwards user focus instructions to the compaction plugin in `focus`.
- **Hooks**: `PreCompact` command hooks supply extra compaction guidance in `hook_guidance`. See [Hooks](../extensions/hooks.md).
- **Custom compaction plugin**: Any plugin advertising `"compaction": true` and handling `compaction/compact` can replace the default plugin. See [Plugin Protocol](../extensions/plugin-protocol.md#compactioncompact).

For the shipped official plugin's summarization pipeline, tool-output budgeting, file tracking, prompt resolution, and configuration, see [`ox-plugin-compaction`](../../../plugins/ox-plugin-compaction/README.md) and [Official Plugins](../extensions/official-plugins.md).

## Non-Destructive Session History

Compaction appends a boundary record to the SQLite `compactions` table while leaving all original rows in `messages` intact.

Session resume loads the latest compaction summary followed by messages after that boundary, and `/rewind` and `/fork` continue to operate cleanly across compaction boundaries. See [Sessions](sessions.md) for the SQLite schema and rewind semantics.
