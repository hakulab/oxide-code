---
title: Official Plugins
description: Shipped ox-plugin-mcp, ox-plugin-stats, and ox-plugin-compaction plugins for oxide-code.
---

The `oxide-code` workspace ships three official plugins under `plugins/`. Each plugin communicates with `ox` over stdio NDJSON-RPC 2.0 via the [Plugin Protocol](plugin-protocol.md), with no runtime crate dependency on `ox-core`.

| Plugin      | Binary / Nix Package   | Capabilities                                                                                                     |
| ----------- | ---------------------- | ---------------------------------------------------------------------------------------------------------------- |
| MCP Bridge  | `ox-plugin-mcp`        | Bridges stdio and Streamable HTTP MCP servers as plugin tools, slash commands, and deferred tool prompt sections |
| Usage Stats | `ox-plugin-stats`      | Overrides `/stats` with SQLite usage and cost reports and advertises a contextual TUI hint                       |
| Compaction  | `ox-plugin-compaction` | Handles `compaction/compact` by delegating initial and incremental summarization to `host/complete`              |

## Installing and Locating Binaries

### Building from the Workspace

Build all three plugins alongside `ox` with Cargo:

```bash
cargo build --release --workspace
```

The compiled binaries are written to `target/release/ox-plugin-mcp`, `target/release/ox-plugin-stats`, and `target/release/ox-plugin-compaction`. To build a single plugin crate, pass `-p <name>` (for example, `cargo build --release -p ox-plugin-stats`).

### Installing with Nix

The repository flake bundles all three official plugins with `ox` in `packages.<system>.default` and also exports `ox-plugin-compaction`, `ox-plugin-mcp`, and `ox-plugin-stats` individually under `packages.<system>` and `overlays.default`. In Home Manager, `programs.oxide-code.enable = true` installs all three official plugins by default, and individual plugins can be disabled with `defaultPlugins.<name> = false`:

```nix
programs.oxide-code = {
  enable = true;
  defaultPlugins.stats = false;
};
```

See the [Nix](../../guides/nix.md) guide for flake, overlay, and Home Manager setup.

## Auto-Enablement and Configuration

`ox` automatically enables shipped official plugins from a built-in allowlist when their executables are available beside the `ox` binary or on `PATH`:

| Name         | Binary                 | Auto-enable policy                                                                                                                                   |
| ------------ | ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `compaction` | `ox-plugin-compaction` | Always enabled when installed                                                                                                                        |
| `stats`      | `ox-plugin-stats`      | Always enabled when installed                                                                                                                        |
| `mcp`        | `ox-plugin-mcp`        | Enabled when `mcp.toml` / `mcp.json` is discovered (trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`), inline `config` is set, or `enabled = true` |

Missing official plugin binaries are skipped silently. Non-official binaries are never auto-discovered.

To opt out of an official plugin, set `enabled = false` under `[[plugins]]` (no `command` needed):

```toml
[[plugins]]
name = "stats"
enabled = false
```

To customize options, environment variables, or timeouts without repeating the binary path, omit `command`:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

Supplying an explicit `command` overrides auto-discovery for that plugin verbatim. See [Configuration](../core/configuration.md) for the full `[[plugins]]` schema.

### `ox-plugin-mcp`

Bridges local stdio and remote Streamable HTTP Model Context Protocol (MCP) servers into the `ox` tool and command registries, namespacing tools as `<server>__<tool>` and prompts as `<server>:<prompt>`. Discovered tools default to deferred loading (`defer_tools = true`) with a compact `mcp_tools` prompt section.

```toml
# Auto-enabled when ~/.config/ox/mcp.toml (or trusted .ox/mcp.toml) exists,
# or with inline server configuration:
[[plugins]]
name = "mcp"

[plugins.config.servers.local]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
```

You can also configure `ox-plugin-mcp` with an explicit `command` and CLI flags:

```toml
[[plugins]]
name = "mcp"
command = ["ox-plugin-mcp", "--config", "/path/to/mcp.toml"]
```

Key CLI flags:

- `-c`, `--config <PATH>`: Load server definitions from a TOML or JSON file.
- `--stdio <NAME=COMMAND>`: Add a stdio MCP server (repeatable).
- `--http <NAME=URL>`: Add a Streamable HTTP MCP server (repeatable).
- `--listen <PATH>`: Expose a local Unix domain socket (also read from `OX_MCP_SOCK`) for `ox mcp`.

Inline `[[plugins]].config` tables are merged on top of `--config` during `initialize`. See [MCP Plugin](mcp-plugin.md) for the full configuration file schema, deferred tool discovery rules, and protocol behavior.

### `ox-plugin-stats`

Overrides the built-in `/stats` slash command by opening the host SQLite state database in read-only mode, aggregating rows from `usage_events`, and rendering a Markdown table with per-model turns, input tokens, output tokens, cache read and write tokens, and estimated USD cost. It also advertises a static contextual TUI hint (`stats_command`) reminding users about `/stats`.

`ox-plugin-stats` is auto-enabled whenever installed. To disable it:

```toml
[[plugins]]
name = "stats"
enabled = false
```

`ox-plugin-stats` accepts no CLI flags or `[[plugins]].config` options. It resolves the SQLite database path in precedence order:

1. `context.state_db_path` passed in `command/invoke`.
2. `state_db_path` passed in `initialize`.
3. The `OX_STATE_DB` environment variable.
4. `$XDG_STATE_HOME/ox/state.db` (or `$HOME/.local/state/ox/state.db`).

Run `/stats [day|week|month|all]` in the TUI to view usage for the last 24 hours, 7 days, 30 days, or all time (default: `all`).

### `ox-plugin-compaction`

Implements `compaction/compact` (`"compaction": true` in its manifest) to handle automatic and manual (`/compact`) conversation compaction. It resolves the compaction system prompt (`.ox/prompts/compact.md` > `prompt_file` > `prompt_override` > default initial or incremental template, rendering `{{default}}`, `{{cwd}}`, and `{{model}}`), formats the older messages using fair water-filling budgeting across a `64,000`-character tool-output budget alongside `PreCompact` hook guidance and optional focus instructions, calls the host `host/complete` callback, extracts `<modified-files>` and `<read-files>` from tool calls and prior summaries, and wraps the summary, file lists, and `active_skills` in `<compaction-summary>...</compaction-summary>`.

`ox-plugin-compaction` is auto-enabled whenever installed. Configure it without repeating `command`:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

`ox-plugin-compaction` accepts no CLI flags and one optional `[[plugins]].config` field:

- `max_tokens` (unsigned integer, optional): Maximum completion tokens forwarded in `host/complete` requests.

See [Compaction](../core/compaction.md) for triggers, safe cut points, deterministic preservation, and session boundaries.

## Writing Custom Plugins

To build your own plugin in any language, see the [Building Plugins](../../guides/building-plugins.md) guide and the [Plugin Protocol](plugin-protocol.md) reference.
