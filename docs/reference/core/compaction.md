---
title: Compaction
description: Automatic and manual conversation compaction into structured summaries.
---

Conversation compaction shrinks older turns into a structured `<compaction-summary>` message when a long session approaches the model context window, while preserving recent turns verbatim and keeping critical state deterministic.

Each compaction pass runs through these steps:

1. Trigger automatically when context usage crosses the threshold (when `[compaction].enabled = true` and the high-water breaker is clear), or manually via `/compact`.
2. Run `PreCompact` hooks to gather optional guidance.
3. Walk backward to find a safe user-turn cut point.
4. Rebuild active on-demand skills (`<active-skills>`) and recent subagent outputs (`<subagent-outputs>`).
5. Dispatch `compaction/compact` to the active compaction plugin.
6. Persist the new `compactions` epoch and refresh the system prompt (re-applying pinned skills and `SessionStart` context).

## Triggers

Compaction runs either automatically or on demand:

- **Automatic**: Controlled by `[compaction]` in `config.toml` (see [Configuration] for fields and defaults). After a turn finishes, `ox` checks latest-turn context usage against the effective threshold:

  ```text
  min(window * auto_compact_pct / 100, window - reserve_tokens)
  ```

  When `[compaction].enabled = false`, automatic compaction is disabled while manual `/compact` remains available.

  During automatic compaction, `ox` retries transient plugin failures up to `[compaction].max_attempts` times with cancellable short backoff (`1s`, `2s`, capped) while reporting progress in the TUI working spinner (`Compacting context...`, then `Compacting context (attempt N/M)...`).

  To prevent tight compaction loops when context remains near the limit, `ox` enforces a per-run high-water circuit breaker:

  - **Exhausted retries**: If all configured attempts fail, `ox` emits an error notice (in the TUI transcript or on `stderr` in `ox run`) and pauses further automatic compaction until usage drops below the threshold or you run `/compact`.
  - **High-water post-compaction usage**: If the turn immediately following automatic compaction still reports usage at or above the threshold, `ox` emits a warning noting fixed prompt or tool overhead or a low threshold and pauses further automatic compaction until usage drops below the threshold or you run `/compact`.

- **Manual**: Run `/compact [focus]` in the TUI at any time. Optional `focus` text is forwarded to the active compaction plugin as user focus instructions.

See [Commands] for slash command usage.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a split index `(to_summarize, to_keep)`:

- Each message is estimated at `1` token per CJK, Hangul, Kana, or fullwidth character and `chars / 4` tokens for all other characters, plus `256` tokens per attachment.
- `ox` accumulates at least `keep_recent_tokens` of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary (`index > 0`), so `ToolCall` / `ToolResult` pairs are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

Critical session state is reconstructed deterministically alongside the model-generated summary:

- **System prompt (`Request.system`)**: Refreshed from disk on compaction and sent outside the compacted message history, keeping system prompt sections, `AGENTS.md`, `always` skills, pinned profile skills, and `SessionStart` hook context current without duplicating startup context inside conversation messages.

- **Active on-demand skills (`<active-skills>`)**: Rebuilt and passed to the compaction plugin via `active_skills`:

  1. Collects skill names from `load_skill` tool calls, `<skill name="...">` tags, and any prior `<active-skills>` block, then reloads their bodies from disk (skipping `always` skills and pinned skills already injected into the system prompt).
  2. Formats the reloaded bodies within a `16,000`-character budget (`MAX_PRESERVED_SKILLS_CHARS`) using fair water-filling allocation.
  3. Keeps small skills intact, truncates oversized skills with `\n[truncated]`, and records skills whose allocated budget falls below `64` characters as `load_skill("<name>")` pointers.
  4. Resets `loaded_skills` after compaction so `on-files` and `on-tools` skills re-fire when matching activity recurs.

- **Recent subagent outputs (`<subagent-outputs>`)**: Rebuilt and passed to the compaction plugin via `subagent_outputs`:

  1. Collects prior `<subagent ...>` entries from any earlier summary together with successful, non-empty `invoke_subagent` tool results in the compacted prefix.
  2. Retains at most the `3` most recent outputs (`MAX_PRESERVED_SUBAGENT_OUTPUTS`) within an `8,000`-character budget (`MAX_PRESERVED_SUBAGENT_CHARS`) using fair water-filling allocation, truncating oversized outputs with `\n[truncated]`.
  3. Formats each entry as `<subagent [profile="..."] task="...">...</subagent>` with XML-escaped attributes.

## Plugin Dispatch and Customization

`ox-core` delegates summarization to the active compaction plugin via `compaction/compact`, forwarding:

- The compacted message prefix and any prior summary.
- The workspace `cwd` and trust status (`trusted`).
- Configured prompt overrides (`[compaction].prompt_file`, `[compaction].prompt`, and `[compaction].compact_prompt_append`).
- Optional user focus and `PreCompact` hook guidance.
- The formatted `<active-skills>` and `<subagent-outputs>` blocks.

Before persisting or inserting the returned summary into active history, `ox-core` ensures the `<compaction-summary>` framing is present and keeps the plugin's returned summary body intact. Each compaction plugin (such as `ox-plugin-compaction`) owns how it preserves or summarizes the forwarded `<active-skills>` and `<subagent-outputs>` blocks.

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
