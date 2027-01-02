---
title: Plugin Protocol
description: Stdio NDJSON JSON-RPC 2.0 wire protocol, lifecycle, callbacks, and cancellation for out-of-process oxide-code plugins.
sidebar:
  order: 2
---

`oxide-code` hosts long-lived out-of-process plugins over stdio using newline-delimited JSON-RPC 2.0 (NDJSON), where each message is a single UTF-8 JSON object terminated by `\n`.

Plugins should emit structured operational diagnostics via [`host/log`][host-log]. The host pipes raw plugin stderr to the log file at `INFO` (skipping blank lines) so diagnostics never corrupt the TUI, attaches the recent stderr tail to `WARN` or `ERROR` logs on startup failure or unexpected exit, and terminates the child process on exit.

```mermaid
---
config:
  sequence:
    mirrorActors: false
    messageMargin: 40
    boxMargin: 12
    height: 48
---
sequenceDiagram
  participant Host as Host (ox)
  participant Plugin as Plugin Process
  Host->>Plugin: initialize (version, config)
  Plugin-->>Host: Plugin manifest (tools, commands, hooks, ...)
  Host->>Plugin: tool/call, command/invoke, ...
  opt Re-entrant callbacks while request is in flight
    Plugin->>Host: host/* callbacks (log, complete, ...)
    Host-->>Plugin: JSON-RPC result or error
  end
  opt Caller cancels in-flight request
    Host--)Plugin: $/cancelRequest (id)
  end
  Plugin-->>Host: JSON-RPC result or -32800 RequestCancelled
  Host->>Plugin: shutdown
  Plugin-->>Host: {}
```

## Configuration

Plugins are configured in [`config.toml`][Configuration] via `[[plugins]]` entries:

```toml title="config.toml"
[[plugins]]
name = "example"
command = ["/path/to/my-plugin", "--stdio"]
timeout_ms = 30000
env = { EXAMPLE_MODE = "strict" }
config = { mode = "strict", retries = 3 }
```

| Field                | Type                  | Default                               | Description                                                                                                                                  |
| -------------------- | --------------------- | ------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`               | `string`              | Required                              | Human-readable plugin name                                                                                                                   |
| `command`            | `string[]`            | `[]`                                  | Executable and arguments to spawn (required for enabled non-official plugins, optional for overrides)                                        |
| `enabled`            | `boolean`             | `true`                                | Whether the plugin is active (`false` disables the plugin, including auto-enabled official plugins)                                          |
| `timeout_ms`         | `integer`             | `30000`                               | Per-request timeout in milliseconds (`0` disables per-RPC timeouts for long-running calls while keeping `initialize` and `shutdown` bounded) |
| `startup_timeout_ms` | `integer`             | `timeout_ms` (if positive) or `30000` | `initialize` handshake timeout in milliseconds (`0` disables the host-side `initialize` timeout for plugins that enforce their own budgets)  |
| `env`                | `map<string, string>` | None                                  | Extra environment variables for the child process                                                                                            |
| `config`             | `any`                 | `{}`                                  | Opaque plugin configuration forwarded in `initialize`                                                                                        |

## Lifecycle Requests

### `initialize`

Sent immediately after spawning the plugin. The host advertises `protocol_version`, `supported_protocol_versions`, `capabilities` (`cancellation` and supported `host_callbacks`), and the plugin's `[[plugins]].config` value verbatim (default `{}`). The plugin responds with its plugin manifest.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocol_version": 1,
    "supported_protocol_versions": [1],
    "capabilities": {
      "cancellation": true,
      "host_callbacks": [
        "host/ask_permission",
        "host/complete",
        "host/emit_hint",
        "host/enqueue_prompt",
        "host/invoke_tool",
        "host/list_commands",
        "host/list_peers",
        "host/log",
        "host/notice",
        "host/select",
        "host/send_message",
        "host/standing_state"
      ]
    },
    "config": { "mode": "strict" } // defaults to {}
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "name": "example",
    "version": "0.1.0",
    "protocol_version": 1, // or `supported_protocol_versions`
    // Optional
    "capabilities": {
      // All flags default to false when omitted
      "cancellation": true,
      "dynamic_commands": true,
      "dynamic_prompt_sections": false,
      "background_tasks": false,
      "task_detach": false,
      "service_restart": false,
      "permission_classifier": false,
      "stats_summary": false,
      "standing_hooks": false,
      "provider_auth": false,
      "prompt_suggest": false
    },
    "tools": [
      {
        "name": "example_tool",
        "description": "Run an example action",
        "input_schema": { "type": "object" },
        // Optional
        "deferred": false, // defaults to false
        "read_only": false, // defaults to false
        "parallel_safe": false, // defaults to false
        "backgroundable": false, // defaults to false
        "subagent_only": false, // defaults to false
        "display_arg": "path"
      }
    ],
    "commands": [
      {
        "name": "example",
        "description": "Run example command",
        // Optional
        "default_keybinding": "ctrl+e"
      }
    ],
    "hooks": [
      {
        "event": "PreToolUse",
        // Optional
        "matchers": ["bash"], // empty or ["*"] matches all
        "on_error": "allow", // "allow" (default) or "block"
        "stage": "policy" // PermissionRequest only: "policy" (default) or "classifier"
      }
    ],
    "prompt_sections": [
      {
        "name": "example_guidelines",
        "content": "Follow example plugin conventions."
      }
    ],
    "attachment_converters": ["application/pdf", "video/*"],
    "hints": [
      {
        "id": "example_tip",
        "text": "Run /example for quick actions",
        // Optional
        "priority": 10 // defaults to 0
      }
    ],
    "compaction": true, // defaults to false
    "services": [
      {
        "name": "remote",
        "state": "ready", // "ready", "auth_required", "degraded", "failed", or "unknown"
        // Optional
        "summary": "3 tools"
      },
      {
        "name": "offline",
        "state": "failed",
        // Optional
        "error": "connection refused"
      }
    ],
    "diagnostics": [
      {
        "name": "policy",
        "status": "pass", // "pass", "warn", "fail", or "unknown"
        "summary": "2 active guard rule(s)",
        // Optional
        "details": ["[active] file-edits (PermissionRequest [edit, write], modes: auto, manual): allow 1, ask 4, deny 0"]
      }
    ]
  }
}
```

