---
title: Official Plugins
description: Shipped official plugins, auto-enable rules, and configuration for oxide-code.
---

The `oxide-code` workspace ships official plugins under `plugins/`, each built as a standalone executable with no runtime crate dependency on `ox-core`. Core plugins implement the `ox-core` stdio NDJSON-RPC 2.0 [Plugin Protocol][plugin-protocol], while TUI plugins serve `ox-tui` requests over a shared Unix-socket daemon or stdio.

| Plugin / Nix Package                           | Capabilities                                                                                             |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| [`ox-plugin-compaction`][ox-plugin-compaction] | Handles `compaction/compact` by delegating initial and incremental summarization to `host/complete`      |
| [`ox-plugin-mcp`][ox-plugin-mcp]               | Bridges stdio and Streamable HTTP MCP servers as plugin tools, slash commands, and deferred tool indexes |
| [`ox-plugin-stats`][ox-plugin-stats]           | Provides `/stats` with SQLite usage and cost reports and advertises a contextual TUI hint                |
| [`ox-plugin-statusline`][ox-plugin-statusline] | Renders ANSI SGR-styled TUI statuslines via a shared Unix-socket daemon or stdio                         |
| [`ox-plugin-tools`][ox-plugin-tools]           | Provides core `read`, `write`, `edit`, and `bash` tools with drift tracking and `$/cancelRequest`        |

## Installing and Locating Binaries

### Building from the Workspace

Build all official plugins alongside `ox` with Cargo:

```bash
cargo build --release --workspace
```

The compiled plugin binaries are written to `target/release/<binary>` for each crate listed in the table above. To build a single plugin crate, pass `-p <binary>` (for example, `cargo build --release -p ox-plugin-stats`).

### Installing with Nix

The repository flake bundles all official plugins with `ox` by default and exposes individual plugin packages and Home Manager toggles. See the [Nix guide][nix-guide] for flake, overlay, and Home Manager setup.

## Auto-Enablement and Configuration

`ox` automatically enables `ox-core` official plugins under `[[plugins]]` from a built-in allowlist when their executables are available beside the `ox` binary or on `PATH`, while `ox-tui` manages TUI plugins directly under their own configuration sections:

| Name         | Binary                 | Host      | Auto-enable policy                                                                                                                                                       |
| ------------ | ---------------------- | --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `compaction` | `ox-plugin-compaction` | `ox-core` | Always enabled under `[[plugins]]` when installed                                                                                                                        |
| `stats`      | `ox-plugin-stats`      | `ox-core` | Always enabled under `[[plugins]]` when installed                                                                                                                        |
| `tools`      | `ox-plugin-tools`      | `ox-core` | Always enabled under `[[plugins]]` when installed (defaults `timeout_ms = 0` so `bash` honors `timeout_secs`)                                                            |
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

Supplying an explicit `command` overrides auto-discovery for that plugin verbatim. See [Configuration][configuration] for the full `[[plugins]]` schema.

## Writing Custom Plugins

To build your own plugin in any language, see the [Building Plugins][building-plugins] guide and the [Plugin Protocol][plugin-protocol] reference.

[building-plugins]: ../../guides/building-plugins.md
[configuration]: ../core/configuration.md
[nix-guide]: ../../guides/nix.md
[ox-plugin-compaction]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-compaction/README.md
[ox-plugin-mcp]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-mcp/README.md
[ox-plugin-stats]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-stats/README.md
[ox-plugin-statusline]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-statusline/README.md
[ox-plugin-tools]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-tools/README.md
[plugin-protocol]: ../extensions/plugin-protocol.md
