---
title: Compaction
description: Automatic and manual conversation compaction into structured summaries.
sidebar:
  order: 8
---

Conversation compaction shrinks older turns into a structured `<compaction-summary>` message when a long session approaches the model context window, while preserving recent turns verbatim and keeping critical state deterministic.

Each compaction pass runs through these steps:

```mermaid
---
config:
  flowchart:
    nodeSpacing: 18
    rankSpacing: 18
    padding: 6
    wrappingWidth: 200
---
flowchart TD
  Prep["1–4. Trigger, PreCompact, cut point & rebuild"] --> Plugin["5. Dispatch compaction/compact"]
  Plugin -->|Success| Wrap["6. Wrap, persist & refresh prompt"]
  Plugin -->|"Transient error (auto)"| Retry("Retries left?")
  Retry -->|"Yes (backoff)"| Plugin
  Retry -->|No| Breaker["Trip high-water breaker (pause auto)"]
  Wrap --> NextTurn("Next turn at threshold?")
  NextTurn -->|No| Ready(["Resume turns"])
  NextTurn -->|"Yes (auto)"| Breaker
```

1. Trigger automatically when context usage crosses the threshold (when `[compaction].enabled = true` and the high-water breaker is clear), or manually via `/compact`.
2. Run `PreCompact` hooks to gather optional guidance.
3. Walk backward to find a safe user-turn cut point.
4. Rebuild active on-demand skills (`<active-skills>`) and recent subagent outputs (`<subagent-outputs>`), and unwrap any prior `<compaction-summary>` envelope into plain `previous_summary` prose.
5. Dispatch `compaction/compact` to the active compaction plugin to summarize the older turns.
6. Wrap the returned plain summary prose together with `<active-skills>`, `<subagent-outputs>`, and any `<archived-transcript>` pointer into a single `<compaction-summary>` envelope, persist the new `compactions` epoch, and refresh the system prompt (re-applying pinned skills and `SessionStart` context).

## Triggers

### Automatic

Controlled by `[compaction]` in `config.toml` (see [Configuration] for fields and defaults). After a turn finishes, `ox` checks latest-turn context usage against the effective threshold:

```text
min(
  window * auto_compact_pct / 100,
  window - reserve_tokens,
  threshold_tokens
)
```

Setting `threshold_tokens = 0` disables the absolute token ceiling so only the percentage and reserve limits apply.

When `[compaction].enabled = false`, automatic compaction is disabled while manual `/compact` remains available.

During automatic compaction, `ox` retries transient plugin failures up to `[compaction].max_attempts` times with cancellable capped exponential backoff (see [`crates/ox-core/src/agent/compaction.rs`][agent-compaction-src]) while reporting progress in the TUI working spinner (`Compacting context...`, then `Compacting context (attempt N/M)...`).

To prevent tight compaction loops when context remains near the limit, `ox` enforces a per-run high-water circuit breaker:

- **Exhausted retries**: If all configured attempts fail, `ox` emits an error notice (in the TUI transcript or on `stderr` in `ox run`) and pauses further automatic compaction until usage drops below the threshold or you run `/compact`.
- **High-water post-compaction usage**: If the turn immediately following automatic compaction still reports usage at or above the threshold, `ox` emits a warning noting fixed prompt or tool overhead or a low threshold and pauses further automatic compaction until usage drops below the threshold or you run `/compact`.

### Idle