Each entry in `tools` accepts these optional fields:

- `deferred` (`boolean`, default `false`): When `true`, the host includes the tool's full schema in subsequent requests once the model loads it via `load_tool_schemas` or calls the tool directly. Active schemas carry across prompts and may be pruned during compaction.
- `read_only` (`boolean`, default `false`): When `true`, the tool declares that it does not modify state and stays available when [`read_only` filtering][Subagents] is active. Tools that omit `read_only` or set it to `false` are excluded under `read_only` filtering.
- `parallel_safe` (`boolean`, default `false`): When `true`, the host may execute invocations of this tool concurrently with other `parallel_safe` tool calls (including concurrent calls to the same tool) in the same assistant turn. This flag is independent of `read_only`.
- `backgroundable` (`boolean`, default `false`): When `true` and the plugin advertises `capabilities.task_detach`, the host can promote an active foreground `tool/call` for this tool to a background task via `task/detach`.
- `subagent_only` (`boolean`, default `false`): When `true`, the host excludes the tool from the root agent's tool registry and exposes it only to spawned subagents (still subject to `read_only` and `allowed_tools` filtering).
- `display_arg` (`string`, optional): Argument property name whose value summarizes the call in UI headers while running. The host extracts strings, string arrays (joined with `", "`), numbers, or booleans, normalizes to one line (max 120 chars), and omits `display_arg` from model provider requests.

`command/invoke` always receives the raw `name` declared in the manifest, whether the user invoked `/<plugin>:<name>` or a unique bare `/<name>` suffix. Commands may also declare `inline_trigger` (for example `"$"`) so frontends offer inline completion alongside slash commands, and return `context_tags` with `mode: "prompt"` outputs. See [Commands] for TUI slash-command namespacing and resolution rules.

Each entry in `services` (omitted when empty) reports the health of a sub-service managed by the plugin:

- `name` (`string`): Stable sub-service identifier within the plugin.
- `state` (`"ready" | "auth_required" | "degraded" | "failed" | "unknown"`): Current sub-service health state. Hosts deserialize unrecognized future state values as `"unknown"`.
- `summary` (`string`, optional): Concise readiness detail.
- `error` (`string`, optional): Actionable detail when `state` is `"auth_required"`, `"degraded"`, or `"failed"`.

Each entry in `diagnostics` (omitted when empty) reports a plugin-owned diagnostic check surfaced by `ox doctor` under `plugin:<plugin_name>:<name>` (falling back to `diagnostic` when `name` is blank):

