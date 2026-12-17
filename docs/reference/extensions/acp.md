---
title: Agent Client Protocol (ACP)
description: Running ox acp as a stdio JSON-RPC 2.0 Agent Client Protocol server.
sidebar:
  order: 4
---

`ox acp` exposes `oxide-code` as an Agent Client Protocol server over newline-delimited JSON-RPC 2.0 on stdin and stdout. The server lives in the `crates/ox-acp` frontend crate and depends only on `ox-core` and `ox-jsonrpc`.

## Usage

```bash
ox acp --model gemini-4-neon
ox acp --config ~/.config/ox/config.toml -C /path/to/repo
ox acp --session-db /path/to/sessions.db
ox acp --no-session
```

`ox acp` accepts the [Provider] and [Workspace] flags, plus `--no-session` and `--session-db <path>` from the [Session] flags. By default, `ox acp` opens the shared SQLite `SessionStore` (`sessions.db`), advertises `"loadSession": true`, and persists sessions so they survive reconnects and interoperate with `ox` TUI (`/resume`, `ox --session <id>`, `/export`), `ox sessions`, and `ox run`. Pass `--no-session` to run ephemerally in memory with `"loadSession": false`.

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

| Method                                 | Direction       | Description                                                                                                                                           |
| -------------------------------------- | --------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`                           | Client → Server | Returns `protocolVersion`, `agentInfo`, `agentCapabilities`, and `authMethods`                                                                        |
| `session/new`                          | Client → Server | Creates a session with an optional `cwd` and returns `{ sessionId, modes, configOptions }`                                                            |
| `session/load`                         | Client → Server | Loads a persisted session by `sessionId`, replays history via `session/update`, and returns `{ modes, configOptions }` (`-32601` when `--no-session`) |
| `session/set_mode`                     | Client → Server | Updates the session's `SessionMode` (`auto`, `plan`, `manual`, `yolo`) and emits `current_mode_update` and `config_option_update`                     |
| `session/set_config_option`            | Client → Server | Updates `mode`, `model`, or `thought_level`, emits `config_option_update` (and `current_mode_update` for `mode`), and returns `{ configOptions }`     |
| `session/prompt`                       | Client → Server | Runs a prompt turn, streams `session/update`, and returns `stopReason`                                                                                |
| `session/cancel`                       | Client → Server | Cancels an active prompt turn or acknowledges an idle session                                                                                         |
| `$/cancel_request` / `$/cancelRequest` | Client → Server | Cancels an active prompt matching `params.requestId` or `params.id` (no-op when idle)                                                                 |
| `shutdown`                             | Client → Server | Acknowledges shutdown and exits the stdio server loop                                                                                                 |
| `session/request_permission`           | Server → Client | Requests `allow_once` or `reject_once` approval for tool calls and `exit_plan_mode` transitions from the ACP client                                   |
| `session/update`                       | Server → Client | Streams text, reasoning, tool lifecycle, mode, config option, and compaction notifications                                                            |

## Session Modes and Configuration Options

`session/new` and `session/load` return both `modes` (`currentModeId` and `availableModes`) and `configOptions` reflecting the active session state:

- `mode` (`category = "mode"`): switches the session's `SessionMode` (`auto`, `plan`, `manual`, `yolo`). Availability matches TUI `/mode` and [Permissions]: `auto` is advertised and accepted only when a permission classifier plugin or `PermissionRequest` hook is active, and requesting `auto` without one returns `-32602` (`Invalid params`).
- `model` (`category = "model"`): lists configured `[models.<key>]` entries (plus the active model when running with an explicit model override) and switches the session's active model, wire, and plugin host callback state via `ox-core`'s `ConfigModelResolver`.
- `thought_level` (`category = "thought_level"`): lists `"default"` followed by the active model's catalog-supported `ReasoningEffort` levels. When the active model does not support reasoning effort, `thought_level` is omitted from `configOptions` and updates to it return `-32602`.

Clients can switch modes with `session/set_mode` (`{ sessionId, modeId }`) or update any option with `session/set_config_option` (`{ sessionId, configId, value }`). Both methods validate against the active session's available options, reject unknown IDs or unsupported values with `-32602`, and emit `session/update` notifications (`current_mode_update` when the mode changes and `config_option_update` with the refreshed `configOptions` array).

## Permissions

When a tool call is not resolved by a `PermissionRequest` hook, `ox acp` sends a `session/request_permission` request to the ACP client with `allow_once` and `reject_once` options. Execution proceeds only when the client selects `allow_once`. Any other response, error, cancellation, or closed channel denies the tool call.

In `plan` mode, when the agent invokes `exit_plan_mode` to request leaving planning posture, `ox acp` bridges the confirmation through `session/request_permission` with `kind = "switch_mode"`. Selecting `allow_once` exits `plan` mode to `auto` (when a permission classifier is active) or `manual` and emits both `current_mode_update` and `config_option_update` notifications. Any other response keeps the session in `plan` mode.

## Streaming Updates

During `session/prompt` and `session/load` history replay, `ox acp` emits `session/update` notifications:

- `user_message_chunk`: replayed user text, image, audio, and resource attachment blocks during `session/load`.
- `agent_message_chunk`: incremental assistant text (`content.type = "text"`).
- `agent_thought_chunk`: incremental reasoning text (`content.type = "text"`).
- `tool_call`: tool invocation start with `toolCallId`, `kind`, `title`, `name`, `status = "in_progress"`, and `rawInput`.
- `tool_call_update`: tool completion with `toolCallId`, `title`, `status = "completed"` or `"failed"`, `content` (when non-empty), and `rawOutput`.
- `current_mode_update`: active `SessionMode` change with `currentModeId`, emitted on `session/set_mode`, `session/set_config_option` (`mode`), and agent-initiated `exit_plan_mode` transitions.
- `config_option_update`: refreshed `configOptions` array emitted when `mode`, `model`, or `thought_level` changes.
- `compaction_update` and `notice`: emitted when the client advertises `clientCapabilities.session.compaction` or `clientCapabilities.session.notices` during `initialize`. Clients that do not advertise these capabilities receive concise `[compaction]` `agent_thought_chunk` updates instead.

## Stop Reasons

`session/prompt` resolves with `{ "stopReason": "..." }`:

- `end_turn`: model finished the turn normally.
- `max_tokens`: model hit the configured output token limit.
- `max_turn_requests`: agent reached `--max-turns`.
- `cancelled`: cancelled by `session/cancel`, `$/cancel_request`, `$/cancelRequest`, `shutdown`, or client EOF.

[Permissions]: ../core/permissions.md#session-modes
[Provider]: ../core/cli.md#provider-flags
[Session]: ../core/cli.md#session-flags
[Workspace]: ../core/cli.md#workspace-flags
