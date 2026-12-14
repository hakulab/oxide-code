---
title: Plugin Protocol
description: Stdio NDJSON JSON-RPC 2.0 wire protocol, lifecycle, callbacks, and cancellation for out-of-process oxide-code plugins.
---

`oxide-code` hosts long-lived out-of-process plugins over stdio using newline-delimited JSON-RPC 2.0 (NDJSON). Each message is a single UTF-8 JSON object terminated by `\n`. The host pipes plugin stderr and forwards each line into `tracing::warn!` (written to the log file) so plugin diagnostics never corrupt the TUI, and terminates the child process on exit.

```mermaid
sequenceDiagram
  participant Host as ox-core Host
  participant Plugin as Plugin Process
  Host->>Plugin: initialize (version, config, state_db)
  Plugin-->>Host: PluginManifest (tools, commands, hooks, ...)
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

Plugins are configured in `config.toml` via `[[plugins]]` entries:

```toml
[[plugins]]
name = "example"
command = ["/path/to/my-plugin", "--stdio"]
timeout_ms = 30000
env = { EXAMPLE_MODE = "strict" }
config = { mode = "strict", retries = 3 }
```

| Field        | Type                  | Default  | Description                                                                                                                                  |
| ------------ | --------------------- | -------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`       | `string`              | Required | Human-readable plugin name                                                                                                                   |
| `command`    | `string[]`            | `[]`     | Executable and arguments to spawn (required for enabled non-official plugins, optional for overrides)                                        |
| `enabled`    | `boolean`             | `true`   | Whether the plugin is active (`false` disables the plugin, including auto-enabled official plugins)                                          |
| `timeout_ms` | `integer`             | `30000`  | Per-request timeout in milliseconds (`0` disables per-RPC timeouts for long-running calls while keeping `initialize` and `shutdown` bounded) |
| `env`        | `map<string, string>` | None     | Extra environment variables for the child process                                                                                            |
| `config`     | `any`                 | `{}`     | Opaque plugin configuration forwarded in `initialize`                                                                                        |

## Lifecycle Requests

### `initialize`

Sent immediately after spawning the plugin. The host advertises its preferred `protocol_version`, all `supported_protocol_versions`, and `capabilities` (`cancellation` and the standardized `host_callbacks` methods it handles). The `config` field carries the plugin's `[[plugins]].config` value verbatim (or `{}` when omitted), and `state_db_path` is included when the host uses a file-backed SQLite state database. The plugin responds with its `PluginManifest`.

Request:

```json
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
        "host/invoke_tool",
        "host/list_peers",
        "host/log",
        "host/send_message"
      ]
    },
    "config": { "mode": "strict" },
    "state_db_path": "/home/user/.local/state/ox/state.db"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "name": "example",
    "version": "0.1.0",
    "protocol_version": 1,
    "capabilities": {
      "cancellation": true,
      "dynamic_commands": true,
      "dynamic_prompt_sections": false
    },
    "tools": [
      {
        "name": "example_tool",
        "description": "Run an example action",
        "input_schema": { "type": "object" },
        "deferred": false,
        "display_arg": "path"
      }
    ],
    "commands": [
      {
        "name": "example",
        "description": "Run example command",
        "default_keybinding": "ctrl+e"
      }
    ],
    "hooks": [
      {
        "event": "PreToolUse",
        "matchers": ["bash"],
        "on_error": "allow"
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
        "priority": 10
      }
    ],
    "compaction": true
  }
}
```

Each entry in `tools` accepts these optional fields:

- `deferred` (`boolean`, default `false`): When `true`, the host omits the tool's full schema from model requests until the model loads it via `load_tool_schemas`.
- `display_arg` (`string`, optional): Name of an argument property whose value summarizes a tool invocation in UI headers while the call is running. The host extracts strings, string arrays (joined with `", "`), numbers, and booleans, normalizes the result to a single line capped at 120 characters, and never sends `display_arg` to model provider APIs.

