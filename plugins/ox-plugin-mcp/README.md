# ox-plugin-mcp

`ox-plugin-mcp` is the official Model Context Protocol (MCP) bridge plugin for `oxide-code`. It bridges local stdio and remote Streamable HTTP MCP servers into the `ox` tool and command registries over the [Plugin Protocol].

## Building

```bash
cargo build --release -p ox-plugin-mcp
nix build '.#ox-plugin-mcp'
```

## Tool and Command Namespacing

Every discovered MCP tool is namespaced as `<server>__<tool>` to prevent collisions across servers and stay compatible with model tool-name constraints. Every discovered MCP prompt is exposed as a plugin slash command namespaced as `<server>:<prompt>`. Server names must be non-empty and must not contain `__` or `:`.

## Deferred Tool Discovery

By default (`defer_tools = true`), `ox-plugin-mcp` omits full MCP tool schemas from initial model requests and publishes a compact index grouped by server with one-line descriptions. When the model needs a tool, it calls `load_tool_schemas` to load the full schema on demand.

Set `defer_tools = false` at the top level of the config file to load all MCP tool schemas eagerly, or set `defer_tools` on an individual server entry to override the top-level default for that server. Eager tools are omitted from the compact index, and the index itself is omitted when no deferred tools remain.

After the model loads a tool's schema, `ox` includes it in subsequent turns. On auto-compaction, recently used schemas stay loaded within a character budget, and evicted tools return to the compact index so they can be reloaded later.

## Configuration

`ox` auto-enables `ox-plugin-mcp` under `name = "mcp"` without requiring an explicit `command` when any of the following applies:

- `mcp.toml` or `mcp.json` exists in an auto-discovered path (trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`).
- A top-level `[mcp]` table is present in `config.toml` (set `enabled = false` inside `[mcp]` to opt out).
- Inline `[[plugins]]` configuration sets `config` or `enabled = true` for `name = "mcp"`.

To override discovery or point to a custom config path, add `ox-plugin-mcp` to `config.toml` under `[[plugins]]`:

```toml title="config.toml"
[[plugins]]
name = "mcp"
command = ["ox-plugin-mcp", "--config", "/path/to/mcp.toml"]
```

You can also pass servers directly on the command line without a config file:

```toml title="config.toml"
[[plugins]]
name = "mcp"
command = [
  "ox-plugin-mcp",
  "--stdio", "git=uvx mcp-server-git",
  "--http", "docs=https://mcp.example.com/rpc",
]
```

For single-file setups, configure MCP servers directly under `[mcp]` in `config.toml` (explicit `[[plugins]]` entries for `name = "mcp"` take precedence when both are present):

```toml title="config.toml"
[mcp]
timeout_ms = 60000
startup_timeout_ms = 15000

[mcp.servers.local]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
```

Inline `[[plugins]].config` tables follow the same schema as the configuration file and are merged on top of `--config` during startup:

```toml title="config.toml"
[[plugins]]
name = "mcp"

[plugins.config.servers.local]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Configuration File

`ox-plugin-mcp` accepts TOML or JSON. In JSON, both `servers` and `mcpServers` top-level keys are supported.

### TOML Example

```toml title="mcp.toml"
defer_tools = true
timeout_ms = 60000
startup_timeout_ms = 15000

[servers.fs]
command = [
  "npx", "-y", "@modelcontextprotocol/server-filesystem", "/workspace",
]
timeout_ms = 30000
env = { NODE_ENV = "production" }

[servers.remote]
url = "https://mcp.example.com/rpc"
timeout_ms = 15000
defer_tools = false
headers = { Authorization = "Bearer token" }
```

### JSON Example

```json title="mcp.json"
{
  "mcpServers": {
    "git": {
      "command": "uvx",
      "args": ["mcp-server-git"]
    },
    "remote": {
      "url": "https://mcp.example.com/rpc",
      "headers": {
        "Authorization": "Bearer token"
      }
    }
  }
}
```

### Top-Level Fields

| Field                | Type               | Default | Description                                                                                                              |
| -------------------- | ------------------ | ------- | ------------------------------------------------------------------------------------------------------------------------ |
| `defer_tools`        | `boolean`          | `true`  | Defer full MCP tool schemas until loaded on demand unless overridden on a server entry                                   |
| `timeout_ms`         | `integer`          | `30000` | Default per-request timeout in milliseconds inherited by servers that omit `timeout_ms`                                  |
| `startup_timeout_ms` | `integer`          | `30000` | Default startup timeout in milliseconds inherited by servers that omit `startup_timeout_ms` (falls back to `timeout_ms`) |
| `servers`            | `map<string, map>` | `{}`    | Map of server namespace names to stdio or Streamable HTTP server entries (alias `mcpServers`)                            |

### Stdio Server Fields

| Field                | Type                   | Default   | Description                                                                                                                                           |
| -------------------- | ---------------------- | --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `command`            | `string` or `string[]` | Required  | Executable string or full argv array (must include a non-empty executable)                                                                            |
| `args`               | `string[]`             | `[]`      | Additional arguments appended after `command`                                                                                                         |
| `env`                | `map<string, string>`  | `{}`      | Extra environment variables passed to the server process (overrides `env_files` and inherited environment)                                            |
| `env_files`          | `map<string, string>`  | `{}`      | Map of environment variable names to files whose trimmed UTF-8 contents provide values                                                                |
| `clear_proxy`        | `boolean`              | `false`   | Strip `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and their lowercase counterparts from the child environment before `env` and `env_files`  |
| `timeout_ms`         | `integer`              | Inherited | Per-request timeout in milliseconds (defaults to top-level `timeout_ms`, otherwise `30000`)                                                           |
| `startup_timeout_ms` | `integer`              | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `30000`) |
| `defer_tools`        | `boolean`              | Inherited | Optional per-server override for top-level `defer_tools`                                                                                              |

### Streamable HTTP Server Fields

| Field                | Type                  | Default   | Description                                                                                                                                           |
| -------------------- | --------------------- | --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `url`                | `string`              | Required  | Endpoint URL for JSON-RPC `POST` requests (must start with `http://` or `https://`)                                                                   |
| `headers`            | `map<string, string>` | `{}`      | Optional HTTP headers attached to every request (overrides `header_files` case-insensitively)                                                         |
| `header_files`       | `map<string, string>` | `{}`      | Map of HTTP header names to files whose trimmed UTF-8 contents provide header values                                                                  |
| `bearer_token_file`  | `string`              | Unset     | Path to a secret file whose trimmed UTF-8 contents set `Authorization: Bearer <token>` (ignored if already set)                                       |
| `auth_command`       | `string[]`            | Unset     | Command whose trimmed UTF-8 stdout sets `Authorization: Bearer <token>` (ignored if `Authorization` or `bearer_token_file` is set)                    |
| `extra_ca_certs`     | `string[]`            | `[]`      | PEM CA certificate bundle paths (when non-empty, replaces the system trust store for this server)                                                     |
| `no_proxy`           | `boolean`             | `false`   | Disable system and environment HTTP proxies for this server                                                                                           |
| `timeout_ms`         | `integer`             | Inherited | Per-request timeout in milliseconds (defaults to top-level `timeout_ms`, otherwise `30000`)                                                           |
| `startup_timeout_ms` | `integer`             | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `30000`) |
| `defer_tools`        | `boolean`             | Inherited | Optional per-server override for top-level `defer_tools`                                                                                              |

