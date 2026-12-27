---
title: Agent Client Protocol (ACP)
description: Running ox acp as a stdio JSON-RPC 2.0 Agent Client Protocol server.
sidebar:
  order: 4
---

`ox acp` exposes `oxide-code` as an Agent Client Protocol server over newline-delimited JSON-RPC 2.0 on stdin and stdout.

## Usage

```bash
ox acp --model gemini-4-neon
ox acp --config ~/.config/ox/config.toml -C /path/to/repo
ox acp --session-db /path/to/sessions.db
ox acp --no-session
```

`ox acp` accepts the [Provider] and [Workspace] flags, plus `--no-session` and `--session-db <path>` from the [Session] flags. Under `[daemon].enabled = "auto"`, `ox acp` runs standalone by default to match a 1:1 editor stdio lifecycle, and `--daemon` opts into bridging stdio to the shared `ox daemon` Unix socket. By default, `ox acp` opens the shared SQLite session database (`sessions.db`, see [Sessions]), advertises session loading, listing, resuming, forking, and closing capabilities, and persists sessions so they survive reconnects and interoperate with `ox` TUI (`/resume`, `ox --session <id>`, `/export`), `ox sessions`, and `ox run`. Pass `--no-session` to run ephemerally in memory, advertising only `session/close` and rejecting persistence-backed session methods with `-32601`.

## Editor Configuration

Configure your ACP-compatible editor to spawn `ox acp` over stdio. For example, in Zed's `settings.json`:

```json title="settings.json"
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

Persistence-backed session methods (`session/list`, `session/load`, `session/resume`, and `session/fork`) return `-32601` under `--no-session`. When `cwd` is provided to `session/new`, `session/load`, `session/resume`, or `session/fork`, it must be an existing absolute directory path.

| Method                                 | Direction       | Description                                                                                                                                                                            |
| -------------------------------------- | --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`                           | Client → Server | Returns `protocolVersion`, `agentInfo`, `agentCapabilities`, and `authMethods`                                                                                                         |
| `session/new`                          | Client → Server | Creates a session with optional `cwd` and `mcpServers` and returns `{ sessionId, modes, configOptions }`                                                                               |
| `session/list`                         | Client → Server | Lists persisted sessions ordered by recency with optional `cwd` filtering and cursor pagination                                                                                        |
| `session/load`                         | Client → Server | Loads a persisted session by `sessionId` with optional `cwd` and `mcpServers`, replays history via `session/update`, and returns `{ modes, configOptions }`                            |
| `session/resume`                       | Client → Server | Reopens a persisted session by `sessionId` with optional `cwd` and `mcpServers` without replaying history and returns `{ modes, configOptions }`                                       |
| `session/fork`                         | Client → Server | Forks a persisted session into a new session with copied history, optional `cwd`, `mcpServers`, and `readOnly`, and no history replay, returning `{ sessionId, modes, configOptions }` |
| `session/close`                        | Client → Server | Cancels active and queued prompts, shuts down background subagents, releases proxied terminals and session MCP servers, runs `SessionEnd` hooks, and releases state                    |
| `session/set_mode`                     | Client → Server | Updates the active session mode (`auto`, `plan`, `manual`, `yolo`)                                                                                                                     |
| `session/set_config_option`            | Client → Server | Updates `mode`, `model`, or `thought_level` and returns `{ configOptions }`                                                                                                            |
| `session/prompt`                       | Client → Server | Runs or queues a prompt turn on the target session, streams `session/update`, and returns `stopReason` and optional `usage`                                                            |
| `_session/steering`                    | Client → Server | Injects a mid-turn steering message (`queue` or `interrupt`) into an active prompt turn                                                                                                |
| `_session/rewind`                      | Client → Server | Rewinds an idle session before active user turn `turnIndex`, optionally restores pre-edit file snapshots, updates persisted history when applicable, and emits `session_rewound`       |
| `_session/compact`                     | Client → Server | Triggers manual compaction on a live session with optional `focus`, streams `compaction_update` frames, and resolves once committed                                                    |
| `_session/btw`                         | Client → Server | Runs an ephemeral read-only fork without persisting to SQLite, streaming `session/update` frames tagged with `params._meta.btwId`                                                      |
| `_session/detach_task`                 | Client → Server | Requests foreground-to-background promotion for the active turn's armed tool call (request or notification)                                                                            |
| `_session/context_metadata`            | Client → Server | Returns static session context metadata covering prompt token breakdown, tool schema tokens, tool counts, and compaction thresholds                                                    |
| `session/cancel`                       | Client → Server | Cancels the session's active and queued prompts, or acknowledges an idle session                                                                                                       |
| `$/cancel_request` / `$/cancelRequest` | Client → Server | Cancels a single active or queued prompt matching `params.requestId` or `params.id` (no-op when unmatched)                                                                             |
| `shutdown`                             | Client → Server | Cancels active sessions, waits for clean teardown, acknowledges shutdown, and exits the stdio server loop                                                                              |
| `fs/read_text_file`                    | Server → Client | Reads file contents through the client when `clientCapabilities.fs.readTextFile` is negotiated                                                                                         |
| `fs/write_text_file`                   | Server → Client | Writes file contents through the client when both `clientCapabilities.fs.readTextFile` and `clientCapabilities.fs.writeTextFile` are negotiated                                        |
| `terminal/create`                      | Server → Client | Spawns a shell command in a client-managed terminal when `clientCapabilities.terminal` is negotiated                                                                                   |
| `terminal/wait_for_exit`               | Server → Client | Waits for a client-managed terminal command to exit                                                                                                                                    |
| `terminal/output`                      | Server → Client | Reads buffered output and exit status from a client-managed terminal                                                                                                                   |
| `terminal/kill`                        | Server → Client | Terminates a running client-managed terminal                                                                                                                                           |
| `terminal/release`                     | Server → Client | Releases client terminal resources after completion, stop, or session teardown                                                                                                         |
| `elicitation/create`                   | Server → Client | Requests structured form input from the user on behalf of the `ask_user` tool when `clientCapabilities.elicitation` is negotiated                                                      |
| `session/request_permission`           | Server → Client | Requests per-call or per-session approval for tool calls and `exit_plan_mode` transitions from the ACP client                                                                          |
| `session/update`                       | Server → Client | Streams text, reasoning, tool lifecycle (with locations and diffs), steering injections, rewind, usage, mode, config option, available commands, compaction, and team updates          |