- `name` (`string`): Stable diagnostic identifier within the plugin.
- `status` (`"pass" | "warn" | "fail" | "unknown"`): Outcome severity. Hosts deserialize unrecognized future status values as `"unknown"` and report them as warnings.
- `summary` (`string`): One-line summary of the diagnostic outcome.
- `details` (`string[]`, optional): Supporting detail lines (omitted when empty).

#### Protocol Version and Capability Negotiation

During `initialize`, the host resolves a shared protocol version from the plugin manifest:

1. If `protocol_version` is present, the host accepts it when supported by the host (`[1]`) and rejects startup otherwise.
2. Otherwise, if `supported_protocol_versions` is non-empty, the host selects the highest version present in both lists and rejects startup if the sets are disjoint.
3. Otherwise, the host rejects startup because the manifest advertises no protocol version.

On version mismatch, `ox` terminates the child process and reports an incompatible-protocol error. Optional `capabilities` flags all default to `false` when omitted:

| Capability                | Purpose                                                                                   |
| ------------------------- | ----------------------------------------------------------------------------------------- |
| `cancellation`            | Handles `$/cancelRequest` notifications for in-flight requests                            |
| `dynamic_commands`        | Supports refreshing slash commands via `command/list`                                     |
| `dynamic_prompt_sections` | Supports per-workspace prompt sections via `prompt/sections`                              |
| `background_tasks`        | Streams background task notifications and handles `task/cancel`                           |
| `task_detach`             | Handles `task/detach` requests to promote foreground `tool/call` runs to background tasks |
| `service_restart`         | Supports restarting individual sub-services via `service/restart`                         |
| `permission_classifier`   | Acts as a permission classifier and unlocks [`Auto` session mode][Permissions]            |
| `stats_summary`           | Supports querying aggregated usage and spend via `stats/summary`                          |
| `standing_hooks`          | Maintains standing hooks and reports liveness via `host/standing_state`                   |
| `provider_auth`           | Resolves dynamic provider credentials and handles interactive login via `auth/*` RPCs     |
| `prompt_suggest`          | Provides non-blocking inline composer ghost-text suggestions via `prompt/suggest`         |

### `shutdown`

