# ox-plugin-mcp

`ox-plugin-mcp` is the official Model Context Protocol (MCP) bridge plugin for `oxide-code`. It bridges local stdio and remote Streamable HTTP MCP servers into the `ox` tool and command registries over the [Plugin Protocol].

## Building

```bash
cargo build --release -p ox-plugin-mcp
nix build '.#ox-plugin-mcp'
```

## Tool and Command Namespacing

The plugin exposes MCP tools as `<server>__<tool>` and prompts as slash commands named `<server>:<prompt>`, alongside the built-in `/mcp reconnect [server]` and `/mcp auth <server>` management commands. To prevent collisions, server names must be non-empty and must not end with `_` or contain `__` or `:`.

## Deferred Tool Discovery

By default (`defer_tools = true`), `ox-plugin-mcp` omits full MCP tool schemas from initial model requests and publishes a compact index grouped by server with one-line descriptions. When the model needs a tool, it calls `load_tool_schemas` to load the full schema on demand.

Set `defer_tools = false` at the top level of the config file to load all MCP tool schemas eagerly, or set `defer_tools` on an individual server entry to override the top-level default for that server. Eager tools are omitted from the compact index, and the index itself is omitted when no deferred tools remain.

After the model loads a tool's schema, `ox` includes it in subsequent turns. During compaction, recently used schemas stay loaded within a character budget, and evicted tools return to the compact index so they can be reloaded later.

## Configuration

`ox` auto-enables `ox-plugin-mcp` under `name = "mcp"` without requiring an explicit `command` when any of the following applies:

- `mcp.toml` or `mcp.json` exists in an auto-discovered path (trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`).
- A top-level `[mcp]` table is present in `config.toml` (set `enabled = false` inside `[mcp]` to opt out).
- Inline `[[plugins]]` configuration sets a non-empty `config` table or `enabled = true` for `name = "mcp"`.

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

| Field                | Type               | Default  | Description                                                                                                              |
| -------------------- | ------------------ | -------- | ------------------------------------------------------------------------------------------------------------------------ |
| `defer_tools`        | `boolean`          | `true`   | Defer full MCP tool schemas until loaded on demand unless overridden on a server entry                                   |
| `timeout_ms`         | `integer`          | `120000` | Default per-request timeout in milliseconds inherited by servers that omit `timeout_ms`                                  |
| `startup_timeout_ms` | `integer`          | `30000`  | Default startup timeout in milliseconds inherited by servers that omit `startup_timeout_ms` (falls back to `timeout_ms`) |
| `max_list_pages`     | `integer`          | `64`     | Default maximum number of pages fetched for paginated `tools/list` and `prompts/list` requests                           |
| `servers`            | `map<string, map>` | `{}`     | Map of server namespace names to stdio or Streamable HTTP server entries (alias `mcpServers`)                            |

### Stdio Server Fields

| Field                | Type                    | Default   | Description                                                                                                                                                           |
| -------------------- | ----------------------- | --------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `command`            | `string` or `string[]`  | Required  | Executable string or full argv array (must include a non-empty executable)                                                                                            |
| `args`               | `string[]`              | `[]`      | Additional arguments appended after `command`                                                                                                                         |
| `env`                | `map<string, string>`   | `{}`      | Extra environment variables passed to the server process (overrides `env_files`, `env_commands`, and inherited environment)                                           |
| `env_files`          | `map<string, string>`   | `{}`      | Map of environment variable names to files whose trimmed UTF-8 contents provide values                                                                                |
| `env_commands`       | `map<string, string[]>` | `{}`      | Map of environment variable names to argv commands executed directly (without a shell) whose trimmed UTF-8 stdout provides values                                     |
| `clear_proxy`        | `boolean`               | `false`   | Strip `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and their lowercase counterparts from the child environment before `env`, `env_files`, and `env_commands` |
| `timeout_ms`         | `integer`               | Inherited | Per-request timeout in milliseconds (defaults to top-level `timeout_ms`, otherwise `120000`)                                                                          |
| `startup_timeout_ms` | `integer`               | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `30000`)                 |
| `max_list_pages`     | `integer`               | Inherited | Maximum number of pages fetched for paginated list requests (defaults to top-level `max_list_pages`, otherwise `64`)                                                  |
| `defer_tools`        | `boolean`               | Inherited | Optional per-server override for top-level `defer_tools`                                                                                                              |
| `subagent_only`      | `boolean`               | `false`   | Exclude tools from the root agent and its `mcp_tools` prompt section, exposing them only to spawned subagents                                                         |