The TUI registers each manifest `commands` entry canonically as `/<plugin>:<name>` (collapsing whitespace in the plugin and command names to `-` and stripping any leading `/` from the command name). Entries whose normalized command name already contains `:` are registered as declared without adding a second prefix. When a bare `/<name>` does not collide with a built-in command, a built-in alias, or another plugin's command, the TUI also registers `/<name>` as a convenience alias. Collisions disable the bare alias and emit a startup warning directing users to `/<plugin>:<name>`. Regardless of whether the user invokes the qualified name or the bare alias, `command/invoke` receives the raw `name` declared in the manifest.

#### Protocol Version and Capability Negotiation

During `initialize`, the host resolves a shared protocol version from the plugin's `PluginManifest`:

1. If `protocol_version` is present, the host accepts it when listed in `SUPPORTED_PROTOCOL_VERSIONS` and rejects startup otherwise.
2. Otherwise, if `supported_protocol_versions` is non-empty, the host selects the highest version present in both lists and rejects startup if the sets are disjoint.
3. Otherwise, the manifest is treated as a legacy v1 plugin (`[1]`) and accepted whenever the host supports v1.

On version mismatch, `ox-core` terminates the child process and returns `PluginError::IncompatibleProtocol`. Optional plugin capabilities (`capabilities.cancellation`, `capabilities.dynamic_commands`, and `capabilities.dynamic_prompt_sections`) default to `false` when omitted.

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

For subprocess-backed plugins spawned via `PluginClient::spawn`, `ox-core` monitors transport health and automatically restarts a plugin when its process crashes or closes stdio unexpectedly:

- Concurrent callers hitting the same crashed generation share a single serialized restart attempt.
- The host retries up to 3 consecutive times with exponential backoff (`1s`, `2s`, `4s`), re-running `initialize` on each new process and retrying the failed request once after recovery.
- If all 3 restart attempts fail, the plugin is marked unavailable and subsequent requests fast-fail with `PluginError::Unavailable` (directing users to run `/plugin reload`).
- Stream-backed clients (`PluginClient::from_io`) and clients explicitly closed via `shutdown()` never auto-restart.
- In interactive TUI sessions, `/plugin reload` shuts down active plugins, respawns all configured plugins without waiting for backoff delays, and rewires tools, hooks, prompt sections, attachments, and slash commands.

## Capability Requests

After `initialize`, the host dispatches capability requests according to the plugin's declared manifest. See [Plugin Methods] for full request and response schemas:

| Method                                     | Purpose                                                                                     |
| ------------------------------------------ | ------------------------------------------------------------------------------------------- |
| [`tool/call`][tool-call]                   | Invoke a declared tool with JSON arguments and optional `cwd`, `session_id`, and `agent_id` |
| [`command/list`][command-list]             | Dynamically refresh the plugin's slash commands                                             |
| [`command/invoke`][command-invoke]         | Execute a slash command with runtime `context` and optional `view`                          |
| [`hook/invoke`][hook-invoke]               | Run a subscribed lifecycle hook with `HookInput`                                            |
| [`prompt/sections`][prompt-sections]       | Return dynamic system prompt sections for `cwd`                                             |
| [`attachment/convert`][attachment-convert] | Convert an unsupported attachment into wire-neutral blocks                                  |
| [`compaction/compact`][compaction-compact] | Summarize older messages during automatic or manual compaction                              |

## Plugin-to-Host Callbacks

While handling an in-flight host request, a plugin may send JSON-RPC requests or notifications back to the host on stdout.

The host handles each incoming request, writes the JSON-RPC response (`result` or `error`) to plugin stdin, and continues awaiting the original response. Unhandled methods return `-32601` (`method not found`), and malformed parameters for known methods return `-32602` (`invalid params`). Notifications (messages with `method` and no `id`) receive no reply.

Standardized `host/*` callback methods (see [Host Callbacks] in [Plugin Methods] for full request and response schemas):

| Method                                   | Purpose                                                          |
| ---------------------------------------- | ---------------------------------------------------------------- |
| [`host/log`][host-log]                   | Emit structured diagnostic logs to the host log stream           |
| [`host/ask_permission`][host-ask-perm]   | Prompt the host permission gate before sensitive tool operations |
| [`host/invoke_tool`][host-invoke-tool]   | Invoke another registered tool through the host tool registry    |
| [`host/complete`][host-complete]         | Request a one-shot LLM completion using host profiles or models  |
| [`host/emit_hint`][host-emit-hint]       | Queue a dynamic contextual hint for the TUI hint bar             |
| [`host/send_message`][host-send-message] | Deliver a direct or broadcast message through the agent mailbox  |
| [`host/list_peers`][host-list-peers]     | List registered peer identifiers in the active agent mailbox     |

