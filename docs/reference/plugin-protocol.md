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
```

| Field        | Type                  | Default  | Description                                       |
| ------------ | --------------------- | -------- | ------------------------------------------------- |
| `name`       | `string`              | Required | Human-readable plugin name                        |
| `command`    | `string[]`            | Required | Executable and arguments to spawn                 |
| `timeout_ms` | `integer`             | `30000`  | Per-request timeout in milliseconds               |
| `env`        | `map<string, string>` | None     | Extra environment variables for the child process |

## Host-to-Plugin Requests

### `initialize`

Sent immediately after spawning the plugin. The plugin responds with its `PluginManifest`.

Request:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}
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
    ]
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

Invokes a plugin slash command with named string arguments and returns rendered text content.

Request:

```json
{"jsonrpc":"2.0","id":4,"method":"command/invoke","params":{"name":"example:review","arguments":{"pr":"42"}}}
```

Response:

```json
{"jsonrpc":"2.0","id":4,"result":{"content":"Review PR #42...","description":"Review a pull request"}}
```

### `command/execute`

Invokes a slash command declared in the plugin manifest.

Request:

```json
{"jsonrpc":"2.0","id":3,"method":"command/execute","params":{"name":"example","args":"--flag"}}
```

Response:

```json
{"jsonrpc":"2.0","id":3,"result":{"status":"ok"}}
```

### `shutdown`

Requests graceful plugin termination.

Request:

```json
{"jsonrpc":"2.0","id":4,"method":"shutdown","params":{}}
```

Response:

```json
{"jsonrpc":"2.0","id":4,"result":{}}
```

## Plugin-to-Host Callbacks

While handling an in-flight host request (such as `tool/call` or `command/execute`), a plugin may send JSON-RPC requests back to the host on stdout (for example, `ui/select`, `ui/confirm`, `ui/input`, `ui/notify`, or `session/list`).

The host dispatches each incoming request to its `HostCallback` implementation, writes the JSON-RPC response (`result` or `error`) to plugin stdin, and continues awaiting the original response. Unhandled methods return standard JSON-RPC error `-32601` (`method not found`). Notifications (messages with `method` and no `id`) are accepted without a reply.