### Streamable HTTP Server Fields

| Field                   | Type                  | Default   | Description                                                                                                                                                                                         |
| ----------------------- | --------------------- | --------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `url`                   | `string`              | Required  | Endpoint URL for JSON-RPC `POST` requests (must start with `http://` or `https://`)                                                                                                                 |
| `headers`               | `map<string, string>` | `{}`      | Optional HTTP headers attached to every request (overrides `header_files` case-insensitively)                                                                                                       |
| `header_files`          | `map<string, string>` | `{}`      | Map of HTTP header names to files whose trimmed UTF-8 contents provide header values                                                                                                                |
| `bearer_token_file`     | `string`              | Unset     | Path to a secret file whose trimmed UTF-8 contents set `Authorization: Bearer <token>` (ignored if already set)                                                                                     |
| `auth_command`          | `string[]`            | Unset     | Command printing a plain-text bearer token or JSON object (`token` / `access_token` plus optional `expires_at` / `expires_in`) to stdout (ignored if `Authorization` or `bearer_token_file` is set) |
| `auth_command_ttl_secs` | `integer`             | Unset     | Fallback cache TTL in seconds (`≥ 1`) for `auth_command` tokens when stdout does not include an explicit expiry                                                                                     |
| `oauth`                 | `table`               | Unset     | [OAuth 2.1 + PKCE] authentication configuration for this server                                                                                                                                     |
| `extra_ca_certs`        | `string[]`            | `[]`      | PEM CA certificate bundle paths (when non-empty, replaces the system trust store for this server)                                                                                                   |
| `no_proxy`              | `boolean`             | `false`   | Disable system and environment HTTP proxies for this server                                                                                                                                         |
| `timeout_ms`            | `integer`             | Inherited | Per-request timeout in milliseconds (defaults to top-level `timeout_ms`, otherwise `120000`)                                                                                                        |
| `startup_timeout_ms`    | `integer`             | Inherited | Per-server startup timeout in milliseconds (defaults to top-level `startup_timeout_ms`, then per-server or top-level `timeout_ms`, otherwise `30000`)                                               |
| `max_list_pages`        | `integer`             | Inherited | Maximum number of pages fetched for paginated list requests (defaults to top-level `max_list_pages`, otherwise `64`)                                                                                |
| `defer_tools`           | `boolean`             | Inherited | Optional per-server override for top-level `defer_tools`                                                                                                                                            |
| `subagent_only`         | `boolean`             | `false`   | Exclude tools from the root agent and its `mcp_tools` prompt section, exposing them only to spawned subagents                                                                                       |

Credential and environment precedence (highest to lowest):

- **HTTP headers & auth**: `headers` > `header_files` > `bearer_token_file` > `auth_command` > `oauth`
- **Stdio environment**: `env` > `env_files` > `env_commands` > inherited environment (after `clear_proxy` strips proxy variables)

Secret files, `env_commands`, and `auth_command` are resolved when connecting to the server, command output is never logged, and inline secrets and command arguments are redacted in debug output. `auth_command` caches tokens in memory, refreshes proactively within `min(60s, ttl / 2)` before expiry, and performs a single-flight refresh on HTTP `401` (at most one retry per request).

### OAuth 2.1 + PKCE (`[servers.<name>.oauth]`)