## Concurrency and Cancellation (`$/cancelRequest`)

The host transport is full-duplex and correlates every response by JSON-RPC `id`. Multiple host-to-plugin requests may be in flight simultaneously, and responses may arrive in any order. The host dispatches plugin-initiated requests concurrently so re-entrant callbacks can run without deadlocking, while plugin-initiated notifications are processed in stream order before subsequent responses.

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

Plugins should abort any in-flight work associated with `id` when practical. A plugin that honors cancellation may reply with JSON-RPC error code `-32800` (`RequestCancelled`) or omit a response for that `id`. The host keeps the connection open after cancellation or timeout and discards any late response matching the cancelled `id`.

## Wire Compatibility and Schema Diff Gate

Within protocol v1, all wire DTOs in `ox-protocol` follow strict additive-evolution rules:

- Unknown fields are ignored during deserialization (`deny_unknown_fields` is prohibited on wire DTOs).
- Additive changes (new optional fields with defaults, new enum or tagged-union variants, and widening a field to nullable) are permitted within v1.
- Breaking changes (removing a DTO, property, enum value, or discriminator, making an optional property required, narrowing a property type, or introducing `additionalProperties: false`) are rejected by the golden schema test in `ox-protocol` (`crates/ox-protocol/schemas/v1/wire-schema.json`).

Run `cargo test -p ox-protocol` to check compatibility against the committed v1 golden schema. After an additive wire DTO change, refresh the golden file with:

```bash
UPDATE_WIRE_SCHEMA=1 cargo test -p ox-protocol
```

## Conformance Test Harness (`ox plugin test`)

Validate any out-of-process plugin executable or configured plugin name offline with:

```bash
ox plugin test <TARGET> [-- <ARGS>...] [--config <PATH>] [--timeout-ms <MS>] [--plugin-config <JSON>] [--json]
```

Target resolution checks, in order:

1. Direct invocation when trailing `-- <ARGS>...` are passed or `<TARGET>` contains `/` (or is an absolute path).
2. A matching `[[plugins]]` entry in `--config` (or the default `config.toml`), falling back to the official plugin binary when `command` is omitted.
3. Official plugin names (such as `tools`, `compaction`, `guard`, `mcp`, `stats`, `memory`) and executables on `PATH` or adjacent to `ox`.

The harness stubs all seven `host/*` callbacks deterministically (no live network or LLM calls) and runs ten checks in order: `initialize`, `capability:tools`, `capability:commands`, `capability:hooks`, `capability:prompt_sections`, `capability:attachment_converter`, `capability:compaction`, `malformed_request` (`-32601`, `-32602`, and liveness), `cancellation` (`$/cancelRequest` tolerance and follow-up ping), and `shutdown`. Exit status is `0` when zero checks fail and non-zero otherwise. Pass `--json` to emit a structured JSON report to stdout.

[attachment-convert]: plugin-methods.md#attachmentconvert
[command-invoke]: plugin-methods.md#commandinvoke
[command-list]: plugin-methods.md#commandlist
[compaction-compact]: plugin-methods.md#compactioncompact
[hook-invoke]: plugin-methods.md#hookinvoke
[Host Callbacks]: plugin-methods.md#host-callbacks
[host-ask-perm]: plugin-methods.md#hostask_permission
[host-complete]: plugin-methods.md#hostcomplete
[host-emit-hint]: plugin-methods.md#hostemit_hint
[host-invoke-tool]: plugin-methods.md#hostinvoke_tool
[host-list-peers]: plugin-methods.md#hostlist_peers
[host-log]: plugin-methods.md#hostlog
[host-send-message]: plugin-methods.md#hostsend_message
[Plugin Methods]: plugin-methods.md
[prompt-sections]: plugin-methods.md#promptsections
[tool-call]: plugin-methods.md#toolcall
