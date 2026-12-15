---
title: Mid-Stream Steering
description: Frontend-agnostic steering channels for queuing and interrupting active agent turns.
sidebar:
  order: 9
---

`ox-core` exposes a frontend-agnostic steering channel on `Agent` so callers can inject user guidance while a multi-turn loop is running. For SQLite session schema, sequence ordering, and rewind semantics, see [Sessions and Rewind].

## Channel and Injection Points

Frontends create a connected channel with `steering_channel() -> (SteeringSender, SteeringReceiver)` and pass the receiver to `Agent::run` via `RunOptions::with_steering`. Each entry carries a `SteeringMessage` (optional prompt text and `ContentBlock::Attachment` blocks) and a `SteeringMode` (`Queue` or `Interrupt`). Messages with neither non-whitespace text nor attachments are ignored.

- `SteeringMode::Queue`: drains at the next tool-loop boundary (after appending tool results, without interrupting in-flight tool calls) or pre-completion check (when the model returns no tool calls and `turns < config.max_turns`). In the interactive TUI, pressing `Enter` while the agent is busy queues a steering message, including staged attachments.
- `SteeringMode::Interrupt`: cancels the active stream or tool batch immediately and injects the steering message before the next turn. In the interactive TUI, pressing `Ctrl+Enter` (`steer-interrupt`) interrupts the active turn.

## Inspection and Atomic Recall

`SteeringSender` and `SteeringReceiver` share a single synchronized queue:

- `SteeringSender::snapshot` returns queued `SteeringMessage` items in FIFO order so frontends can render pending steering directly from the live queue. In the interactive TUI, queued items appear in a compact strip above the input box until injected or cleared.
- `SteeringSender::pop_last` atomically removes and returns the most recently queued `(SteeringMessage, SteeringMode)` pair, preventing races with `Agent` draining the queue at a loop boundary. In the interactive TUI, pressing `Up` (`history-prev`) with an empty composer pops the latest queued message back into the input buffer (restoring both text and staged attachments) for editing.

## Persistence and Events

For each injected steering message, `Agent`:

1. Converts the `SteeringMessage` to a user `Message` and persists it (externalizing inline attachment payloads to content-addressed blobs) to the attached `SessionStore` (if configured via `Agent::with_session`) before emitting the event.
2. Appends the message to the active conversation history.
3. Emits `AgentEvent::SteeringInjected { message, mode }`.

[Sessions and Rewind]: sessions.md
