---
title: Mid-Stream Steering
description: Frontend-agnostic steering channels for queuing and interrupting active agent turns.
sidebar:
  order: 9
---

`ox` supports mid-stream steering so frontends (such as the interactive TUI and [ACP]) can inject user guidance while a multi-turn loop is running. For SQLite session schema, sequence ordering, and rewind semantics, see [Sessions and Rewind].

## Channel and Injection Points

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
  Send["Send steering message"] --> Pending["Shared steering queue"]
  Pending -->|"Up (empty composer)"| Recall(["Atomic recall into composer"])
  Pending -->|Queue| Boundary["Next tool-loop boundary or pre-completion check"]
  Pending -->|Interrupt| Cancel["Cancel active stream or tool batch"]
  Boundary --> Inject["Persist, append to history, notify frontend"]
  Cancel --> Inject
```

Each queued steering entry pairs ordered text and attachment content blocks with a delivery mode (`Queue` or `Interrupt`). Messages with neither non-whitespace text nor attachments are ignored.

- **Queue mode**: Drains at the next tool-loop boundary (after appending tool results, without interrupting in-flight tools) or pre-completion check (when no tool calls remain and turns remain under `max_turns`, if set). In the TUI, `Enter` while busy queues a steering message with its [inline attachments][TUI].
- **Interrupt mode**: Cancels the active stream or tool batch immediately and injects the steering message before the next turn. In the TUI, [`Ctrl+Enter` / `Alt+Enter`][Keybindings] (`steer-interrupt`) interrupts the active turn with the composer input, or promotes queued user-originated messages in place to `Interrupt` when the composer is empty, preserving FIFO order and leaving peer mail untouched. Pressing `Esc` with an empty composer and no higher-priority overlay also promotes queued user steering.

## Inspection and Atomic Recall

- **Live inspection**: Frontends read queued messages in FIFO order. In the interactive TUI, the above-input chrome displays queued user messages and their inline attachment labels while hiding peer mail. On writable sessions, when no higher-priority notice is active and width permits, a bottom-pinned right-aligned hint shows `Esc send now` while the composer is empty and switches to the active `steer-interrupt` binding while drafting (`Ctrl+Enter send now` when enhanced keyboard reporting is available, or `Alt+Enter send now` in terminals such as `tmux` without Kitty keyboard enhancement). The hint is suppressed on read-only sessions.
- **Atomic recall**: Popping the latest queued message happens atomically so it never races with the active turn loop. In the TUI, pressing `Up` (`history-prev`) in an empty composer pops the latest queued user message back into the composer with its inline attachment tokens intact, leaving queued peer mail untouched. When a turn ends with unsent steering messages still queued, the TUI restores user entries ahead of any current draft.

## Persistence and Events

For each queued steering message, `ox`:

1. Runs configured [`UserPromptSubmit` hooks][Hooks] for user-originated steering before injection or persistence, appending any returned hook context. [Peer-mail][Subagents] steering bypasses `UserPromptSubmit`. If a hook blocks a user steering message, `ox` reports the block reason, skips injection and persistence, and continues the active run.
2. Persists each allowed steering entry as a user message in the attached session database when persistence is enabled, externalizing inline attachment payloads as content-addressed blobs.
3. Appends the message to the active conversation history and notifies the frontend with the injected message, delivery mode, and origin.

[ACP]: ../extensions/acp.md#concurrent-sessions-queueing-and-steering
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md#history-and-submission
[Sessions and Rewind]: sessions.md
[Subagents]: ../extensions/subagents.md
[TUI]: ../tui/tui.md#inline-attachments-and-large-pastes