Credential and environment precedence (highest to lowest):

- **HTTP headers & auth**: `headers` > `header_files` > `bearer_token_file` > `auth_command`
- **Stdio environment**: `env` > `env_files` > inherited environment (after `clear_proxy` strips proxy variables)

Secret files and `auth_command` are resolved when connecting to the server, and inline secrets are redacted in debug output.

## CLI Flags

| Flag              | Value          | Description                                                                                       |
| ----------------- | -------------- | ------------------------------------------------------------------------------------------------- |
| `-c`, `--config`  | `PATH`         | Load servers from a TOML or JSON config file                                                      |
| `--http`          | `NAME=URL`     | Add a Streamable HTTP MCP server (repeatable)                                                     |
| `--listen`        | `PATH`         | Listen on a local Unix domain socket (also read from `OX_MCP_SOCK`) for [`ox mcp`][CLI Reference] |
| `--stdio`         | `NAME=COMMAND` | Add a stdio MCP server (repeatable)                                                               |
| `-V`, `--version` | None           | Print the plugin name and version, then exit                                                      |

## Protocol Behavior

| Method            | Behavior                                                                                                                                                                                       |
| ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`      | Connects to servers in parallel (`startup_timeout_ms`), discovers tools / prompts[^mcp-optional], marks deferred tools (`deferred: true`), builds `mcp_tools`, and returns the plugin manifest |
| `tools/list`      | Returns all discovered MCP tools (initializing lazily if needed)                                                                                                                               |
| `tool/call`       | Splits `<server>__<tool>`, forwards `tools/call`, and flattens content blocks (`text`, `image`, `audio`, `resource`, `resource_link`) and `isError`                                            |
| `prompt/sections` | Returns the `mcp_tools` prompt section (or an empty list when no deferred tools exist), initializing lazily if needed                                                                          |
| `command/list`    | Refreshes prompts from all connected servers via `prompts/list` and returns slash commands                                                                                                     |
| `command/invoke`  | Splits `<server>:<prompt>`, validates required arguments (returning `-32602` on missing ones), forwards `prompts/get`, and flattens message content blocks                                     |
| `service/restart` | Validates and reconnects the named server (or completes initial startup) and returns the updated service status and refreshed plugin manifest                                                  |
| `shutdown`        | Closes stdio MCP child processes cleanly, removes the Unix socket if `--listen` was set, and exits                                                                                             |

- **Error isolation**: Only invalid configuration fails `initialize`. Per-server connection, discovery, or timeout failures log a warning and mark only that server `failed` in `services`.
- **Unix socket (`--listen` / `OX_MCP_SOCK`)**: Creates missing parent directories with `0o700` permissions, removes any stale socket (failing on a live socket or non-socket file), binds with `0o600` permissions to serve concurrent clients, and unlinks on shutdown. Clients connected over the Unix socket receive `-32600` (`Invalid Request`) for `initialize` and `shutdown`.
- **Streamable HTTP**: Sends JSON-RPC 2.0 `POST` requests with `Accept: application/json, text/event-stream`, propagates `Mcp-Session-Id` headers when returned by the server, and decodes both JSON and SSE responses.

[^mcp-optional]: MCP servers that return JSON-RPC `-32601` (`method not found`) for `tools/list` or `prompts/list`, or omit `capabilities.prompts`, are treated as having no tools or prompts respectively.

[CLI Reference]: ../../docs/reference/core/cli.md#ox-mcp
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
