---
title: Mid-Stream Steering
description: Frontend-agnostic steering channels for queuing and interrupting active agent turns.
sidebar:
  order: 9
---

`ox` supports mid-stream steering so frontends (such as the interactive TUI and ACP) can inject user guidance while a multi-turn loop is running. For SQLite session schema, sequence ordering, and rewind semantics, see [Sessions and Rewind].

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
  Send["Send steering message (Queue or Interrupt)"] --> Pending["Shared queue (inspect / recall)"]
  Pending -->|"Up (empty composer)"| Recall(["Atomic recall into composer"])
  Pending -->|Queue| Boundary["Next tool-loop boundary or pre-completion check"]
  Pending -->|Interrupt| Cancel["Cancel active stream or tool batch"]
  Boundary --> Inject["Persist, append to history, notify frontend"]
  Cancel --> Inject
```

Each steering message carries optional prompt text and attachments along with a delivery mode (`Queue` or `Interrupt`). Messages with neither non-whitespace text nor attachments are ignored.

- **Queue mode**: Drains at the next tool-loop boundary (after appending tool results, without interrupting in-flight tools) or pre-completion check (when no tool calls remain and turns remain under `max_turns`, if set). In the TUI, `Enter` while busy queues a steering message with staged attachments.
- **Interrupt mode**: Cancels the active stream or tool batch immediately and injects the steering message before the next turn. In the TUI, `Ctrl+Enter` (`steer-interrupt`) interrupts the active turn.

## Inspection and Atomic Recall

Pending steering messages live in a single synchronized queue shared between the frontend and the active run:

- **Live inspection**: Frontends read queued messages in FIFO order to display pending steering. In the interactive TUI, queued items appear in a compact strip above the input box until injected or cleared.
- **Atomic recall**: Popping the latest queued message happens atomically so it never races with the agent draining at a loop boundary. In the TUI, pressing `Up` (`history-prev`) in an empty composer recalls that message (text and staged attachments) into the input buffer for editing.

## Persistence and Events

For each injected steering message, `ox`:

1. Converts the steering entry into a user message and persists it to the attached session database when session persistence is enabled, externalizing inline attachment payloads to content-addressed blobs before notifying the frontend.
2. Appends the message to the active conversation history.
3. Emits a steering-injected event carrying the persisted message and its delivery mode (`Queue` or `Interrupt`).

[Sessions and Rewind]: sessions.md