| Field                  | Type       | Default | Description                                                                                                       |
| ---------------------- | ---------- | ------- | ----------------------------------------------------------------------------------------------------------------- |
| `client_id`            | `string`   | Unset   | Pre-registered OAuth client identifier (attempts Dynamic Client Registration under RFC 7591 when omitted)         |
| `client_secret`        | `string`   | Unset   | Optional inline OAuth client secret (redacted in debug output)                                                    |
| `client_secret_file`   | `string`   | Unset   | Optional path to a secret file whose trimmed UTF-8 contents provide the OAuth client secret                       |
| `scopes`               | `string[]` | `[]`    | Optional OAuth scopes requested during authorization                                                              |
| `authorization_server` | `string`   | Unset   | Optional authorization server issuer URL override (skips RFC 9728 Protected Resource Metadata discovery when set) |

Interactive login and token lifecycle:

- **Non-blocking startup**: OAuth-enabled HTTP servers never block startup or launch a browser during `initialize`. When no valid or silently refreshable token exists in `$XDG_STATE_HOME/ox/mcp-tokens.json` (`0600` file inside a `0700` directory, coordinated via a sibling `.lock`), the server reports `auth_required` with instructions to run `/mcp auth <server>` or `ox mcp auth <server>`.
- **Discovery and callback**: Interactive login discovers Protected Resource Metadata (RFC 9728) and Authorization Server Metadata (RFC 8414 / OIDC, validating `issuer` against the queried URL), runs Dynamic Client Registration (RFC 7591) when `client_id` is omitted, binds a loopback `127.0.0.1:0` callback with PKCE `S256` and constant-time `state` checks, exchanges the code for tokens, and reconnects the server.
- **Endpoint transport policy**: OAuth endpoints require `https://`, except loopback `http://` endpoints (`localhost`, `127.0.0.1`, `[::1]`) are allowed when the explicit `authorization_server` (or configured server URL when unset) is itself loopback `http://`.
- **Silent refresh**: Runs under the cross-process file lock (bounded by `startup_timeout_ms` on connect) and purges stale tokens on `invalid_grant`.

## CLI Flags

| Flag              | Value          | Description                                                                                       |
| ----------------- | -------------- | ------------------------------------------------------------------------------------------------- |
| `-c`, `--config`  | `PATH`         | Load servers from a TOML or JSON config file                                                      |
| `--config-stdin`  | None           | Read JSON MCP configuration overlay from stdin (used by `ox mcp auth` to avoid secrets in argv)   |
| `--http`          | `NAME=URL`     | Add a Streamable HTTP MCP server (repeatable)                                                     |
| `--listen`        | `PATH`         | Listen on a local Unix domain socket (also read from `OX_MCP_SOCK`) for [`ox mcp`][CLI Reference] |
| `--stdio`         | `NAME=COMMAND` | Add a stdio MCP server (repeatable)                                                               |
| `-V`, `--version` | None           | Print the plugin name and version, then exit                                                      |

Subcommand: `ox-plugin-mcp auth <server>` runs the interactive OAuth 2.1 + PKCE flow for `<server>` and saves the token to `$XDG_STATE_HOME/ox/mcp-tokens.json`.

## Web Search and Fetch Recipes

`ox-core` keeps zero HTML scraping or search-client dependencies. For general, provider-agnostic `web_search` and `web_fetch` tools across any model, connect external MCP servers under `[mcp.servers.<name>]` in `config.toml`:

```toml title="config.toml"
# Page fetching via the official MCP Fetch server (stdio)
[mcp.servers.fetch]
command = ["uvx", "mcp-server-fetch"]

# Web search via Exa (Streamable HTTP)
[mcp.servers.exa]
url = "https://mcp.exa.ai/mcp"
bearer_token_file = "/path/to/exa.key"

# Web search via Brave Search (stdio with secret file)
[mcp.servers.brave]
command = ["npx", "-y", "@modelcontextprotocol/server-brave-search"]
env_files = { BRAVE_API_KEY = "/path/to/brave.key" }
```

Discovered tools appear as `fetch__fetch`, `exa__web_search_exa`, and `brave__brave_web_search` (loaded on demand when `defer_tools = true`). For provider-native server-side tools, see [Server-Side Tools and `extra_body`][server-tools-docs].

## Protocol Behavior

