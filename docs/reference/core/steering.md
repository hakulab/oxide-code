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
- **Interrupt mode**: Cancels the active stream or tool batch immediately and injects the steering message before the next turn. In the TUI, [`Ctrl+Enter` / `Alt+Enter`][Keybindings] (`steer-interrupt`) interrupts the active turn with the composer input, or promotes queued `SteeringOrigin::User` messages in place to `Interrupt` when the composer is empty (pressing `Esc` with an empty composer and no higher-priority overlay also promotes queued user steering), preserving FIFO order and leaving peer mail untouched.

## Inspection and Atomic Recall

Pending steering messages live in a single synchronized queue shared between the frontend and the active run:

- **Live inspection**: Frontends read queued messages in FIFO order to display pending steering. In the interactive TUI, the pending-steering strip above the input box filters to `SteeringOrigin::User`, displaying ordered user text and attachment labels inline until injected or cleared while leaving peer-mail entries hidden. When no higher-priority notice is active and width permits, the `Esc send now` hint renders right-aligned in the above-input system status row.
- **Atomic recall**: Popping the latest queued message happens atomically so it never races with the agent draining at a loop boundary. In the TUI, pressing `Up` (`history-prev`) in an empty composer pops the latest `SteeringOrigin::User` item back into the composer with its inline attachment tokens in place for editing, leaving queued peer-mail entries untouched in FIFO order. When a turn ends with unfinished steering messages still queued, the TUI restores user-originated items in their inline order ahead of any existing draft.

## Persistence and Events

For each queued steering message, `ox`:

1. Runs configured [`UserPromptSubmit` hooks][Hooks] for user-originated steering before history injection or persistence, appending any returned hook context to the message. [Peer-mail][Subagents] steering bypasses `UserPromptSubmit`. If a hook blocks a user steering message, `ox` emits a non-terminal steering-rejected event with the block reason, skips injection and persistence, and continues the active run.
2. Converts each allowed steering entry into a user message and persists it to the attached session database when session persistence is enabled, externalizing inline attachment payloads to content-addressed blobs before notifying the frontend.
3. Appends the message to the active conversation history.
4. Emits a steering-injected event carrying the injected message, its delivery mode, and its origin.

[ACP]: ../extensions/acp.md#concurrent-sessions-queueing-and-steering
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md#history-and-submission
[Sessions and Rewind]: sessions.md
[Subagents]: ../extensions/subagents.md
[TUI]: ../tui/tui.md#inline-attachments-and-large-pastes
