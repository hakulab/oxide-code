---
title: Mid-Stream Steering
description: Frontend-agnostic steering channels for queuing and interrupting active agent turns.
sidebar:
  order: 9
---

`ox-core` exposes a frontend-agnostic steering channel on `Agent` so callers can inject user guidance while a multi-turn loop is running. For SQLite session schema, sequence ordering, and rewind semantics, see [Sessions and Rewind].

## Channel and Injection Points

```mermaid
---
config:
  flowchart:
    wrappingWidth: 360
---
flowchart TD
  Send["SteeringSender::send()<br/>(Queue or Interrupt)"] --> Pending["Shared queue<br/>(snapshot / pop_last)"]
  Pending -->|"Up (empty composer)"| Recall(["Atomic recall into composer"])
  Pending -->|"SteeringMode::Queue"| Boundary["Next tool-loop boundary<br/>or pre-completion check"]
  Pending -->|"SteeringMode::Interrupt"| Cancel["Cancel active stream<br/>or tool batch"]
  Boundary --> Inject["Persist, append to history,<br/>emit SteeringInjected"]
  Cancel --> Inject
```

Frontends create a channel with `steering_channel() -> (SteeringSender, SteeringReceiver)` and pass the receiver to `Agent::run` via `RunOptions::with_steering`.

Each entry carries a `SteeringMessage` (optional prompt text and `ContentBlock::Attachment` blocks) and a `SteeringMode` (`Queue` or `Interrupt`). Messages with neither non-whitespace text nor attachments are ignored.

- `SteeringMode::Queue`: drains at the next tool-loop boundary (after appending tool results, without interrupting in-flight tools) or pre-completion check (no tool calls and turns remaining under `config.max_turns`, when set). In the TUI, `Enter` while busy queues a steering message with staged attachments.
- `SteeringMode::Interrupt`: cancels the active stream or tool batch immediately and injects the steering message before the next turn. In the TUI, `Ctrl+Enter` (`steer-interrupt`) interrupts the active turn.

## Inspection and Atomic Recall

`SteeringSender` and `SteeringReceiver` share a single synchronized queue:

- `SteeringSender::snapshot` returns queued `SteeringMessage` items in FIFO order so frontends can render pending steering directly from the live queue. In the interactive TUI, queued items appear in a compact strip above the input box until injected or cleared.
- `SteeringSender::pop_last` atomically removes and returns the latest queued `(SteeringMessage, SteeringMode)` pair, preventing races with `Agent` draining at a loop boundary. In the TUI, pressing `Up` (`history-prev`) in an empty composer recalls that message (text and staged attachments) into the input buffer for editing.

## Persistence and Events

For each injected steering message, `Agent`:

1. Converts the `SteeringMessage` to a user `Message` and persists it to the attached `SessionStore` when configured via `Agent::with_session`, externalizing inline attachment payloads to content-addressed blobs before emitting the event.
2. Appends the message to the active conversation history.
3. Emits `AgentEvent::SteeringInjected { message, mode }`.

[Sessions and Rewind]: sessions.md
