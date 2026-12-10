---
title: Plugin Protocol
description: Stdio NDJSON JSON-RPC 2.0 wire protocol and schemas for out-of-process oxide-code plugins.
---

`oxide-code` hosts long-lived out-of-process plugins over stdio using newline-delimited JSON-RPC 2.0 (NDJSON). Each message is a single UTF-8 JSON object terminated by `\n`. The host pipes plugin stderr and forwards each line into `tracing::warn!` (written to the log file) so plugin diagnostics never corrupt the TUI, and terminates the child process on exit.

```mermaid
sequenceDiagram
  participant Host as ox-core Host
  participant Plugin as Plugin Process
  Host->>Plugin: initialize (protocol_version, config, state_db_path)
  Plugin-->>Host: PluginManifest (tools, commands, hooks, ...)
  Host->>Plugin: tool/call, command/invoke, compaction/compact, ...
  opt Re-entrant callbacks while request is in flight
    Plugin->>Host: host/log, host/ask_permission, host/invoke_tool, host/complete, host/emit_hint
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

## Host-to-Plugin Requests

### `initialize`

Sent immediately after spawning the plugin. The `config` field carries the plugin's `[[plugins]].config` value verbatim (or `{}` when omitted), and `state_db_path` is included when the host uses a file-backed SQLite state database. The plugin responds with its `PluginManifest`.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocol_version": 1,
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
        "matcher": "bash",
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

Each entry in `tools` accepts two optional fields:

- `deferred` (`boolean`, default `false`): When `true`, the host omits the tool's full schema from model requests until the model loads it via `load_tool_schemas`.
- `display_arg` (`string`, optional): Name of an argument property whose value summarizes a tool invocation in UI headers while the call is running. The host extracts strings, string arrays (joined with `", "`), numbers, and booleans, normalizes the result to a single line capped at 120 characters, and never sends `display_arg` to model provider APIs.

### `tool/call`

Invokes a tool declared in the plugin manifest. `cwd` is optional (omitted when unset) and carries the active session working directory when the tool is executed through the host tool registry.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "tool/call",
  "params": {
    "name": "example_tool",
    "arguments": { "key": "value" },
    "cwd": "/workspace"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "content": "output text",
    "is_error": false,
    "display": {
      "summary": "src/lib.rs",
      "preview": "1 line",
      "blocks": [
        {
          "type": "code",
          "lang": "rs",
          "start_line": 1,
          "content": "pub fn greet() {}\n"
        }
      ]
    }
  }
}
```

`display` is optional and carries structured presentation metadata for UI hosts without altering the model-facing `content` string. It accepts `summary` (single-line header target), `preview` (single-line status or result count), and `blocks` (an array of tagged `DisplayBlock` objects discriminated by `"type"`):

| `type`     | Fields                                                                                     |
| ---------- | ------------------------------------------------------------------------------------------ |
| `code`     | `content`, optional `lang`, `title`, `start_line`, `truncated`, `omitted_lines`            |
| `diff`     | `content`, optional `path`, `lang`, `additions`, `deletions`, `truncated`, `omitted_lines` |
| `markdown` | `content`, optional `title`, `truncated`, `omitted_lines`                                  |
| `fields`   | `fields` (array of `{ key, value }` strings), optional `title`                             |
| `text`     | `content`, optional `title`, `is_error`, `truncated`, `omitted_lines`                      |

The host sanitizes single-line fields (collapsing control characters and whitespace, capping at 120 characters) and clamps every block's `content` to at most `200` lines and `16 KiB` (`16384` UTF-8 bytes), setting `truncated: true` when shortened and adding any dropped lines to `omitted_lines`.

### `command/list`

Optional request that queries the plugin's current slash commands (for dynamic refresh). If a plugin returns `-32601` (`method not found`), the host falls back to the static `commands` array from `initialize`.

Request:

```json
{"jsonrpc":"2.0","id":3,"method":"command/list","params":{}}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "commands": [
      {
        "name": "example:review",
        "description": "Review a pull request",
        "arguments": [
          { "name": "pr", "description": "PR number", "required": true }
        ]
      }
    ]
  }
}
```

### `command/invoke`

