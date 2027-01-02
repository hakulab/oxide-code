---
title: Plugin Callbacks
description: Plugin-to-host JSON-RPC 2.0 callback schemas (host/*) for logging, permissions, tools, completions, hints, and agent messaging.
sidebar:
  order: 4
---

Plugins can send standardized `host/*` JSON-RPC requests or notifications back to the host while handling an in-flight request or asynchronously after `initialize`. See [Plugin Protocol] for concurrency, error codes, and transport rules, and [Plugin Methods] for host-to-plugin capability requests.

| Method                                       | Purpose                                                                                              |
| -------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| [`host/log`][host-log]                       | Emit structured diagnostic logs to the host log stream                                               |
| [`host/ask_permission`][host-ask-permission] | Prompt the unified host permission gate before sensitive operations                                  |
| [`host/invoke_tool`][host-invoke-tool]       | Invoke another registered tool through the host tool registry                                        |
| [`host/complete`][host-complete]             | Request a one-shot LLM completion using host profiles or models                                      |
| [`host/emit_hint`][host-emit-hint]           | Queue a dynamic contextual hint for the TUI status row (or optional `"hints"` slot)                  |
| [`host/send_message`][host-send-message]     | Deliver a direct or broadcast message through the active agent mailbox                               |
| [`host/list_peers`][host-list-peers]         | List registered peer identifiers and live cross-process `ox` sessions                                |
| [`host/standing_state`][host-standing-state] | Report the count of active standing hooks to keep the host alive                                     |
| [`host/notice`][host-notice]                 | Update or clear a keyed plugin status notice                                                         |
| [`host/enqueue_prompt`][host-enqueue-prompt] | Enqueue a prompt into a live or persisted session (waking idle, hydrating stopped, or steering busy) |
| [`host/select`][host-select]                 | Present an interactive single-choice picker overlay in TUI hosts                                     |
| [`host/list_commands`][host-list-commands]   | Query the live catalog of registered slash commands and keymap actions                               |
| [`task/started`][task-started]               | Notify the host that a plugin background task has started                                            |
| [`task/output`][task-output]                 | Stream incremental stdout or stderr chunks for a background task                                     |
| [`task/finished`][task-finished]             | Notify the host that a plugin background task has terminated                                         |

## `host/log`

Emits a structured diagnostic log entry to the host log stream. May be sent as either a request (replying `{}`) or a notification without `id`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 101,
  "method": "host/log",
  "params": {
    "level": "info",
    "message": "connected to upstream server",
    // Optional (omitted when unset)
    "target": "mcp"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 101,
  "result": {}
}
```

## `host/ask_permission`

Prompts the unified host permission gate (`PermissionRequest` hooks and any attached interactive handler) before executing a sensitive operation. See [Permissions].

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 102,
  "method": "host/ask_permission",
  "params": {
    "tool_name": "deploy",
    "arguments": {
      "environment": "staging"
    },
    // Optional (omitted when unset)
    "reason": "Deploys build artifacts to staging",
    "session_id": "session-1" // routes to a specific session in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 102,
  "result": {
    "decision": "allow",
    // Optional (omitted when unset)
    "reason": "Approved by user"
  }
}
```

## `host/invoke_tool`

Invokes another tool registered in the host tool registry after passing through [`PreToolUse` hooks][Hooks] and the unified permission gate (see [Permissions]):

- `PreToolUse` hooks run before permission evaluation and tool execution. A hook may rewrite `arguments` (passed to both the permission gate and the target tool) or block the call (`is_error: true`). Any `system_message` returned by a `PreToolUse` hook is omitted from `host/invoke_tool` results to preserve structured tool outputs.
- `is_error` defaults to `false` when omitted, and denied or unapproved calls return `is_error: true`.
- Foreground non-persistent `invoke_subagent` calls are treated as read-only when they select a `read_only` profile or a non-empty `allowed_tools` allowlist of registered read-only tools. When the parent session is in `"plan"` mode, those calls also run in `"plan"` mode.
- To prevent re-entrant deadlocks and recursive `Stop` loops, the host excludes the calling plugin from the `PreToolUse` and permission hook runner and from spawned child hook runners on `invoke_subagent` (with `max_stop_blocks = 0`).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 103,
  "method": "host/invoke_tool",
  "params": {
    "name": "read",
    "arguments": {
      "path": "Cargo.toml"
    },
    // Optional (omitted when unset)
    "session_id": "session-1" // routes to a specific session in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 103,
  "result": {
    "content": "[workspace]\n...",
    // Optional
    "is_error": false // defaults to false, omitted when false
  }
}
```

## `host/complete`

Requests a one-shot LLM completion through the host's configured [`[profiles]`, `[models]`, and `[providers]`][Configuration] tables. `profile` and `model` are mutually exclusive.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 104,
  "method": "host/complete",
  "params": {
    "prompt": "Summarize the recent diff.",
    // Optional (omitted when unset)
    "system": "Be concise.",
    "profile": "fast", // mutually exclusive with `model`
    "reasoning_effort": "low",
    "max_tokens": 512,
    "session_id": "session-1", // routes to a specific session in multi-session hosts
    "timeout_ms": 15000
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 104,
  "result": {
    "content": "Updated parser error handling.",
    // Optional (omitted when unset)
    "stop_reason": "end_turn" // "end_turn", "max_tokens", "tool_use", "stop_sequence", or a provider-specific finish reason
  }
}
```

## `host/emit_hint`

Queues a dynamic contextual hint for the [TUI status row (or optional `"hints"` slot)][TUI Hints]. Hints are normalized to a single line, capped at priority `20`, and subject to the host's TUI rate limits. Returns `accepted: true` when queued for TUI evaluation, or `accepted: false` with a `reason` for invalid hints and non-TUI hosts.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 105,
  "method": "host/emit_hint",
  "params": {
    "id": "review_tip",
    "text": "Run /review to inspect pending changes",
    // Optional
    "priority": 10 // defaults to 0, capped at 20
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 105,
  "result": {
    "accepted": true,
    // Optional (present when `accepted` is false, omitted when unset)
    "reason": "tui hint channel unavailable"
  }
}
```

## `host/send_message`

Delivers a message through the active [agent mailbox][Subagents]:

- **Direct delivery**: Sends to a registered in-process peer or another live `ox` session (`session:<id>`).
- **Broadcast (`"*"`)**: Sends to every registered in-process peer other than the sender, without crossing process boundaries.
- **Errors**: Returns `-32602` (`invalid params`) when `to`, `body`, or an explicit `from` is blank, when no agent mailbox is attached, or when `to` names an unknown peer. Returns `-32603` (`internal error`) when a cross-process session peer is unreachable.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 106,
  "method": "host/send_message",
  "params": {
    "to": "reviewer",
    "body": "Diff is ready for inspection.",
    // Optional (omitted when unset)
    "from": "worker", // defaults to the calling plugin's name
    "session_id": "session-1" // routes to a specific session mailbox in multi-session hosts
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 106,
  "result": {
    "delivered_to": ["reviewer"]
  }
}
```

## `host/list_peers`

Lists all peer identifiers currently registered in the active agent mailbox together with live cross-process `ox` sessions (`session:<id>`) in sorted order:

- **Parameters**: Accepts either `{}` or `null` for `params`, and returns an empty `peers` array when no agent mailbox is attached.
- **Session metadata (`sessions`)**: Present when other live `ox` sessions are discovered (omitted when empty).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 107,
  "method": "host/list_peers",
  "params": {
    // Optional (omitted when unset)
    "session_id": "session-1" // routes to a specific session mailbox in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 107,
  "result": {
    "peers": ["lead", "reviewer", "session:abc123"],
    // Optional (omitted when empty)
    "sessions": [
      {
        "peer_id": "session:abc123",
        "session_id": "abc123",
        "pid": 4242,
        "cwd": "/workspace/repo",
        // Optional (omitted when unset)
        "repo_root": "/workspace/repo",
        "title": "Backend"
      }
    ]
  }
}
```

## `host/standing_state`

Reports the number of currently active standing hooks or schedules owned by the plugin. May be sent as a notification (without `id`) or as a request (replying `{}`). The host tracks counts per plugin, resets a plugin's count to `0` on disconnect, and keeps pooled workspaces and auto-started daemons alive while the total active count is greater than `0`.

Notification:

```json
{
  "jsonrpc": "2.0",
  "method": "host/standing_state",
  "params": {
    "active_count": 1
  }
}
```

## `host/notice`

Updates or clears a keyed plugin status notice, sent either as a notification (without `id`) or as a request (replying `{}`).

- **Clearing**: Omitting `message` or setting it to `null` clears the notice identified by `key`.
- **Session routing**: When `session_id` is set in a multi-session host, the notice and its disconnect clear route only to that session, subject to workspace isolation for workspace-scoped plugins.
- **Headless hosts**: Hosts without an attached notice sink ignore `host/notice` cleanly.

Notification:

```jsonc
{
  "jsonrpc": "2.0",
  "method": "host/notice",
  "params": {
    "key": "goal-check",
    // Optional (omitting or setting null clears the notice)
    "message": "Evaluating goal criteria...",
    "started_at_ms": 1776038400000,
    "severity": "info", // "info" (default), "warn", "error", or "accent"
    "session_id": "session-1" // routes to a specific session in multi-session hosts
  }
}
```

## `host/enqueue_prompt`

Enqueues a prompt onto a live or persisted session.

- **Live idle**: When the target session is live and idle with `wake_if_idle: true` (default), the host starts a new turn and broadcasts updates to attached clients (`delivery: "started_turn"`).

- **Busy session**:

  - `steer_if_busy: true` (default): queues the prompt as mid-turn steering (`delivery: "queued_steering"`).
  - `steer_if_busy: false` with `wake_if_idle: true`: queues a fresh next turn (`delivery: "started_turn"`) in both daemon sessions and standalone `--no-daemon` TUI (where standalone TUI routes it through the root mailbox without injecting it into steering).
  - `steer_if_busy: false` with `wake_if_idle: false`: rejects the request with `accepted: false` and `delivery: "session_not_found"`.

- **Stopped persisted sessions on `ox daemon`**: With a configured SQLite session store, daemon-global plugins targeting a stopped persisted session with `wake_if_idle: true` hydrate that session on demand when neither the session nor any ancestor is archived and its working directory still exists. The daemon closes the worker once it becomes idle and detached unless a client attaches before it exits.

- **Workspace isolation**: Workspace-scoped plugins may target only live sessions registered in their own workspace.

- **Defaults and errors**:

  - Omitting `session_id` defaults to the active session when available, and omitting `source` defaults to the calling plugin's name.
  - Blank `prompt` values return `-32602` (`invalid params`).
  - The host returns `accepted: false` with `delivery: "session_not_found"` when no matching session or enqueue handler is available, when the session is archived or missing its working directory, or when `wake_if_idle: false` prevents waking an idle or stopped session (or queuing a busy session with `steer_if_busy: false`).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 108,
  "method": "host/enqueue_prompt",
  "params": {
    "prompt": "Run the scheduled health check.",
    // Optional (omitted when unset)
    "session_id": "session-1",
    "source": "schedule",
    "wake_if_idle": true, // defaults to true
    "steer_if_busy": true // defaults to true (false queues a fresh next turn)
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 108,
  "result": {
    "accepted": true,
    "delivery": "started_turn" // "started_turn", "queued_steering", or "session_not_found"
  }
}
```

## `host/select`

Presents an interactive single-choice filterable picker overlay in standalone (`--no-daemon`) TUI hosts without exposing terminal widget trees on the wire. While `host/select` (or `host/ask_permission`) awaits human input, the host pauses the active RPC timeout clock and resumes it once the callback returns.

- **Standalone TUI hosts (`--no-daemon`)**: Renders an inline filterable picker above the input box. Dismissing with `Esc` returns `cancelled: true`, and setting `allow_custom: true` lets the user submit free-text input in `custom_value` when no item matches.
- **Daemon-attached TUI, headless, and ACP hosts**: Returns `{ "cancelled": true, "unsupported": true }` cleanly.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 109,
  "method": "host/select",
  "params": {
    "title": "Command Palette",
    "items": [
      {
        "id": "cmd:compact",
        "label": "/compact",
        // Optional (omitted when unset)
        "description": "Summarize earlier conversation turns",
        "shortcut": null,
        "group": "Commands"
      }
    ],
    // Optional (omitted when unset)
    "placeholder": "Type to filter...",
    "allow_custom": false, // defaults to false, omitted when false
    "session_id": "session-1" // routes to a specific session in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 109,
  "result": {
    "cancelled": false,
    // Optional (omitted when unset)
    "selected_id": "cmd:compact",
    "custom_value": null,
    // Present and true on hosts without interactive picker support (omitted when false)
    "unsupported": false
  }
}
```

## `host/list_commands`

Returns the host's live catalog of registered slash commands (built-ins, skills, and plugin commands) and allowlisted keymap actions in standalone (`--no-daemon`) TUI hosts. Accepts either `{}` or `null` for `params`, and returns an empty `commands` array when no UI catalog handler is attached (such as daemon-attached TUI, headless, or ACP hosts).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 110,
  "method": "host/list_commands",
  "params": {
    // Optional (omitted when unset)
    "session_id": "session-1"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 110,
  "result": {
    "commands": [
      {
        "name": "compact",
        "description": "Compact conversation history ([focus])",
        "source": "built_in", // "built_in", "plugin:<name>", or "skill"
        // Optional (omitted when unset or false)
        "usage": "[focus]",
        "requires_args": false,
        "aliases": []
      }
    ],
    // Optional (omitted when empty)
    "actions": [
      {
        "id": "toggle-expand",
        "description": "Toggle expanded thinking and tool output",
        // Optional (omitted when unbound)
        "shortcut": "Ctrl+O"
      }
    ]
  }
}
```

## `task/started`

Notification emitted by a plugin (without `id`) when a background task starts. The host attributes the task to the sending plugin, tracks it until `task/finished` or plugin disconnect, and surfaces it in the interactive [TUI background task strip][TUI Tasks].

Notification:

```jsonc
{
  "jsonrpc": "2.0",
  "method": "task/started",
  "params": {
    "task_id": "task-1",
    "kind": "bash",
    "label": "cargo test",
    // Optional (omitted when unset)
    "description": "Run workspace test suite",
    "output_path": "/tmp/ox-task-1.log",
    "agent_id": "root",
    "session_id": "session-1" // routes completion notifications to a specific session in multi-session hosts
  }
}
```

## `task/output`

Notification emitted by a plugin (without `id`) with an incremental UTF-8 output chunk for an active background task.

Notification:

```jsonc
{
  "jsonrpc": "2.0",
  "method": "task/output",
  "params": {
    "task_id": "task-1",
    "stream": "stdout", // "stdout" or "stderr"
    "chunk": "running 12 tests...\n",
    // Optional (omitted when unset)
    "session_id": "session-1" // routes task updates to a specific session in multi-session hosts
  }
}
```

## `task/finished`

Notification emitted by a plugin (without `id`) when a background task reaches a terminal state. In interactive and headless `ox` sessions with a mailbox, the host delivers a completion notice to the originating `agent_id` (defaulting to `"root"`).

Notification:

```jsonc
{
  "jsonrpc": "2.0",
  "method": "task/finished",
  "params": {
    "task_id": "task-1",
    "state": "completed", // "completed", "failed", or "cancelled"
    // Optional (omitted when unset)
    "exit_code": 0,
    "summary": "All tests passed",
    "session_id": "session-1" // routes completion notifications to a specific session in multi-session hosts
  }
}
```

[Configuration]: ../core/configuration.md#models-and-providers
[Hooks]: ../extensions/hooks.md
[host-ask-permission]: #hostask_permission
[host-complete]: #hostcomplete
[host-emit-hint]: #hostemit_hint
[host-enqueue-prompt]: #hostenqueue_prompt
[host-invoke-tool]: #hostinvoke_tool
[host-list-commands]: #hostlist_commands
[host-list-peers]: #hostlist_peers
[host-log]: #hostlog
[host-notice]: #hostnotice
[host-select]: #hostselect
[host-send-message]: #hostsend_message
[host-standing-state]: #hoststanding_state
[Permissions]: ../core/permissions.md
[Plugin Methods]: methods.md
[Plugin Protocol]: protocol.md#plugin-to-host-callbacks
[Subagents]: ../extensions/subagents.md#background-execution-and-live-preview
[task-finished]: #taskfinished
[task-output]: #taskoutput
[task-started]: #taskstarted
[TUI Hints]: ../tui/tui.md#tuihints
[TUI Tasks]: ../tui/tui.md#tuitasks
