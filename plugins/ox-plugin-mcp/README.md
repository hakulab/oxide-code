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

By default (`defer_tools = true`), discovered MCP tools are advertised with `deferred: true` so their full JSON input schemas are omitted from model requests until needed. Alongside the tool list, `ox-plugin-mcp` publishes a compact `mcp_tools` prompt section grouping deferred tools by server with one-line descriptions and instructions to call `load_tool_schemas`.

Set `defer_tools = false` at the top level of the config file to load all MCP tool schemas eagerly into model requests, or set `defer_tools` on an individual server entry to override the top-level setting for that server. Eager tools (`deferred: false`) are omitted from the `mcp_tools` prompt section, and the section itself is omitted when no deferred tools remain.

When the model calls `load_tool_schemas` with one or more tool names, `ox-core` activates those tools and includes their full schemas in subsequent turns. On auto-compaction, recently used deferred tool schemas are retained within a character budget, and evicted tools return to the compact index so they can be reloaded later.

## Configuration

`ox` auto-enables `ox-plugin-mcp` under `name = "mcp"` without requiring an explicit `command` when any of the following applies:

- `mcp.toml` or `mcp.json` exists in an auto-discovered path (trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`).
- A top-level `[mcp]` table is present in `config.toml` (set `enabled = false` inside `[mcp]` to opt out).
- Inline `[[plugins]]` configuration sets `config` or `enabled = true` for `name = "mcp"`.

To override discovery or point to a custom config path, add `ox-plugin-mcp` to `config.toml` under `[[plugins]]`:

```toml
[[plugins]]
name = "mcp"
command = ["ox-plugin-mcp", "--config", "/path/to/mcp.toml"]
```

You can also pass servers directly on the command line without a config file:

```toml
[[plugins]]
name = "mcp"
command = [
  "ox-plugin-mcp",
  "--stdio", "git=uvx mcp-server-git",
  "--http", "docs=https://mcp.example.com/rpc",
]
```

For single-file setups, configure MCP servers directly under `[mcp]` in `config.toml` (explicit `[[plugins]]` entries for `name = "mcp"` take precedence when both are present):

```toml
[mcp]
timeout_ms = 60000
startup_timeout_ms = 15000

[mcp.servers.local]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
```

Inline `[[plugins]].config` tables follow the same schema as the configuration file and are merged on top of `--config` during `initialize`:

```toml
[[plugins]]
name = "mcp"

[plugins.config.servers.local]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Configuration File

`ox-plugin-mcp` accepts TOML or JSON. In JSON, both `servers` and `mcpServers` top-level keys are supported.

### TOML Example

```toml
defer_tools = true
timeout_ms = 60000
startup_timeout_ms = 15000

[servers.fs]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
timeout_ms = 30000
env = { NODE_ENV = "production" }

[servers.remote]
url = "https://mcp.example.com/rpc"
timeout_ms = 15000
defer_tools = false
headers = { Authorization = "Bearer token" }
```

### JSON Example

```json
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
| `defer_tools`        | `boolean`          | `true`  | Mark discovered MCP tools `deferred: true` by default unless overridden on a server entry                                |
| `timeout_ms`         | `integer`          | `30000` | Default per-request timeout in milliseconds inherited by servers that omit `timeout_ms`                                  |
| `startup_timeout_ms` | `integer`          | `10000` | Default startup timeout in milliseconds inherited by servers that omit `startup_timeout_ms` (falls back to `timeout_ms`) |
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
| `startup_timeout_ms` | `integer`              | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `10000`) |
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
| `startup_timeout_ms` | `integer`             | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `10000`) |
| `defer_tools`        | `boolean`             | Inherited | Optional per-server override for top-level `defer_tools`                                                                                              |

Header and credential precedence for Streamable HTTP servers is `headers` > `header_files` > `bearer_token_file` > `auth_command`. Environment variable precedence for stdio servers is `env` > `env_files` > inherited environment (after `clear_proxy` strips proxy variables). Secret files and `auth_command` are resolved when connecting to the server, and inline secrets are redacted in debug output.

## CLI Flags

| Flag              | Value          | Description                                                                                       |
| ----------------- | -------------- | ------------------------------------------------------------------------------------------------- |
| `-c`, `--config`  | `PATH`         | Load servers from a TOML or JSON config file                                                      |
| `--http`          | `NAME=URL`     | Add a Streamable HTTP MCP server (repeatable)                                                     |
| `--listen`        | `PATH`         | Listen on a local Unix domain socket (also read from `OX_MCP_SOCK`) for [`ox mcp`][CLI Reference] |
| `--stdio`         | `NAME=COMMAND` | Add a stdio MCP server (repeatable)                                                               |
| `-V`, `--version` | None           | Print the plugin name and version, then exit                                                      |

## Protocol Behavior

- **`initialize`**:

  1. Connects to configured MCP servers in parallel, completing the MCP `initialize` / `notifications/initialized` handshake and calling `tools/list` and `prompts/list` (following `nextCursor` pagination)[^mcp-optional] within each server's `startup_timeout_ms` budget.
  2. Isolates per-server connection, discovery, and timeout failures by logging a structured warning and marking that server unavailable while keeping all healthy servers active. Only invalid configuration fails `initialize`.
  3. Marks discovered tools according to each server's effective `defer_tools` setting (default `true`).
  4. Builds the `mcp_tools` prompt section for deferred tools, populates `services` with each server's `ready` or `failed` status, and returns the aggregated `PluginManifest`. Clients connected over the `--listen` Unix socket receive `-32600` (`Invalid Request`) when calling `initialize`.

- **`tools/list`**: Returns `{ tools }` for all configured MCP servers, initializing lazily if needed.

- **`tool/call`**: Splits `<server>__<tool>`, forwards `tools/call` to the matching MCP server, and flattens `content` blocks (`text`, `image`, `audio`, `resource`, `resource_link`) and `isError` into `{ content, is_error, display }`.

- **`prompt/sections`**: Returns `{ sections }` containing the compact `mcp_tools` prompt section (or an empty list when no deferred MCP tools are discovered), initializing lazily if needed.

- **`command/list`**: Refreshes prompts from all connected MCP servers via `prompts/list` and returns `{ commands }`.

- **`command/invoke`**: Splits `<server>:<prompt>`, validates required prompt arguments (returning `-32602` naming any missing required arguments), forwards `prompts/get` to the matching MCP server, and flattens message content blocks into `{ content, description }`.

- **`service/restart`**: Validates the named server against the configured servers, reconnects it (or completes initial startup if the bridge has not yet initialized), and returns `{ service, manifest }` with the updated server status and refreshed `PluginManifest`.

- **`shutdown`**: Closes stdio MCP child processes cleanly, removes the Unix socket file if `--listen` was set, and exits. Clients connected over the `--listen` Unix socket receive `-32600` (`Invalid Request`) when calling `shutdown`.

- **Unix socket (`--listen` / `OX_MCP_SOCK`)**:

  1. Creates missing parent directories with `0o700` permissions.
  2. Removes any stale socket file at the path, failing if a live socket or non-socket file already exists.
  3. Binds the socket with `0o600` permissions and serves concurrent clients against the shared bridge state.
  4. Unlinks the socket on shutdown.

- **Streamable HTTP**: Sends JSON-RPC 2.0 `POST` requests with `Accept: application/json, text/event-stream`, propagates `Mcp-Session-Id` headers when returned by the server, and decodes both JSON and SSE responses.

[^mcp-optional]: MCP servers that return JSON-RPC `-32601` (`method not found`) for `tools/list` or `prompts/list`, or omit `capabilities.prompts`, are treated as having no tools or prompts respectively.

[CLI Reference]: ../../docs/reference/core/cli.md#ox-mcp
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