Requests graceful plugin termination.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 10,
  "method": "shutdown",
  "params": {}
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 10,
  "result": {}
}
```

### Crash Recovery and Automatic Restarts

For subprocess-backed plugins, `ox` monitors transport health and automatically restarts a plugin when its process crashes or closes stdio unexpectedly:

- Concurrent callers hitting the same crashed generation share a single serialized restart attempt.
- The host retries up to 5 consecutive times with exponential backoff (`1s`, `2s`, `4s`, `8s`, `16s`), re-running `initialize` on each new process. Once a plugin stays healthy for more than `60s`, the consecutive restart counter resets so isolated glitches during long sessions do not accumulate.
- After recovery, the host replays the failed request at most once, and only when it was never dispatched to the dead process or is an explicitly read-only RPC (such as `command/list`, `prompt/sections`, `attachment/convert`, or `tool/call` for a `read_only: true` tool). Potentially mutating in-flight requests return the crash error without replaying.
- If all 5 restart attempts fail, the plugin is marked unavailable and subsequent requests fast-fail, directing users to run `/plugin reload`.
- Custom stream-backed clients and plugins explicitly closed via `shutdown` never auto-restart.
- In interactive TUI sessions, restart attempts appear in the notice bar (`Restarting plugin <name> (attempt N/5)...`), and exhaustion appends a transcript notice and a persistent unavailable pill.
- Run `/plugin` to open the live plugin and child-service status overlay, or `/plugin reload` to reread plugin settings and command hooks from disk before restarting and reloading all configured plugins in the background (without changing session sandbox or attachment policy), rewiring declared capabilities and clearing unavailable indicators on recovery.

## Capability Requests

After `initialize`, the host dispatches capability requests according to the plugin's declared manifest. See [Plugin Methods] for full request and response schemas:

| Method                                     | Purpose                                                                                     |
| ------------------------------------------ | ------------------------------------------------------------------------------------------- |
| [`tool/call`][tool-call]                   | Invoke a declared tool with JSON arguments and optional `cwd`, `session_id`, and `agent_id` |
| [`command/list`][command-list]             | Dynamically refresh the plugin's slash commands                                             |
| [`command/invoke`][command-invoke]         | Execute a slash command with runtime `context` and optional `view`                          |
| [`hook/invoke`][hook-invoke]               | Run a subscribed lifecycle hook with the event hook payload                                 |
| [`prompt/sections`][prompt-sections]       | Return dynamic system prompt sections for `cwd`                                             |
| [`prompt/suggest`][prompt-suggest]         | Return an optional single-line inline composer ghost-text suggestion for the active draft   |
| [`attachment/convert`][attachment-convert] | Convert an unsupported attachment into wire-neutral blocks                                  |
| [`compaction/compact`][compaction-compact] | Summarize older messages during automatic or manual compaction                              |
| [`task/cancel`][task-cancel]               | Cancel an active plugin background task by plugin-local `task_id`                           |
| [`task/detach`][task-detach]               | Promote an in-flight foreground `tool/call` request to a background task by `request_id`    |
| [`service/restart`][service-restart]       | Restart a single named sub-service managed by the plugin without restarting siblings        |
| [`stats/summary`][stats-summary]           | Query aggregated usage and spend totals over a time window with optional filters            |
| [`auth/resolve`][auth-resolve]             | Resolve dynamic provider credentials, headers, base URL override, and wire hints            |
| [`auth/login`][auth-login]                 | Run interactive provider authentication (cancellable via `$/cancelRequest`)                 |
| [`auth/status`][auth-status]               | Query stored provider authentication state and account metadata                             |
| [`auth/logout`][auth-logout]               | Clear stored provider credentials                                                           |

## Plugin-to-Host Callbacks

While handling an in-flight host request or asynchronously after `initialize`, a plugin may send JSON-RPC requests or notifications back to the host on stdout.

The host writes each callback response (`result` or `error`) to plugin stdin while continuing to await the original response. Unhandled methods return `-32601` (`method not found`), malformed parameters return `-32602` (`invalid params`), and notifications (no `id`) receive no reply. While an interactive callback (`host/select` or `host/ask_permission`) awaits human input, the host pauses the active request timeout clock and resumes it once the callback returns.

Standardized `host/*` callback methods (see [Plugin Callbacks] for full request and response schemas):

| Method                                       | Purpose                                                                                              |
| -------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| [`host/log`][host-log]                       | Emit structured diagnostic logs to the host log stream                                               |
| [`host/ask_permission`][host-ask-perm]       | Prompt the host permission gate before sensitive tool operations                                     |
| [`host/invoke_tool`][host-invoke-tool]       | Invoke another registered tool through the host tool registry                                        |
| [`host/complete`][host-complete]             | Request a one-shot LLM completion using host profiles or models                                      |
| [`host/emit_hint`][host-emit-hint]           | Queue a dynamic contextual hint for the TUI status row (or optional `"hints"` slot)                  |
| [`host/send_message`][host-send-message]     | Deliver a direct or broadcast message through the agent mailbox                                      |
| [`host/list_peers`][host-list-peers]         | List registered peer identifiers and live cross-process `ox` sessions                                |
| [`host/standing_state`][host-standing-state] | Report active standing hook count to keep daemons and workspaces alive                               |
| [`host/notice`][host-notice]                 | Update or clear a keyed plugin status notice                                                         |
| [`host/enqueue_prompt`][host-enqueue-prompt] | Enqueue a prompt into a live or persisted session (waking idle, hydrating stopped, or steering busy) |
| [`host/select`][host-select]                 | Present an interactive single-choice picker overlay in TUI hosts                                     |
| [`host/list_commands`][host-list-commands]   | Query the live catalog of registered slash commands and keymap actions                               |
| [`task/started`][task-started]               | Notify the host that a plugin background task has started                                            |
| [`task/output`][task-output]                 | Stream incremental stdout or stderr chunks for a background task                                     |
| [`task/finished`][task-finished]             | Notify the host that a plugin background task has terminated                                         |
| [`auth/challenge`][auth-challenge]           | Emit interactive login URLs or device codes during `auth/login`                                      |

## Concurrency and Cancellation (`$/cancelRequest`)

The host transport is full-duplex and correlates responses by JSON-RPC `id`, so multiple host-to-plugin requests can be in flight simultaneously and complete in any order.

Plugin-initiated requests dispatch concurrently so re-entrant callbacks do not deadlock, while plugin-initiated notifications run in stream order before subsequent responses.

When a caller cancels an in-flight request (on user interrupt, dropped future, or per-request timeout), the host sends an LSP-style `$/cancelRequest` notification naming the cancelled request `id`:

```json
{
  "jsonrpc": "2.0",
  "method": "$/cancelRequest",
  "params": {
    "id": 2
  }
}
```

- **Plugin response**: Abort any in-flight work associated with `id` when practical, and either reply with JSON-RPC error code `-32800` (`RequestCancelled`) or omit a response for that `id`.
- **Host handling**: The host keeps the connection open after cancellation or timeout and discards any late response matching the cancelled `id`.
- **Callback cancellation**: Plugins may also send `$/cancelRequest` for in-flight `host/*` callback IDs. The host cancels the matching callback token, as well as any remaining callbacks if the plugin disconnects.

## Wire Compatibility and Schema Diff Gate

Within protocol v1, wire messages follow strict additive-evolution rules:

- **Unknown fields**: Ignored during deserialization.
- **Forward-compatible variants**: Unrecognized `services[].state` and `diagnostics[].status` values deserialize as `"unknown"`, and unrecognized tagged elements inside `ToolDisplay.blocks`, `StatusLineOutput.regions`, and `WireMessage.content` are skipped so older v1 hosts and plugins degrade cleanly while non-array values still fail deserialization.
- **Additive changes**: Permitted within v1, including new optional fields with defaults, widening a field to nullable, and new enum or tagged-union variants for decoders that tolerate unknown variants (older hosts reject unknown hook events before negotiation).
- **Schema drift check**: `wire_schema_matches_golden` detects any wire schema drift against `schemas/v1/wire-schema.json` (regenerated via `UPDATE_WIRE_SCHEMA=1`), and `v1_wire_types_tolerate_unknown_fields` enforces unknown-field tolerance (see [Testing]).

## Conformance Test Harness (`ox plugin test`)

Validate any out-of-process plugin executable or configured plugin name offline with:

```bash
ox plugin test <TARGET> [--config <PATH>] [--timeout-ms <MS>] \
  [--plugin-config <JSON>] [--json] [-- <ARGS>...]
```

Target resolution checks, in order:

1. Direct invocation when trailing `-- <ARGS>...` are passed or `<TARGET>` contains `/`.
2. A matching `[[plugins]]` entry in `--config` (or the default `config.toml`), falling back to the official plugin binary when `command` is omitted.
3. Official plugin names and executables on `PATH` or adjacent to `ox`.

The harness stubs `host/*` callbacks offline (no network or LLM calls) and checks `initialize`, declared capabilities, malformed-request handling, `$/cancelRequest` tolerance, and `shutdown` in order. It exits `0` when all checks pass and non-zero otherwise. Pass `--json` for a structured JSON report.

[attachment-convert]: methods.md#attachmentconvert
[auth-challenge]: methods.md#authchallenge-notification
[auth-login]: methods.md#authlogin
[auth-logout]: methods.md#authlogout
[auth-resolve]: methods.md#authresolve
[auth-status]: methods.md#authstatus
[command-invoke]: methods.md#commandinvoke
[command-list]: methods.md#commandlist
[Commands]: ../tui/commands.md#plugin-commands
[compaction-compact]: methods.md#compactioncompact
[Configuration]: ../core/configuration.md#plugins
[hook-invoke]: methods.md#hookinvoke
[host-ask-perm]: callbacks.md#hostask_permission
[host-complete]: callbacks.md#hostcomplete
[host-emit-hint]: callbacks.md#hostemit_hint
[host-enqueue-prompt]: callbacks.md#hostenqueue_prompt
[host-invoke-tool]: callbacks.md#hostinvoke_tool
[host-list-commands]: callbacks.md#hostlist_commands
[host-list-peers]: callbacks.md#hostlist_peers
[host-log]: callbacks.md#hostlog
[host-notice]: callbacks.md#hostnotice
[host-select]: callbacks.md#hostselect
[host-send-message]: callbacks.md#hostsend_message
[host-standing-state]: callbacks.md#hoststanding_state
[Permissions]: ../core/permissions.md#session-modes
[Plugin Callbacks]: callbacks.md
[Plugin Methods]: methods.md
[prompt-sections]: methods.md#promptsections
[prompt-suggest]: methods.md#promptsuggest
[service-restart]: methods.md#servicerestart
[stats-summary]: methods.md#statssummary
[Subagents]: ../extensions/subagents.md#depth-enforcement-and-tool-filtering
[task-cancel]: methods.md#taskcancel
[task-detach]: methods.md#taskdetach
[task-finished]: callbacks.md#taskfinished
[task-output]: callbacks.md#taskoutput
[task-started]: callbacks.md#taskstarted
[Testing]: ../../testing.md#wire-schema-compatibility
[tool-call]: methods.md#toolcall
