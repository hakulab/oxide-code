---
title: Official Plugins
description: Shipped ox-plugin-compaction, ox-plugin-mcp, ox-plugin-stats, and ox-plugin-statusline plugins for oxide-code.
---

The `oxide-code` workspace ships four official plugins under `plugins/`, each built as a standalone executable with no runtime crate dependency on `ox-core`. `ox-plugin-compaction`, `ox-plugin-mcp`, and `ox-plugin-stats` implement the `ox-core` stdio NDJSON-RPC 2.0 [Plugin Protocol](plugin-protocol.md), while `ox-plugin-statusline` serves `ox-tui` `render` requests over a shared Unix-socket daemon or stdio.

| Plugin      | Binary / Nix Package                                                      | Capabilities                                                                                                     |
| ----------- | ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| Compaction  | [`ox-plugin-compaction`](../../../plugins/ox-plugin-compaction/README.md) | Handles `compaction/compact` by delegating initial and incremental summarization to `host/complete`              |
| MCP Bridge  | [`ox-plugin-mcp`](../../../plugins/ox-plugin-mcp/README.md)               | Bridges stdio and Streamable HTTP MCP servers as plugin tools, slash commands, and deferred tool prompt sections |
| Usage Stats | [`ox-plugin-stats`](../../../plugins/ox-plugin-stats/README.md)           | Overrides `/stats` with SQLite usage and cost reports and advertises a contextual TUI hint                       |
| Statusline  | [`ox-plugin-statusline`](../../../plugins/ox-plugin-statusline/README.md) | Renders ANSI SGR-styled TUI statuslines (`pill`, `plain`, `powerline`) via a shared Unix-socket daemon or stdio  |

## Installing and Locating Binaries

### Building from the Workspace

Build all four plugins alongside `ox` with Cargo:

```bash
cargo build --release --workspace
```

The compiled binaries are written to `target/release/ox-plugin-compaction`, `target/release/ox-plugin-mcp`, `target/release/ox-plugin-stats`, and `target/release/ox-plugin-statusline`. To build a single plugin crate, pass `-p <name>` (for example, `cargo build --release -p ox-plugin-stats`).

### Installing with Nix

The repository flake bundles all four official plugins with `ox` in `packages.<system>.default` and also exports `ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`, and `ox-plugin-statusline` individually under `packages.<system>` and `overlays.default`. In Home Manager, `programs.oxide-code.enable = true` installs all four official plugins by default, and individual plugins can be disabled with `defaultPlugins.<name> = false` (`compaction`, `mcp`, `stats`, or `statusline`):

```nix
programs.oxide-code = {
  enable = true;
  defaultPlugins.stats = false;
  defaultPlugins.statusline = false;
};
```

See the [Nix](../../guides/nix.md) guide for flake, overlay, and Home Manager setup.

## Auto-Enablement and Configuration

`ox` automatically enables the three `ox-core` official plugins (`compaction`, `stats`, and `mcp`) under `[[plugins]]` from a built-in allowlist when their executables are available beside the `ox` binary or on `PATH`. `ox-plugin-statusline` is managed directly by `ox-tui` under `[statusline]` when installed.

| Name         | Binary                 | Host      | Auto-enable policy                                                                                                                                                       |
| ------------ | ---------------------- | --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `compaction` | `ox-plugin-compaction` | `ox-core` | Always enabled under `[[plugins]]` when installed                                                                                                                        |
| `stats`      | `ox-plugin-stats`      | `ox-core` | Always enabled under `[[plugins]]` when installed                                                                                                                        |
| `mcp`        | `ox-plugin-mcp`        | `ox-core` | Enabled under `[[plugins]]` when `mcp.toml` / `mcp.json` is discovered (trusted `<workdir>/.ox/` or `$XDG_CONFIG_HOME/ox/`), inline `config` is set, or `enabled = true` |
| `statusline` | `ox-plugin-statusline` | `ox-tui`  | Launched directly by `ox-tui` unless `[statusline].enabled = false` or `[statusline].command` is set                                                                     |

Missing official plugin binaries are skipped silently. Non-official binaries are never auto-discovered.

To opt out of an `ox-core` official plugin, set `enabled = false` under `[[plugins]]` (no `command` needed):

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

Inline `[[plugins]].config` tables are merged on top of `--config` during `initialize`. See [MCP Plugin](mcp-plugin.md) and the [`ox-plugin-mcp` README](../../../plugins/ox-plugin-mcp/README.md) for CLI flags, configuration schemas, deferred tool discovery, and Unix-socket IPC.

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

Run `/stats [day|week|month|all]` in the TUI to view usage for the last 24 hours, 7 days, 30 days, or all time (default: `all`). See the [`ox-plugin-stats` README](../../../plugins/ox-plugin-stats/README.md) for crate and JSON-RPC details.

### `ox-plugin-compaction`

Implements `compaction/compact` (`"compaction": true` in its manifest) to handle automatic and manual (`/compact`) conversation compaction by delegating summarization to `host/complete` and wrapping the result with `<modified-files>`, `<read-files>`, and `active_skills` inside `<compaction-summary>...</compaction-summary>`.

`ox-plugin-compaction` is auto-enabled whenever installed. Configure it without repeating `command`:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

`ox-plugin-compaction` accepts no CLI flags and one optional `[[plugins]].config` field (`max_tokens`, forwarded in `host/complete` requests). See [Compaction](../core/compaction.md) for triggers, safe cut points, and session boundaries, and the [`ox-plugin-compaction` README](../../../plugins/ox-plugin-compaction/README.md) for prompt resolution and RPC details.

### `ox-plugin-statusline`

Renders the TUI status bar out of process as a shared Unix-socket daemon (falling back to a private stdio child process) supporting `pill`, `plain`, and `powerline` styles, built-in segments, and cached `{ command = [...] }` segments.

Unlike the `ox-core` plugins above, `ox-plugin-statusline` is configured under `[statusline]` in `config.toml` and launched directly by `ox-tui`. Set `[statusline].enabled = false` to hide the status bar, or set `[statusline].command` to run a one-shot external command. See [Statusline](../tui/statusline.md) for layout and styling options, and the [`ox-plugin-statusline` README](../../../plugins/ox-plugin-statusline/README.md) for standalone CLI flags and `render` RPC details.

## Writing Custom Plugins

To build your own plugin in any language, see the [Building Plugins](../../guides/building-plugins.md) guide and the [Plugin Protocol](plugin-protocol.md) reference.
