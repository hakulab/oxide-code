---
title: Official Plugins
description: Shipped official plugins, auto-enable rules, and configuration for oxide-code.
---

The `oxide-code` workspace ships official plugins under `plugins/` alongside the external official memory plugin [`ox-plugin-memory`][ox-plugin-memory], each built as a standalone executable with no runtime crate dependency on `ox-core`. Core plugins implement the `ox-core` stdio NDJSON-RPC 2.0 [Plugin Protocol], while TUI plugins serve `ox-tui` requests over a shared Unix-socket daemon or stdio.

| Plugin / Nix Package                           | Capabilities                                                                                                      |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| [`ox-plugin-compaction`][ox-plugin-compaction] | Handles `compaction/compact` by delegating initial and incremental summarization to `host/complete`               |
| [`ox-plugin-guard`][ox-plugin-guard]           | Evaluates declarative TOML prompt (`host/complete`) and agent (`invoke_subagent`) lifecycle guard hooks           |
| [`ox-plugin-mcp`][ox-plugin-mcp]               | Bridges stdio and Streamable HTTP MCP servers as plugin tools, slash commands, and deferred tool indexes          |
| [`ox-plugin-memory`][ox-plugin-memory]         | External multi-harness persistent memory plugin from [`hakulab/agent-memory`][ox-plugin-memory]                   |
| [`ox-plugin-stats`][ox-plugin-stats]           | Provides `/stats` with SQLite usage and cost reports and advertises a contextual TUI hint                         |
| [`ox-plugin-statusline`][ox-plugin-statusline] | Renders ANSI SGR-styled TUI statuslines via a shared Unix-socket daemon or stdio                                  |
| [`ox-plugin-tools`][ox-plugin-tools]           | Provides core `read`, `write`, `edit`, `glob`, `grep`, and `bash` tools with drift tracking and `$/cancelRequest` |

## Installing and Locating Binaries

The Nix flake (`oxWithPlugins`) bundles all official plugins including `ox-plugin-memory` alongside `ox` (see [Nix]). Homebrew and prebuilt release archives bundle workspace plugins under `plugins/` alongside `ox` (see [Getting Started]), while standalone tarball and Homebrew users install [`agent-memory`][ox-plugin-memory] separately to enable `ox-plugin-memory`. When building from source, compile an individual workspace plugin crate into `target/release/<binary>` with:

```bash
cargo build --release -p <binary>
```

At runtime, `ox` looks for each official plugin binary beside the `ox` executable first, then on `PATH`.

## Auto-Enablement and Configuration

`ox` automatically enables `ox-core` official plugins under `[[plugins]]` from a built-in allowlist when their executables are available beside the `ox` binary or on `PATH`, while `ox-tui` manages TUI plugins directly under their own configuration sections. Config-gated plugins check trusted `<workdir>/.ox/` and `$XDG_CONFIG_HOME/ox/` for their config files, and also activate when inline `config` or `enabled = true` is set:

| Name         | Binary                 | Host      | Auto-enable policy                                                                        |
| ------------ | ---------------------- | --------- | ----------------------------------------------------------------------------------------- |
| `compaction` | `ox-plugin-compaction` | `ox-core` | Always enabled when installed                                                             |
| `memory`     | `ox-plugin-memory`     | `ox-core` | Always enabled when installed                                                             |
| `stats`      | `ox-plugin-stats`      | `ox-core` | Always enabled when installed                                                             |
| `tools`      | `ox-plugin-tools`      | `ox-core` | Always enabled when installed (defaults `timeout_ms = 0` so `bash` honors `timeout_secs`) |
| `guard`      | `ox-plugin-guard`      | `ox-core` | Enabled (with `timeout_ms = 0`) when `guard.toml` is discovered or configured inline      |
| `mcp`        | `ox-plugin-mcp`        | `ox-core` | Enabled when `mcp.toml` / `mcp.json` is discovered or configured inline                   |
| `statusline` | `ox-plugin-statusline` | `ox-tui`  | Launched directly by `ox-tui` unless `[statusline].enabled = false` or `command` is set   |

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

Supplying an explicit `command` overrides auto-discovery for that plugin verbatim. See [Configuration] for the full `[[plugins]]` schema.

## Writing Custom Plugins

To build your own plugin in any language, see the [Building Plugins] guide and the [Plugin Protocol] reference.

[Building Plugins]: ../../guides/building-plugins.md
[Configuration]: ../core/configuration.md
[Getting Started]: ../../guides/getting-started.md
[Nix]: ../../guides/nix.md
[ox-plugin-compaction]: ../../../plugins/ox-plugin-compaction/README.md
[ox-plugin-guard]: ../../../plugins/ox-plugin-guard/README.md
[ox-plugin-mcp]: ../../../plugins/ox-plugin-mcp/README.md
[ox-plugin-memory]: https://github.com/hakulab/agent-memory
[ox-plugin-stats]: ../../../plugins/ox-plugin-stats/README.md
[ox-plugin-statusline]: ../../../plugins/ox-plugin-statusline/README.md
[ox-plugin-tools]: ../../../plugins/ox-plugin-tools/README.md
[Plugin Protocol]: ../extensions/plugin-protocol.md
