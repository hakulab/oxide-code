# Mid-Stream Steering

`ox-core` exposes a frontend-agnostic steering channel on `Agent` so callers can inject user guidance while a multi-turn loop is running. For SQLite session schema, sequence ordering, and rewind semantics, see [Sessions and Rewind](sessions.md).

## Channel and Injection Points

Frontends create a connected channel with `steering_channel() -> (SteeringSender, SteeringReceiver)` and pass the receiver to `Agent::run_with_steering`. Queued blank or whitespace-only strings are ignored.

`Agent` drains queued steering messages at two points in the loop:

1. **Tool-loop boundary**: immediately after appending tool results to the conversation.
2. **Pre-completion check**: when the model returns no tool calls and `turns < config.max_turns`, causing the loop to continue for another turn.

## Persistence and Events

For each injected steering message, `Agent`:

1. Persists `Message::user(&content)` to the attached `SessionStore` (if configured via `Agent::with_session`) before emitting the event.
2. Appends the message to the active conversation history.
3. Emits `AgentEvent::SteeringInjected { content }`.
