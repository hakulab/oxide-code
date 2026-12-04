# Plugin Protocol

`oxide-code` hosts long-lived out-of-process plugins over stdio using newline-delimited JSON-RPC 2.0 (NDJSON). Each message is a single UTF-8 JSON object terminated by `\n`. The host inherits plugin stderr for diagnostics and terminates the child process on drop (`kill_on_drop`).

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

| Field        | Type                  | Default  | Description                                           |
| ------------ | --------------------- | -------- | ----------------------------------------------------- |
| `name`       | `string`              | Required | Human-readable plugin name                            |
| `command`    | `string[]`            | Required | Executable and arguments to spawn                     |
| `timeout_ms` | `integer`             | `30000`  | Per-request timeout in milliseconds                   |
| `env`        | `map<string, string>` | None     | Extra environment variables for the child process     |
| `config`     | `any`                 | `{}`     | Opaque plugin configuration forwarded in `initialize` |

## Host-to-Plugin Requests

### `initialize`

Sent immediately after spawning the plugin. The `config` field carries the plugin's `[[plugins]].config` value verbatim (or `{}` when omitted). The plugin responds with its `PluginManifest`.

Request:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1,"config":{"mode":"strict"}}}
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
        "input_schema": {"type": "object"}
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
    "compaction": true
  }
}
```

### `tool/call`

Invokes a tool declared in the plugin manifest.

Request:

```json
{"jsonrpc":"2.0","id":2,"method":"tool/call","params":{"name":"example_tool","arguments":{"key":"value"}}}
```

Response:

```json
{"jsonrpc":"2.0","id":2,"result":{"content":"output text","is_error":false}}
```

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

Invokes a plugin slash command with a raw argument string and runtime `context` (including `state_db_path`, `session_id`, `cwd`, `model`, and `provider`). The host also injects `OX_STATE_DB` into the plugin process environment (unless already configured in `env`) and forwards `state_db_path` in `initialize` so plugins such as a custom `/stats` provider can read `$XDG_STATE_HOME/ox/state.db` directly.

Request:

```json
{"jsonrpc":"2.0","id":4,"method":"command/invoke","params":{"name":"stats","args":"week","context":{"state_db_path":"/home/user/.local/state/ox/state.db","session_id":"session-1","cwd":"/workspace","model":"claude-sonnet-5-5","provider":"anthropic"}}}
```

Response:

```json
{"jsonrpc":"2.0","id":4,"result":{"content":"## Weekly Usage\n...","description":"Weekly usage summary","mode":"markdown"}}
```

`mode` is optional and controls how the host handles `content`: `"markdown"` (default) renders a Markdown transcript entry, `"system"` appends a plain system notice, and `"prompt"` submits `content` as a user prompt to the agent.

### `command/execute`

Invokes a slash command declared in the plugin manifest. Use `command/execute` for imperative plugin commands that accept a raw argument string and perform an action directly.

Request:

```json
{"jsonrpc":"2.0","id":5,"method":"command/execute","params":{"name":"example","args":"--flag"}}
```

Response:

```json
{"jsonrpc":"2.0","id":5,"result":{"status":"ok"}}
```

### `hook/invoke`

Invokes a lifecycle hook subscribed in `PluginManifest.hooks`. Parameters match the `HookInput` JSON payload delivered to command hooks.

Request:

```json
{"jsonrpc":"2.0","id":6,"method":"hook/invoke","params":{"event":"PreToolUse","cwd":"/workspace","tool_name":"bash","tool_input":{"command":"ls"}}}
```

Response:

```json
{"jsonrpc":"2.0","id":6,"result":{"block":false,"systemMessage":"checked","hookSpecificOutput":{"updatedInput":{"command":"ls -la"}}}}
```

### `prompt/sections`

Optional request that queries dynamic system prompt sections for the current working directory. If a plugin returns `-32601` (`method not found`), the host falls back to the static `prompt_sections` array from `initialize`.

Request:

```json
{"jsonrpc":"2.0","id":7,"method":"prompt/sections","params":{"cwd":"/workspace"}}
```

Response:

```json
{"jsonrpc":"2.0","id":7,"result":{"sections":[{"name":"example_guidelines","content":"Dynamic guidance."}]}}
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

Summarizes older conversation messages during automatic or manual (`/compact`) compaction. Plugins opt in by setting `"compaction": true` in `PluginManifest`. When no plugin handles compaction or a plugin returns an error, the host falls back to its built-in LLM summarizer.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "method": "compaction/compact",
  "params": {
    "messages": [
      { "role": "user", "content": [{ "type": "text", "text": "Fix the failing parser test." }] }
    ],
    "previous_summary": "Optional prior summary for incremental compaction",
    "focus": "Preserve file paths and error messages",
    "hook_guidance": "Optional guidance from PreCompact hooks",
    "trigger": "manual",
    "model": "claude-sonnet-5-5"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "result": {
    "summary": "## Goal\nFix the failing parser test..."
  }
}
```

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

While handling an in-flight host request (such as `tool/call`, `command/execute`, or `hook/invoke`), a plugin may send JSON-RPC requests or notifications back to the host on stdout.

The host dispatches each incoming request to `HostCallback::handle_request`, writes the JSON-RPC response (`result` or `error`) to plugin stdin, and continues awaiting the original response. Unhandled methods return `-32601` (`method not found`), and malformed parameters for known methods return `-32602` (`invalid params`). Notifications (messages with `method` and no `id`) are dispatched to `HostCallback::handle_notification` without a reply.

Standardized `host/*` callback methods:

| Method                | Params                              | Result                           |
| --------------------- | ----------------------------------- | -------------------------------- |
| `host/log`            | `{ level, message, target? }`       | `{}` (or sent as a notification) |
| `host/ask_permission` | `{ tool_name, arguments, reason? }` | `{ decision, reason? }`          |
| `host/invoke_tool`    | `{ name, arguments }`               | `{ content, is_error? }`         |
| `host/complete`       | `{ prompt, system?, max_tokens? }`  | `{ content }`                    |
| `host/emit_hint`      | `{ id, text, priority? }`           | `{ accepted, reason? }`          |

Hints advertised in `PluginManifest.hints` or emitted via `host/emit_hint` are namespaced as `<plugin_name>:<id>`, stripped of ANSI escape sequences and control characters, collapsed to a single line of at most 120 characters, clamped to priority `0..=20` (≤ 20 so built-in high-priority hints stay ahead), and subject to TUI rate-limiting, cooldowns, single-slot display, and user dismissal. An `accepted: true` reply from `host/emit_hint` means the hint was accepted for TUI evaluation. Invalid hints or non-TUI hosts return `accepted: false` with a `reason`.