## Client Capabilities and Proxying

During `initialize`, `ox acp` advertises `agentCapabilities.mcpCapabilities = { "http": true, "sse": false }` and inspects `clientCapabilities` to enable client-first capability proxying per session:

- **Filesystem (`clientCapabilities.fs`)**: When `fs.readTextFile` is `true`, `read` routes through `fs/read_text_file`. When both `fs.readTextFile` and `fs.writeTextFile` are `true`, `write` and `edit` route through `fs/read_text_file` and `fs/write_text_file` with read-before-write tracking, BOM and CRLF preservation on edits, and structured `diff` updates. Partial capabilities override only the supported tools while leaving unsupported tools on local `ox-plugin-tools`.
- **Terminal (`clientCapabilities.terminal`)**: When `terminal` is `true`, `bash`, `bash_output`, and `bash_stop` route through `terminal/create`, `terminal/wait_for_exit`, `terminal/output`, `terminal/kill`, and `terminal/release`. Foreground commands auto-promote to background after 120 seconds when `timeout_secs` is omitted, and lingering terminals are killed and released on `session/close` or `shutdown`.
- **Elicitation (`clientCapabilities.elicitation`)**: When the client advertises elicitation form support, `ox acp` registers the read-only `ask_user` tool backed by `elicitation/create`, validating flat primitive JSON Schemas before sending prompts to the client.
- **Session-scoped `mcpServers`**: `session/new`, `session/load`, `session/resume`, and `session/fork` accept an optional `mcpServers` array of `stdio` and `http` servers (`sse`, unknown transports, invalid names or endpoints, and duplicate names return `-32602`). When non-empty, `ox acp` spawns a session-scoped `ox-plugin-mcp` instance, layers its tools ahead of colliding workspace MCP server namespaces, and shuts it down when the session closes.

To keep `read`, `write`, `edit`, and `bash` executing locally through `ox-plugin-tools` even when the client advertises `fs` or `terminal` capabilities, set `[acp].proxy_client_capabilities = false` in [ACP Configuration]. Elicitation remains governed by `clientCapabilities.elicitation`.

## Concurrent Sessions, Queueing, and Steering