| Method            | Behavior                                                                                                                                                                                                                  |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`      | Connects to servers in parallel (`startup_timeout_ms`), overlaps `tools/list` and `prompts/list` discovery[^mcp-optional], marks deferred tools (`deferred: true`), builds `mcp_tools`, and returns the plugin manifest   |
| `tools/list`      | Returns all discovered MCP tools (initializing lazily if needed)                                                                                                                                                          |
| `tool/call`       | Dispatches `tools/call` concurrently to the named server, maps `isError` to `is_error`, and returns flattened `content` (falling back to `structuredContent` as JSON text when `content` has no blocks)                   |
| `prompt/sections` | Returns the `mcp_tools` prompt section (or an empty list when no deferred tools exist), initializing lazily if needed                                                                                                     |
| `command/list`    | Refreshes prompts from all connected servers via `prompts/list` and returns `/mcp` plus discovered prompt slash commands                                                                                                  |
| `command/invoke`  | Handles `/mcp reconnect [server]` and `/mcp auth <server>`, or splits `<server>:<prompt>`, validates required arguments (returning `-32602` on missing ones), forwards `prompts/get`, and flattens message content blocks |
| `service/restart` | Validates and reconnects the named server (or completes initial startup) and returns the updated service status and refreshed plugin manifest                                                                             |
| `shutdown`        | Cancels and drains in-flight requests, closes stdio MCP child processes cleanly, removes the Unix socket if `--listen` was set, and exits                                                                                 |

- **Concurrency and cancellation**: Handles JSON-RPC requests concurrently on stdio and Unix socket connections, advertises `cancellation` in `capabilities`, and honors `$/cancelRequest` for in-flight `tool/call` requests with JSON-RPC error `-32800` (`request cancelled`) without triggering HTTP reconnection or disconnecting sibling calls.

- **Tool annotations**: Maps MCP `annotations.readOnlyHint: true` to both `read_only: true` and `parallel_safe: true` on discovered tool definitions, defaulting both flags to `false` when the hint is `false` or omitted.

- **Error isolation**: Only invalid configuration fails `initialize`. Per-server connection, discovery, or timeout failures log a warning and mark only that server `failed` in `services`.

- **Pagination guards**: `tools/list` and `prompts/list` follow `nextCursor` up to `max_list_pages` (default `64`) and fail immediately if a server returns a repeated cursor.

- **Reconnection and diagnostics**:

  - Streamable HTTP startup retries transient transport failures (`429`, `502`, `503`, `504`, timeouts, and transient socket errors) with bounded exponential backoff (up to 3 attempts, 250ms initial delay, 5s max delay, honoring numeric `Retry-After` within `startup_timeout_ms`).
  - TLS, auth (`401` / `403`), and endpoint (`400` / `404`) errors fail fast with actionable hints.
  - Mid-session transient HTTP failures reconnect automatically (retrying prompt listing and retrieval once without replaying tool calls). Run `/mcp reconnect [server]` to reconnect on demand.

- **Unix socket (`--listen` / `OX_MCP_SOCK`)**: Creates missing parent directories with `0o700` permissions, removes any stale socket (failing on a live socket or non-socket file), binds with `0o600` permissions to serve concurrent clients, and unlinks on shutdown. Clients connected over the Unix socket receive `-32600` (`Invalid Request`) for `initialize` and `shutdown`.

- **Streamable HTTP**: Sends JSON-RPC 2.0 `POST` requests with `Accept: application/json, text/event-stream`, propagates `Mcp-Session-Id` headers when returned by the server, and decodes both JSON and SSE responses. The plugin follows only HTTP 307 and 308 redirects that keep the same scheme, host, and port.

[^mcp-optional]: MCP servers that return JSON-RPC `-32601` (`method not found`) for `tools/list` or `prompts/list`, or omit `capabilities.prompts`, are treated as having no tools or prompts respectively.

[CLI Reference]: ../../docs/reference/core/cli.md#ox-mcp
[OAuth 2.1 + PKCE]: #oauth-21--pkce-serversnameoauth
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
[server-tools-docs]: ../../docs/reference/core/configuration.md#server-side-tools-and-extra_body