Set `[compaction].idle_timeout_secs` in `config.toml` (opt-in, default unset; recommended above your provider's prompt-cache TTL) to run automatic compaction during idle periods in the interactive TUI. Once idle time since the last user input or turn completion exceeds `idle_timeout_secs` and history exceeds `keep_recent_tokens`, `ox` runs compaction at most once per idle window and cancels immediately if you start typing or submit input.

### Manual

Run `/compact [focus]` in the TUI at any time (see [Commands]). Optional `focus` text is forwarded to the active compaction plugin as user focus instructions.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a split index `(to_summarize, to_keep)`:

- Each message is estimated using a CJK-aware character heuristic plus a fixed token allowance per attachment (see [`crates/ox-core/src/compaction.rs`][compaction-src] for the exact weights and constants).
- `ox` accumulates at least `keep_recent_tokens` of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary (`index > 0`), so tool calls and their results are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

`ox` owns the `<compaction-summary>` XML sentinel envelope and reconstructs critical session state deterministically alongside the model-generated summary (see [`crates/ox-core/src/compaction.rs`][compaction-src] for character budgets, minimum allocation thresholds, and retention limits):

- **System prompt**: Refreshed from disk on compaction and sent outside the compacted message history, keeping system prompt sections, `AGENTS.md`, `always` skills, pinned profile skills, and `SessionStart` hook context current without duplicating startup context inside conversation messages.

- **Active on-demand skills (`<active-skills>`)**: Rebuilt by the host and wrapped directly inside `<compaction-summary>`:

  1. Collects skill names from `load_skill` tool calls, `<skill name="...">` tags, and any prior `<active-skills>` block, then reloads their bodies from disk (skipping `always` skills and pinned skills already injected into the system prompt).
  2. Allocates the preserved-skills character budget across reloaded bodies using fair water-filling allocation.
  3. Keeps small skills intact, truncates oversized skills with `\n[truncated]`, and records skills below the minimum preserved-skill floor as `load_skill("<name>")` pointers.
  4. Resets `loaded_skills` after compaction so `on-files` and `on-tools` skills re-fire when matching activity recurs.

- **Recent subagent outputs (`<subagent-outputs>`)**: Rebuilt by the host and wrapped directly inside `<compaction-summary>`:

  1. Collects prior `<subagent ...>` entries from any earlier summary together with successful, non-empty `invoke_subagent` tool results in the compacted prefix.
  2. Retains the most recent outputs up to the preserved-subagent count and character limits using fair water-filling allocation, truncating oversized outputs with `\n[truncated]`.
  3. Formats each entry as `<subagent [profile="..."] task="...">...</subagent>` with XML-escaped attributes.

- **Archived transcript pointer (`<archived-transcript>`)**: Appended inside `<compaction-summary>` when persisting to SQLite so sessions retain a reference to the compacted message range.

## Plugin Dispatch and Customization

`ox` delegates summarization to the active compaction plugin via `compaction/compact`, forwarding:

- The compacted message prefix (omitting any leading prior `<compaction-summary>` envelope) and the unwrapped prior summary prose in `previous_summary`.
- The workspace `cwd` and trust status (`trusted`).
- Configured prompt overrides (`[compaction].prompt_file`, `[compaction].prompt`, and `[compaction].compact_prompt_append`).
- Optional user focus and `PreCompact` hook guidance.

Compaction plugins return plain summary prose in `summary`, and the host wraps and unwraps the `<compaction-summary>` envelope around it before persisting or feeding `previous_summary` into subsequent compactions.

When no compaction plugin is available, manual `/compact` returns an unavailable error, and automatic compaction logs a warning and continues without compacting.

The official [`ox-plugin-compaction`][ox-plugin-compaction] plugin is auto-enabled when installed and handles tool-output budgeting, file tracking, incremental merge prompts, and prompt resolution.

Additional customization hooks into the same pipeline:

- **Runtime focus**: `/compact <focus>` forwards user focus instructions in `compaction/compact`.
- **Hooks**: `PreCompact` command hooks can supply extra compaction guidance. See [Hooks].
- **Custom compaction plugin**: Any plugin advertising `"compaction": true` and handling `compaction/compact` can replace `ox-plugin-compaction`. See [Plugin Methods].

## Non-Destructive Session History

Compaction appends a boundary record to the SQLite `compactions` table while leaving all original rows in `messages` intact.

In the TUI, automatic and manual compaction, `/resume`, CLI `--session` / `--continue`, and `/rewind` all project active history through one shared path that clears pre-compaction turns from the active viewport and renders the summary as a collapsible `Compaction summary` card. Each card starts collapsed with a single-line preview and archival lookup hint, and expands or collapses with `Ctrl+O` or a mouse click.

![Collapsible compaction summary card expanding via Ctrl+O](../../assets/tui/compaction-card.webp)

Session resume loads the latest compaction summary followed by messages after that boundary, and `/rewind` and `/fork` continue to operate cleanly across compaction boundaries. See [Sessions] for the SQLite schema and rewind semantics.

[agent-compaction-src]: ../../../crates/ox-core/src/agent/compaction.rs
[Commands]: ../tui/commands.md
[compaction-src]: ../../../crates/ox-core/src/compaction.rs
[Configuration]: configuration.md#compaction
[Hooks]: ../extensions/hooks.md
[ox-plugin-compaction]: ../../../plugins/ox-plugin-compaction/README.md
[Plugin Methods]: ../plugins/methods.md#compactioncompact
[Sessions]: sessions.md