Each live ACP session runs on its own background worker task, and outbound frames are serialized through a single writer task:

- **Concurrent sessions**: Multiple sessions can execute `session/prompt` turns, await independent `session/request_permission` responses, update modes or config options, and close independently without blocking one another.
- **Per-session FIFO prompt queueing**: Sending `session/prompt` to a session that already has an active turn queues the prompt in FIFO order and executes it after the active turn completes (including after mid-turn auto-compaction) against the updated conversation history. `session/cancel` cancels both the active turn and all queued prompts on that session, whereas `$/cancel_request` / `$/cancelRequest` cancels only the targeted active or queued request ID.
- **Mid-turn steering (`_session/steering`)**: `initialize` advertises `agentCapabilities._meta.steering = true` (see [Mid-Stream Steering]). Clients can send `_session/steering` with `{ sessionId, prompt, mode }` while a turn is active, where `prompt` accepts the same string or content-block array as `session/prompt` and `mode` is `"queue"` (default, injected at the next agent loop boundary) or `"interrupt"` (cancels the active stream or tool batch and injects immediately). Invalid modes or empty payloads return `-32602`, and unknown or idle sessions return `-32600`.

## Private Session Extensions

In addition to `steering`, `initialize` advertises `rewind`, `compact`, `btw`, `detachTask`, and `contextMetadata` under `agentCapabilities._meta`:

- **`_session/rewind`**: Rewinds an idle session before zero-based active user turn `turnIndex`. By default it restores pre-edit file snapshots while skipping externally modified files. Pass `restoreFiles: false` for a chat-only rewind, `filesOnly: true` to restore files without rewinding conversation history (requires persistence and cannot be combined with `restoreFiles: false`), or `forceOverwrite: true` to overwrite conflicting files. When persistence is enabled and `filesOnly` is `false`, the rewind is persisted to SQLite. The server emits a `session_rewound` update and resolves with `{ turnIndex, messageCount, messages, restoredFiles, bashCommands }`. Calling `_session/rewind` while a prompt turn is active returns `-32600`.
- **`_session/compact`**: Queues manual compaction with optional `focus`, streams `compaction_update` frames via `session/update`, and resolves with `{ compacted: true, beforeMessages, afterMessages, summaryChars }` once committed or `{ compacted: false, reason }` when there is nothing to compact or the request is cancelled.
- **`_session/btw`**: Runs a single-turn, tool-free, read-only ephemeral fork over the session's current history without writing to SQLite. Streamed `session/update` notifications carry `params._meta.btwId` matching the request's `btwId`, and the request resolves with `{ ok, btwId, stopReason }` plus optional `usage`.
- **`_session/detach_task`**: Signals the active turn to promote any armed backgroundable foreground tool call to the background. Accepts either a JSON-RPC request (resolving with `{ detached }`) or a fire-and-forget notification.
- **`_session/context_metadata`**: Returns static context metadata for `sessionId`, including `promptBreakdown`, `toolSchemaTokens`, `toolCount`, `deferredToolsLoaded`, and optional compaction thresholds. Read-only observers can call this method without mutation access.

## Session Modes and Configuration Options

`session/new`, `session/load`, `session/resume`, and `session/fork` return both `modes` (`currentModeId` and `availableModes`) and `configOptions` reflecting the active session state. Passing `readOnly: true` to `session/fork` restricts the forked session's tool registry and subagent spawner to read-only tools and preserves that restriction across plugin manifest refreshes:

- `mode` (`category = "mode"`): switches the active session mode (`auto`, `plan`, `manual`, `yolo`). Availability matches TUI `/mode` and [Permissions]: `auto` is advertised and accepted only when a permission classifier plugin or `PermissionRequest` command hook is active, and requesting `auto` without one returns `-32602` (`Invalid params`).
- `model` (`category = "model"`): lists configured [`[models.<key>]`][Configuration] entries (plus the active model when running with an explicit model override) and switches the active model for subsequent turns and plugin requests.
- `thought_level` (`category = "thought_level"`): lists `"default"` followed by the active model's catalog-supported [reasoning effort][Models] levels. When the active model does not support reasoning effort, `thought_level` is omitted from `configOptions` and updates to it return `-32602`.

