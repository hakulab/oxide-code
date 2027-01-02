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
  Retry -->|Yes| Plugin
  Retry -->|No| Cooldown["Enter 60s failure cooldown"]
  Wrap --> Ready(["Resume turns"])
```

1. Trigger automatically when context usage crosses the configured threshold (when `[compaction].enabled = true`), or manually via `/compact`.
2. Run `PreCompact` hooks to gather optional guidance, `preservedContext`, and `preservedContextTags`.
3. Walk backward to find a safe user-turn cut point.
4. Collect recent subagent outputs from structured prior metadata and compacted turns, while reading plain `previous_summary`, `previous_modified_files`, and `previous_read_files` from host-tracked compaction metadata.
5. Dispatch `compaction/compact` to the active compaction plugin to summarize the older turns and extract structured file lists.
6. Persist the plain Markdown summary and structured metadata in session storage, render the `<compaction-summary>` XML envelope one-way from that metadata with sections for modified and read files, optional `PreCompact` preserved context, subagent outputs, and the archived transcript, and refresh the system prompt with plugin prompt sections and `SessionStart` context.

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

`[compaction].enabled` and `[compaction].max_attempts` apply specifically to threshold-triggered automatic compaction. Setting `[compaction].enabled = false` disables automatic compaction while keeping manual `/compact` available.

During threshold-triggered automatic compaction, `[compaction].max_attempts` limits the total number of attempts, including the first. The TUI activity spinner shows progress, and you can cancel while `ox` waits between retries.

- If all attempts fail on a transient error, `ox` pauses automatic retries for 60 seconds and reports the error in the TUI transcript or on `stderr` in [`ox run`][CLI].
- If the next turn after automatic compaction still reports usage at or above the threshold, `ox` warns that fixed prompt or tool overhead may be too large (or the threshold too low) and pauses automatic compaction until usage drops below the threshold, manual or idle compaction succeeds, or you clear the transcript, rewind, or switch sessions.

### Idle

Set `[compaction].idle_timeout_secs` in `config.toml` (opt-in, recommended above your provider's prompt-cache TTL) to run automatic compaction during idle periods in the interactive TUI. Once idle time since the last user input or turn completion exceeds `idle_timeout_secs` and history exceeds `keep_recent_tokens`, `ox` runs compaction at most once per idle window and cancels immediately if you start typing or submit input.

### Manual

Run `/compact [focus]` in the TUI at any time (see [Commands]). Optional `focus` text is forwarded to the active compaction plugin as user focus instructions.

## Safe Cut Point

Before summarizing, `ox` walks backward through the conversation to find a safe split point:

- Each message is estimated using a CJK-aware character heuristic plus a fixed token allowance per attachment.
- `ox` accumulates at least `keep_recent_tokens` of recent messages to keep verbatim.
- The cut always snaps to a human user-turn boundary, so tool calls and their results are never split across the compaction boundary.

If the entire conversation fits within `keep_recent_tokens` or no earlier user-turn boundary exists, compaction stops without modifying history.

## Deterministic Preservation

`ox` owns the `<compaction-summary>` XML sentinel envelope and reconstructs critical session state deterministically alongside the model-generated summary:

- **System prompt**: Compaction refreshes [system prompt sections][System Prompt], `AGENTS.md`, and `always` [skills][Skills] from disk. Compaction reloads pinned profile skills the next time the system prompt is built. It reuses the session's cached `SessionStart` hook context. These instructions stay outside the compacted message history.

- **Active on-demand skills (`<active-skills>`)**: Rebuilt by `ox-plugin-skills` during `PreCompact` and wrapped directly inside `<compaction-summary>`:

  1. Collects host-tracked `active_context_tags` recorded on compacted messages and any prior compaction summary, then reloads matching skills from disk, skipping `always` and `pinned_context` skills already in the system prompt.
  2. Shares the preserved-skills character budget across reloaded skill bodies, keeping small skills intact, truncating oversized skills to fit, and replacing skills below the minimum preserved-skill floor with `load_skill("<name>")` pointers, returning the block in `preservedContext` and its tags in `preservedContextTags`.

  After compaction, `active_context_tags` deduplication is rebuilt from startup `preloaded_context_tags` and tags recorded on kept post-compaction turns (skipping the leading `<compaction-summary>`). Compacted-away `on-files` and `on-tools` skills re-fire when matching activity recurs, while skills recorded on kept recent turns stay deduplicated.

- **Recent subagent outputs (`<subagent-outputs>`)**: Collected structurally by the host and rendered one-way inside `<compaction-summary>`:

  1. Merges structured prior subagent output records with successful, non-empty [`invoke_subagent`][Subagents] tool results in the compacted prefix.
  2. Retains the most recent outputs within the preserved-subagent count and character limits, truncating oversized outputs to fit.
  3. Formats each entry as `<subagent [profile="..."] task="...">...</subagent>` with XML-escaped attributes when rendering the prompt message.

- **Archived transcript pointer (`<archived-transcript>`)**: Rendered one-way inside `<compaction-summary>` from the persisted session identifier and archived message range so sessions and forks always point at their own transcript.

## Plugin Dispatch and Customization

`ox` delegates summarization to the active compaction plugin via `compaction/compact`, forwarding:

- The compacted message prefix (omitting any leading prior compaction summary message) together with plain prior summary prose in `previous_summary` and structured `previous_modified_files` and `previous_read_files` arrays.
- The workspace `cwd` and trust status (`trusted`).
- Configured prompt overrides (see [Configuration]).
- Optional user focus and `PreCompact` hook guidance.

Compaction plugins return plain summary prose in `summary` along with structured `modified_files` and `read_files` arrays, and the host persists those structured fields and renders the `<compaction-summary>` XML envelope one-way when constructing the LLM message.

When no compaction plugin is available, manual `/compact` returns an unavailable error, and automatic compaction logs a warning and continues without compacting.

The official [`ox-plugin-compaction`][ox-plugin-compaction] plugin is auto-enabled when installed and handles tool-output budgeting, file tracking, incremental merge prompts, and prompt resolution.

Additional customization hooks into the same pipeline:

- **Runtime focus**: `/compact <focus>` forwards user focus instructions in `compaction/compact`.
- **Hooks**: `PreCompact` command hooks can supply extra compaction guidance. See [Hooks].
- **Custom compaction plugin**: Any plugin advertising `"compaction": true` and handling `compaction/compact` can replace `ox-plugin-compaction`. See [Plugin Methods].

## Non-Destructive Session History

Compaction records a boundary in session storage while leaving all original messages intact.

In the TUI, compaction clears pre-compaction turns from the active viewport and renders the summary as a collapsible `Compaction summary` card. The same card appears when restoring compacted history via `/resume`, `--session`, `--continue`, or `/rewind`. Each card starts collapsed with a single-line preview and archival lookup hint, and expands or collapses with [`Ctrl+O`][Keybindings] or a mouse click.

![Collapsible compaction summary card expanding via Ctrl+O](../../assets/tui/compaction-card.webp)

Session resume loads the latest compaction summary followed by messages after that boundary, and `/rewind` and `/fork` continue to operate cleanly across compaction boundaries. See [Sessions] for session storage, compaction epochs, and rewind semantics.

[CLI]: cli.md#ox-run
[Commands]: ../tui/commands.md
[Configuration]: configuration.md#compaction
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md#global-and-session
[ox-plugin-compaction]: ../../../plugins/ox-plugin-compaction/README.md
[Plugin Methods]: ../plugins/methods.md#compactioncompact
[Sessions]: sessions.md
[Skills]: ../extensions/skills.md
[Subagents]: ../extensions/subagents.md
[System Prompt]: system-prompt.md
