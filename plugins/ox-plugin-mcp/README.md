# `ox-plugin-mcp`

Out-of-process Model Context Protocol (MCP) bridge plugin for `oxide-code` (`ox`). It connects to local stdio and remote Streamable HTTP MCP servers and exposes their tools, prompts, and deferred tool indexes over stdio NDJSON-RPC 2.0, with an optional local Unix domain socket for `ox mcp`.

`ox` auto-enables `ox-plugin-mcp` under `name = "mcp"` when the binary is installed and at least one MCP configuration source is present: a discovered `mcp.toml` or `mcp.json` (in trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`), an inline `[[plugins]].config` table, or explicit `enabled = true`.

## Building

Build the binary with Cargo or Nix:

```bash
cargo build --release -p ox-plugin-mcp
nix build .#ox-plugin-mcp
```

## CLI Flags and Environment

| Flag             | Value          | Description                                                          |
| ---------------- | -------------- | -------------------------------------------------------------------- |
| `-c`, `--config` | `PATH`         | Load server definitions from a TOML or JSON file.                    |
| `--stdio`        | `NAME=COMMAND` | Add a stdio MCP server (repeatable).                                 |
| `--http`         | `NAME=URL`     | Add a Streamable HTTP MCP server (repeatable).                       |
| `--listen`       | `PATH`         | Listen on a local Unix domain socket (also read from `OX_MCP_SOCK`). |

## Configuration Schema

Configuration files accept TOML or JSON. Top-level keys are `defer_tools` (boolean, default `true`) and `servers` (alias `mcpServers` in JSON).

- **Stdio server fields**: `command` (executable string or argv array, required), `args` (`string[]`, default `[]`), `env` (`map<string, string>`, default `{}`), `timeout_ms` (integer, default `30000`), and `defer_tools` (boolean, inherits top-level default).
- **Streamable HTTP server fields**: `url` (`http://` or `https://` endpoint, required), `headers` (`map<string, string>`, default `{}`), `timeout_ms` (integer, default `30000`), and `defer_tools` (boolean, inherits top-level default).
- **Server naming**: Server keys must be non-empty and must not contain `__` or `:`. Discovered tools are namespaced as `<server>__<tool>` and prompts as `<server>:<prompt>`.
- **Inline merge**: Any non-empty `config` object passed in `initialize` (from `[[plugins]].config`) is validated and merged on top of CLI and `--config` settings, overriding `defer_tools` when explicitly present and inserting or replacing entries in `servers`.

## JSON-RPC Methods and Socket Behavior

| Method            | Description                                                                                                                |
| ----------------- | -------------------------------------------------------------------------------------------------------------------------- |
| `initialize`      | Merges inline `config`, connects to configured servers, lists tools and prompts, builds `mcp_tools`, and returns manifest. |
| `tools/list`      | Returns `{ tools }` across all connected servers, initializing lazily if needed.                                           |
| `tool/call`       | Routes `<server>__<tool>` to the matching MCP server and returns `{ content, is_error }`.                                  |
| `command/list`    | Refreshes MCP prompts across all connected servers and returns `{ commands }`.                                             |
| `command/invoke`  | Routes `<server>:<prompt>`, validates required arguments, and returns `{ content, description }`.                          |
| `prompt/sections` | Returns `{ sections }` with the `mcp_tools` deferred-tool index when deferred tools exist.                                 |
| `shutdown`        | Closes connected MCP servers, removes the Unix socket, and exits. Returns `-32600` (`Invalid Request`) over `--listen`.    |

When `--listen` (or `OX_MCP_SOCK`) is set, `ox-plugin-mcp` removes any stale socket file at that path (refusing to remove non-socket files), binds the Unix domain socket with `0o600` permissions, serves concurrent clients against the shared bridge state, and unlinks the socket on shutdown.

## Documentation

- [MCP Plugin Reference](../../docs/reference/extensions/mcp-plugin.md)
- [`ox mcp` CLI Reference](../../docs/reference/core/cli.md#ox-mcp)