Clients can switch modes with `session/set_mode` (`{ sessionId, modeId }`) or update any option with `session/set_config_option` (`{ sessionId, configId, value }`). Both methods validate against the active session's available options, reject unknown IDs or unsupported values with `-32602`, and emit `session/update` notifications (`current_mode_update` when the mode changes and `config_option_update` with the refreshed `configOptions` array).

## Slash Commands, Skills, and Plugin Commands

Immediately after responding to `session/new`, `session/load`, `session/resume`, or `session/fork`, `ox acp` emits an `available_commands_update` notification containing a deterministically sorted `availableCommands` array (without leading `/`, with optional `input.hint` argument hints). When a plugin restarts, `ox acp` refreshes plugin commands via [`command/list`][Plugin Methods] (falling back to manifest declarations) and re-emits `available_commands_update` across live sessions using that plugin.

Advertised commands include headless built-ins ([`/compact`][Compaction], `/context`, `/doctor`, `/effort`, `/mode`, and `/model`), user-invocable [skills][Skills] (`/<skill>`), and qualified plugin commands (`/<plugin>:<command>`, also invocable by unique suffix). TUI-only commands such as `/clear`, `/quit`, `/theme`, `/diff`, `/palette`, and `/help` are omitted.

When `session/prompt` begins with a cataloged slash command:

- **Immediate commands**: `/context`, `/doctor`, `/mode`, `/model`, `/effort`, and plugin commands returning Markdown or system text execute immediately, even while another prompt turn is in flight, without mutating conversation history or waiting behind queued prompts. They emit an `agent_message_chunk` (plus `current_mode_update` or `config_option_update` when configuration changes) and resolve with `stopReason = "end_turn"`.
- **Queued commands**: `/compact`, user-invocable skills, and plugin commands returning prompt text serialize FIFO behind any active turn. Skill and plugin prompt expansions replace the leading text block while preserving trailing attachments.
- **Pass-through**: Uncataloged inputs starting with `/` (such as `/Users/example/path`) pass through to the model untouched.

## Permissions

When a tool call is not resolved by a `PermissionRequest` hook or the session cache, `ox acp` sends `session/request_permission` with `locations` attached when the tool targets a file path. Cacheable requests offer four options (`allow_once`, `allow_always`, `reject_once`, `reject_always`), while uncacheable requests offer only `allow_once` and `reject_once` (see [Interactive Approval] for caching rules). When `bash` routes through `clientCapabilities.terminal`, it bypasses the session permission cache and offers only `allow_once` and `reject_once` so host-sandboxed approvals are not reused on an unsandboxed client terminal. Any error, cancellation, unknown option, or closed channel denies the tool call, and cached decisions stay in memory for the active session only (never persisted across reconnects, `session/load`, `session/resume`, `session/fork`, or `session/close`).

In `plan` mode, when the agent invokes `exit_plan_mode` to request leaving planning posture, `ox acp` bridges the confirmation through `session/request_permission` with `kind = "switch_mode"` and two options (`allow_once` and `reject_once`). Selecting `allow_once` exits `plan` mode to `auto` (when a permission classifier is active) or `manual` and emits both `current_mode_update` and `config_option_update` notifications. Any other response keeps the session in `plan` mode.

## Streaming Updates

During `session/prompt` and `session/load` history replay, `ox acp` emits `session/update` notifications:

- `user_message_chunk`: replayed user text, image, audio, and resource attachment blocks during `session/load`.
- `agent_message_chunk`: incremental assistant text (`content.type = "text"`).
- `agent_thought_chunk`: incremental reasoning text (`content.type = "text"`).
- `tool_call`: tool invocation start with `toolCallId`, `kind`, `title`, `name`, `status = "in_progress"`, `rawInput`, and `locations` when the arguments reference a file path.
- `tool_call_update`: in-flight progress and completion updates identified by `toolCallId`. Tool calls reporting live progress, such as foreground `invoke_subagent` runs, emit `status = "in_progress"` updates with `title` formatted as `<base title> (<detail>)`. The final update restores the base `title` with `status = "completed"` or `"failed"`, `locations` (enriched with the diff's `start_line` when available), and `rawOutput`. Its `content` field carries structured `diff` entries for file edits and writes (with `oldText: null` for newly created files) or a plain text fallback.
- `usage_update`: context window usage (`used` and `size`) and optional cumulative USD `cost` emitted after each model turn that reports token usage.
- `current_mode_update`: active session mode change with `currentModeId`, emitted on `session/set_mode`, `session/set_config_option` (`mode`), `/mode`, agent-initiated `exit_plan_mode` transitions, and `auto` → `manual` downgrades when a permission-classifier plugin becomes unavailable.
- `config_option_update`: refreshed `configOptions` array emitted when `mode`, `model`, or `thought_level` changes.
- `available_commands_update`: deterministically ordered `availableCommands` array emitted after `session/new`, `session/load`, `session/resume`, `session/fork`, and plugin restarts.
- `steering_injected`: emitted when a mid-turn `_session/steering` message is injected into the conversation, carrying `mode` (`"queue"` or `"interrupt"`) and the encoded `content` block array. If a [`UserPromptSubmit` hook][Hooks] blocks a user steering message, the server skips injection and persistence and emits a warning `notice` (or an `agent_thought_chunk` fallback when `clientCapabilities.session.notices` is not advertised).
- `session_rewound`: emitted when `_session/rewind` completes, carrying `turnIndex`, `messageCount`, `restoredFiles`, and `filesOnly`.
- `compaction_update` and `notice`: emitted when the client advertises `clientCapabilities.session.compaction` or `clientCapabilities.session.notices` during `initialize`. Clients that do not advertise these capabilities receive concise `agent_thought_chunk` fallback updates for compaction events (`[compaction]` prefixed) and warning notices. Keyed plugin `host/notice` updates (which carry optional `key`, `startedAtMs`, `level: "accent"`, and omit `message` to clear) are omitted without fallback when `clientCapabilities.session.notices` is not advertised.
- `team_update`: emitted when the client advertises `clientCapabilities.session.team` during `initialize` and a session spawns background subagents or teammates. Structured payloads cover `spawned`, `state_changed`, and incremental `agent_event` updates for streaming text, tool execution, errors, and rejected prompts. Clients that do not advertise `clientCapabilities.session.team` receive `[team]`-prefixed `agent_thought_chunk` summaries only for `spawned` and `state_changed` lifecycle transitions and omit incremental subagent execution events.

## Background Subagents

Each live ACP session owns an isolated [Subagent] team and in-memory peer mailbox (`root` plus any spawned background subagents or persistent teammates):

- **Peer mail delivery**: Completion notifications and peer messages sent to `root` are replayed into the next root `session/prompt` turn via steering and pruned from the inbox once injected.
- **Subagent-safe permission scoping**: Tool approval requests originating from background subagents are session-scoped rather than tied to the active root prompt turn. Completing or cancelling a single root prompt does not deny pending subagent permission prompts.
- **Clean teardown**: `session/close`, `shutdown`, and stdio disconnect deny pending session-scoped permissions while draining new permission requests, cancel and await all background subagents, and unregister the session mailbox before running `SessionEnd` hooks or acknowledging `session/close`.

## Stop Reasons and Usage

`session/prompt` resolves with `{ "stopReason": "..." }` and, whenever the turn reported provider usage, includes a `usage` object carrying `inputTokens`, `outputTokens`, `totalTokens`, and any non-zero `thoughtTokens`, `cachedReadTokens`, or `cachedWriteTokens`:

- `end_turn`: model finished the turn normally.
- `max_tokens`: model hit the configured output token limit.
- `max_turn_requests`: agent reached `--max-turns`.
- `cancelled`: cancelled by `session/cancel`, `session/close`, `$/cancel_request`, `$/cancelRequest`, `shutdown`, or client EOF.

[ACP Configuration]: ../core/configuration.md#acp
[Compaction]: ../core/compaction.md
[Configuration]: ../core/configuration.md#modelsname
[Hooks]: hooks.md
[Interactive Approval]: ../core/permissions.md#interactive-approval
[Mid-Stream Steering]: ../core/steering.md
[Models]: ../core/models.md#reasoning-effort-clamping
[Permissions]: ../core/permissions.md#session-modes
[Plugin Methods]: ../plugins/methods.md#commandlist
[Provider]: ../core/cli.md#provider-flags
[Session]: ../core/cli.md#session-flags
[Sessions]: ../core/sessions.md
[Skills]: skills.md
[Subagent]: subagents.md
[Workspace]: ../core/cli.md#workspace-flags
