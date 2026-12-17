---
title: Agent Client Protocol (ACP)
description: Running ox acp as a stdio JSON-RPC 2.0 Agent Client Protocol server.
sidebar:
  order: 4
---

`ox acp` exposes `oxide-code` as an Agent Client Protocol server over newline-delimited JSON-RPC 2.0 on stdin and stdout. The server lives in the `crates/ox-acp` frontend crate and depends only on `ox-core`, `ox-jsonrpc`, and `ox-protocol`.

## Usage

```bash
ox acp --model gemini-4-neon
ox acp --config ~/.config/ox/config.toml -C /path/to/repo
ox acp --session-db /path/to/sessions.db
ox acp --no-session
```

`ox acp` accepts the [Provider] and [Workspace] flags, plus `--no-session` and `--session-db <path>` from the [Session] flags. By default, `ox acp` opens the shared SQLite session database (`sessions.db`), advertises session loading, listing, resuming, forking, and closing capabilities, and persists sessions so they survive reconnects and interoperate with `ox` TUI (`/resume`, `ox --session <id>`, `/export`), `ox sessions`, and `ox run`. Pass `--no-session` to run ephemerally in memory, advertising only `session/close` and rejecting persistence-backed session methods with `-32601`.

## Editor Configuration

Configure your ACP-compatible editor to spawn `ox acp` over stdio. For example, in Zed's `settings.json`:

```json
{
  "agent_servers": {
    "oxide-code": {
      "type": "custom",
      "command": "ox",
      "args": ["acp"]
    }
  }
}
```

Pass `--config <path>` or `--model <id>` inside `"args"` when you need to override the default configuration file or model.

## Supported Methods