Invokes a plugin slash command with a raw argument string and runtime `context` (including `state_db_path`, `session_id`, `cwd`, `model`, `provider`, and an optional `session_context` snapshot). The host also injects `OX_STATE_DB` into the plugin process environment (unless already configured in `env`) and forwards `state_db_path` in `initialize` so plugins such as a custom `/stats` provider can read `$XDG_STATE_HOME/ox/state.db` directly.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "command/invoke",
  "params": {
    "name": "stats",
    "args": "week",
    "context": {
      "state_db_path": "/home/user/.local/state/ox/state.db",
      "session_id": "session-1",
      "cwd": "/workspace",
      "model": "claude-sonnet-5-5",
      "provider": "anthropic",
      "session_context": {
        "model": "claude-sonnet-5-5",
        "provider": "anthropic",
        "session_id": "session-1",
        "context_window": 200000,
        "latest_context_tokens": 42000,
        "auto_compact_threshold_pct": 85,
        "system_tokens": 1200,
        "tool_schema_tokens": 2400,
        "compaction_summary_tokens": 0,
        "user_tokens": 800,
        "assistant_tokens": 1500,
        "tool_output_tokens": 3000,
        "reasoning_tokens": 500,
        "attachment_tokens": 256,
        "user_turns": 3,
        "assistant_messages": 4,
        "tool_count": 10,
        "deferred_tools_loaded": 2,
        "tool_result_count": 5,
        "largest_tool_output": ["bash", 1400]
      }
    }
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "result": {
    "content": "## Weekly Usage\n...",
    "description": "Weekly usage summary",
    "mode": "markdown",
    "view": {
      "title": "Usage & Context",
      "filters": [
        { "id": "day", "label": "Today", "args": "day" },
        { "id": "week", "label": "7d", "args": "week" }
      ],
      "active_filter": "week",
      "tabs": [
        {
          "id": "overview",
          "label": "Overview",
          "scope_label": "Last 7 days",
          "filterable": true,
          "blocks": [
            {
              "kind": "kpi_strip",
              "items": [
                { "label": "Turns", "value": "42", "detail": "Last 7d" }
              ]
            }
          ]
        }
      ]
    }
  }
}
```

`mode` is optional and controls how the host handles `content`:

- `"markdown"` (default): Renders a Markdown transcript entry.
- `"system"`: Appends a plain system notice.
- `"prompt"`: Submits `content` as a user prompt to the agent.

`view` is optional and carries a strictly read-only declarative `PluginView` for interactive UI hosts (non-UI hosts and hosts that ignore `view` fall back to `content` and `mode`). A `PluginView` contains `title`, optional `filters` (presets that re-invoke the command with `args`), optional `active_filter`, and ordered `tabs`. Each tab contains `id`, `label`, optional `scope_label`, optional `filterable` (default `false`), and an array of tagged `ViewBlock` objects discriminated by `"kind"`:

| `kind`      | Fields                                                                                                           |
| ----------- | ---------------------------------------------------------------------------------------------------------------- |
| `kpi_strip` | `items` (array of `{ label, value, detail? }`)                                                                   |
| `heatmap`   | `title`, optional `subtitle`, `days` (array of `{ date, value, level }`), `metric_label`                         |
| `bar_list`  | `title`, `items` (array of `{ label, value_label, share, detail? }`)                                             |
| `table`     | optional `title`, `columns` (array of `{ header, align?, priority? }`), `rows` (`string[][]`), optional `footer` |
| `meter`     | `title`, optional `subtitle`, `total`, `used`, `unit`, optional `threshold_pct`, optional `status`, `segments`   |
| `notice`    | optional `tone` (`"info"`, `"tip"`, or `"warning"`), `text`                                                      |

The host sanitizes single-line strings and clamps every returned `PluginView` (`PluginView::clamp()`): up to `8` tabs, `8` filters, `32` blocks per tab, `8` KPI items, `366` heatmap days (`level` in `0..=4`), `32` bar items (`share` in `0.0..=1.0`), `16` table columns, `200` table rows, `16` meter segments (`threshold_pct` in `0.0..=100.0`), `120` characters for labels and cells, and `1024` characters for notice text.

### `hook/invoke`

Invokes a lifecycle hook subscribed in `PluginManifest.hooks`. Parameters match the `HookInput` JSON payload delivered to command hooks.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "hook/invoke",
  "params": {
    "event": "PreToolUse",
    "cwd": "/workspace",
    "tool_name": "bash",
    "tool_input": { "command": "ls" }
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "result": {
    "block": false,
    "systemMessage": "checked",
    "hookSpecificOutput": {
      "updatedInput": { "command": "ls -la" }
    }
  }
}
```

### `prompt/sections`

Optional request that queries dynamic system prompt sections for the current working directory. If a plugin returns `-32601` (`method not found`), the host falls back to the static `prompt_sections` array from `initialize`.

Request:

```json
{"jsonrpc":"2.0","id":7,"method":"prompt/sections","params":{"cwd":"/workspace"}}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "result": {
    "sections": [
      {
        "name": "example_guidelines",
        "content": "Dynamic guidance."
      }
    ]
  }
}
```

### `attachment/convert`

Converts a multimodal attachment into one or more wire-neutral `ContentBlock` items (such as extracted text or rendered images) for models that do not accept the original media type or size natively. Plugins advertise supported MIME types or wildcard patterns (for example `"application/pdf"`, `"video/*"`) in `PluginManifest.attachment_converters`.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "method": "attachment/convert",
  "params": {
    "media_type": "application/pdf",
    "filename": "report.pdf",
    "data_base64": "<base64>",
    "target_modalities": ["text", "image"]
  }
}
```

Large local files may supply `"path"` instead of `"data_base64"`.

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "result": {
    "blocks": [
      { "type": "text", "text": "Extracted document summary..." }
    ]
  }
}
```

### `compaction/compact`

Summarizes older conversation messages during automatic or manual (`/compact`) compaction. Plugins opt in by setting `"compaction": true` in `PluginManifest`. When no compaction plugin is available, manual `/compact` returns an unavailable error and automatic compaction logs a warning and continues without compacting.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "method": "compaction/compact",
  "params": {
    "messages": [
      {
        "role": "user",
        "content": [
          { "type": "text", "text": "Fix the failing parser test." }
        ]
      }
    ],
    "previous_summary": "Optional prior summary for incremental compaction",
    "focus": "Preserve file paths and error messages",
    "hook_guidance": "Optional guidance from PreCompact hooks",
    "trigger": "manual",
    "model": "claude-sonnet-5-5",
    "cwd": "/workspace",
    "prompt_file": "/workspace/prompts/compact.md",
    "prompt_override": "Optional inline compaction prompt override",
    "active_skills": "<active-skills>\n<skill name=\"rust\">\n...\n</skill>\n</active-skills>"
  }
}
```

`previous_summary`, `focus`, `hook_guidance`, `cwd`, `prompt_file`, `prompt_override`, and `active_skills` are optional and omitted when unset.

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "result": {
    "summary": "<compaction-summary>\n## Goal\nFix the failing parser test...\n</compaction-summary>"
  }
}
```

If a plugin returns an unwrapped summary body, the host wraps it in `<compaction-summary>...</compaction-summary>` before inserting or persisting it.

### `shutdown`

Requests graceful plugin termination.

Request:

```json
{"jsonrpc":"2.0","id":10,"method":"shutdown","params":{}}
```

Response:

```json
{"jsonrpc":"2.0","id":10,"result":{}}
```

## Plugin-to-Host Callbacks

While handling an in-flight host request, a plugin may send JSON-RPC requests or notifications back to the host on stdout.

The host handles each incoming request, writes the JSON-RPC response (`result` or `error`) to plugin stdin, and continues awaiting the original response. Unhandled methods return `-32601` (`method not found`), and malformed parameters for known methods return `-32602` (`invalid params`). Notifications (messages with `method` and no `id`) receive no reply.

Standardized `host/*` callback methods:

| Method                | Params                              | Result                           |
| --------------------- | ----------------------------------- | -------------------------------- |
| `host/log`            | `{ level, message, target? }`       | `{}` (or sent as a notification) |
| `host/ask_permission` | `{ tool_name, arguments, reason? }` | `{ decision, reason? }`          |
| `host/invoke_tool`    | `{ name, arguments }`               | `{ content, is_error? }`         |
| `host/complete`       | `{ prompt, system?, max_tokens? }`  | `{ content }`                    |
| `host/emit_hint`      | `{ id, text, priority? }`           | `{ accepted, reason? }`          |

Plugin hints are normalized to a single line, capped at priority `20`, and subject to the host's TUI rate limits. `host/emit_hint` returns `accepted: true` when queued for TUI evaluation, or `accepted: false` with a `reason` for invalid hints and non-TUI hosts.

## Concurrency and Cancellation (`$/cancelRequest`)

The host transport is full-duplex and correlates every response by JSON-RPC `id`. Multiple host-to-plugin requests may be in flight simultaneously, and responses may arrive in any order. The host dispatches plugin-initiated requests concurrently so callbacks such as `host/invoke_tool` can re-enter the same plugin without deadlocking, while plugin-initiated notifications are processed in stream order before subsequent responses.

When a caller cancels an in-flight request (such as on user interrupt, dropped future, or per-request timeout), the host sends an LSP-style `$/cancelRequest` notification naming the cancelled request `id`:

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