| Method                                 | Direction       | Description                                                                                                                                                                             |
| -------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`                           | Client → Server | Returns `protocolVersion`, `agentInfo`, `agentCapabilities`, and `authMethods`                                                                                                          |
| `session/new`                          | Client → Server | Creates a session with an optional `cwd` and returns `{ sessionId, modes, configOptions }`                                                                                              |
| `session/list`                         | Client → Server | Lists persisted sessions ordered by recency with optional `cwd` filtering and cursor pagination (`-32601` when `--no-session`)                                                          |
| `session/load`                         | Client → Server | Loads a persisted session by `sessionId`, replays history via `session/update`, and returns `{ modes, configOptions }` (`-32601` when `--no-session`)                                   |
| `session/resume`                       | Client → Server | Reopens a persisted session by `sessionId` without replaying history and returns `{ modes, configOptions }` (`-32601` when `--no-session`)                                              |
| `session/fork`                         | Client → Server | Forks a persisted session into a new session with copied history, optional `cwd`, and no history replay, returning `{ sessionId, modes, configOptions }` (`-32601` when `--no-session`) |
| `session/close`                        | Client → Server | Cancels any active and queued prompts on the session, runs `SessionEnd` hooks, and releases in-memory state while keeping persisted records intact                                      |
| `session/set_mode`                     | Client → Server | Updates the session's `SessionMode` (`auto`, `plan`, `manual`, `yolo`) and emits `current_mode_update` and `config_option_update`                                                       |
| `session/set_config_option`            | Client → Server | Updates `mode`, `model`, or `thought_level`, emits `config_option_update` (and `current_mode_update` for `mode`), and returns `{ configOptions }`                                       |
| `session/prompt`                       | Client → Server | Runs or queues a prompt turn on the target session, streams `session/update`, and returns `stopReason` and optional `usage`                                                             |
| `_session/steering`                    | Client → Server | Injects a mid-turn steering message (`queue` or `interrupt`) into an active prompt turn (`-32600` when idle or unknown, `-32602` on invalid mode or empty payload)                      |
| `session/cancel`                       | Client → Server | Cancels the session's active prompt and any queued prompts, or acknowledges an idle session                                                                                             |
| `$/cancel_request` / `$/cancelRequest` | Client → Server | Cancels a specific active or queued prompt matching `params.requestId` or `params.id` without cancelling other queued prompts (no-op when unmatched)                                    |
| `shutdown`                             | Client → Server | Cancels active sessions, waits for clean teardown, acknowledges shutdown, and exits the stdio server loop                                                                               |
| `session/request_permission`           | Server → Client | Requests per-call or per-session approval for tool calls and `exit_plan_mode` transitions from the ACP client                                                                           |
| `session/update`                       | Server → Client | Streams text, reasoning, tool lifecycle (with locations and diffs), steering injections, usage, mode, config option, available commands, and compaction notifications                   |

## Concurrent Sessions, Queueing, and Steering

Each live ACP session runs on its own background worker task, and outbound frames are serialized through a single writer task:

- **Concurrent sessions**: Multiple sessions can execute `session/prompt` turns, await independent `session/request_permission` responses, update modes or config options, and close independently without blocking one another.
- **Per-session FIFO prompt queueing**: Sending `session/prompt` to a session that already has an active turn queues the prompt in FIFO order and executes it after the active turn completes (including after mid-turn auto-compaction) against the updated conversation history. `session/cancel` cancels both the active turn and all queued prompts on that session, whereas `$/cancel_request` / `$/cancelRequest` cancels only the targeted active or queued request ID.
- **Mid-turn steering (`_session/steering`)**: `initialize` advertises `agentCapabilities._meta.steering = true`. Clients can send `_session/steering` with `{ sessionId, prompt, mode }` while a turn is active, where `prompt` accepts the same string or content-block array as `session/prompt` and `mode` is `"queue"` (default, injected at the next agent loop boundary) or `"interrupt"` (cancels the active stream or tool batch and injects immediately). Invalid modes or empty payloads return `-32602`, and unknown or idle sessions return `-32600`.

## Session Modes and Configuration Options

`session/new`, `session/load`, `session/resume`, and `session/fork` return both `modes` (`currentModeId` and `availableModes`) and `configOptions` reflecting the active session state:

- `mode` (`category = "mode"`): switches the session's `SessionMode` (`auto`, `plan`, `manual`, `yolo`). Availability matches TUI `/mode` and [Permissions]: `auto` is advertised and accepted only when a permission classifier plugin or `PermissionRequest` hook is active, and requesting `auto` without one returns `-32602` (`Invalid params`).
- `model` (`category = "model"`): lists configured `[models.<key>]` entries (plus the active model when running with an explicit model override) and switches the active model for subsequent turns and plugin requests.
- `thought_level` (`category = "thought_level"`): lists `"default"` followed by the active model's catalog-supported `ReasoningEffort` levels. When the active model does not support reasoning effort, `thought_level` is omitted from `configOptions` and updates to it return `-32602`.

Clients can switch modes with `session/set_mode` (`{ sessionId, modeId }`) or update any option with `session/set_config_option` (`{ sessionId, configId, value }`). Both methods validate against the active session's available options, reject unknown IDs or unsupported values with `-32602`, and emit `session/update` notifications (`current_mode_update` when the mode changes and `config_option_update` with the refreshed `configOptions` array).

## Slash Commands, Skills, and Plugin Commands

Immediately after responding to `session/new`, `session/load`, `session/resume`, or `session/fork`, `ox acp` emits an `available_commands_update` notification containing a deterministically sorted `availableCommands` array (without leading `/`, with optional `input.hint` argument hints). When a plugin restarts (`PluginLifecycleEvent::Restarted`), `ox acp` refreshes plugin commands via `command/list` (falling back to manifest declarations) and re-emits `available_commands_update` across all live sessions.

Advertised commands include headless built-ins (`/compact`, `/context`, `/effort`, `/mode`, `/model`, plus `/doctor` when a diagnostic runner is attached), `user_invocable` skills (`/<skill>`), and qualified plugin commands (`/<plugin>:<command>`, also invocable by unique suffix). TUI-only commands (`/clear`, `/quit`, `/theme`, `/diff`, `/palette`, `/help`, etc.) are omitted.

When `session/prompt` begins with a cataloged slash command:

- **Immediate commands** (`/context`, `/doctor`, `/mode`, `/model`, `/effort`, and plugin commands returning `markdown` or `system` output) execute immediately — even while another prompt turn is in flight — without mutating conversation history or waiting behind `prompt_queue`, emitting `agent_message_chunk` (plus `current_mode_update` / `config_option_update` when configuration changes) and returning `stopReason = "end_turn"`.
- **Queued commands** (`/compact`, `user_invocable` skills, and plugin commands returning `prompt` output) serialize FIFO behind any active turn. Skill and plugin `prompt` expansions replace the leading text block while preserving trailing attachments.
- **Pass-through**: Uncataloged inputs starting with `/` (such as file paths like `/Users/example/path`) are never intercepted and pass through to the model untouched.

## Permissions

When a tool call is not resolved by a `PermissionRequest` hook or the session cache, `ox acp` sends a `session/request_permission` request to the ACP client with `locations` attached when the tool targets a file path. Cacheable requests offer four options (`allow_once`, `allow_always`, `reject_once`, and `reject_always`), where `allow_always` and `reject_always` cache the decision in memory for matching calls in the active ACP session. Uncacheable shell commands fail closed and offer only `allow_once` and `reject_once`. Any error, cancellation, unknown option, or closed channel denies the tool call. Cached decisions are never persisted across reconnects, `session/load`, `session/resume`, `session/fork`, or `session/close`.

In `plan` mode, when the agent invokes `exit_plan_mode` to request leaving planning posture, `ox acp` bridges the confirmation through `session/request_permission` with `kind = "switch_mode"` and two options (`allow_once` and `reject_once`). Selecting `allow_once` exits `plan` mode to `auto` (when a permission classifier is active) or `manual` and emits both `current_mode_update` and `config_option_update` notifications. Any other response keeps the session in `plan` mode.

## Streaming Updates

During `session/prompt` and `session/load` history replay, `ox acp` emits `session/update` notifications:

- `user_message_chunk`: replayed user text, image, audio, and resource attachment blocks during `session/load`.
- `agent_message_chunk`: incremental assistant text (`content.type = "text"`).
- `agent_thought_chunk`: incremental reasoning text (`content.type = "text"`).
- `tool_call`: tool invocation start with `toolCallId`, `kind`, `title`, `name`, `status = "in_progress"`, `rawInput`, and `locations` when the arguments reference a file path.
- `tool_call_update`: tool completion with `toolCallId`, `title`, `status = "completed"` or `"failed"`, `locations` (enriched with the first diff hunk line when available), and `rawOutput`. Its `content` field carries structured `diff` entries for file edits and writes (with `oldText: null` for newly created files) or a plain text fallback.
- `usage_update`: context window usage (`used` and `size`) and optional cumulative USD `cost` emitted after each model turn that reports token usage.
- `current_mode_update`: active `SessionMode` change with `currentModeId`, emitted on `session/set_mode`, `session/set_config_option` (`mode`), and agent-initiated `exit_plan_mode` transitions.
- `config_option_update`: refreshed `configOptions` array emitted when `mode`, `model`, or `thought_level` changes.
- `available_commands_update`: deterministically ordered `availableCommands` array emitted after `session/new`, `session/load`, `session/resume`, `session/fork`, and plugin restarts.
- `steering_injected`: emitted when a mid-turn `_session/steering` message is injected into the conversation, carrying `mode` (`"queue"` or `"interrupt"`) and the encoded `content` block array.
- `compaction_update` and `notice`: emitted when the client advertises `clientCapabilities.session.compaction` or `clientCapabilities.session.notices` during `initialize`. Clients that do not advertise these capabilities receive concise `[compaction]` `agent_thought_chunk` updates instead.

## Stop Reasons and Usage

`session/prompt` resolves with `{ "stopReason": "..." }` and includes a `usage` object (`inputTokens`, `outputTokens`, `totalTokens`, plus non-zero `thoughtTokens`, `cachedReadTokens`, and `cachedWriteTokens`) whenever the turn reported provider usage:

- `end_turn`: model finished the turn normally.
- `max_tokens`: model hit the configured output token limit.
- `max_turn_requests`: agent reached `--max-turns`.
- `cancelled`: cancelled by `session/cancel`, `session/close`, `$/cancel_request`, `$/cancelRequest`, `shutdown`, or client EOF.

[Permissions]: ../core/permissions.md#session-modes
[Provider]: ../core/cli.md#provider-flags
[Session]: ../core/cli.md#session-flags
[Workspace]: ../core/cli.md#workspace-flags
