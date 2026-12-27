---
title: Official Plugins
description: Shipped official plugins, auto-enable rules, and configuration for oxide-code.
sidebar:
  order: 1
---

`oxide-code` ships with official plugins for provider authentication, core file and shell tools, [conversation compaction][Compaction], configurable goal loops and completeness gates, declarative [guard hooks][Hooks], MCP server bridging, scheduled timers and cron wakeups, usage statistics, and [TUI statuslines][Statusline], alongside the external [`ox-plugin-memory`][ox-plugin-memory] plugin for persistent memory. Each plugin runs as a standalone out-of-process executable over the [Plugin Protocol] (or a shared Unix-socket daemon for the TUI statusline).

| Plugin                                           | Capabilities                                                                                                   |
| ------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| [`ox-plugin-auth-openai`][ox-plugin-auth-openai] | Authenticates OpenAI ChatGPT / Codex subscriptions via OAuth 2.0 + PKCE and headless device-code login         |
| [`ox-plugin-compaction`][ox-plugin-compaction]   | Summarizes long conversations initially and incrementally during compaction                                    |
| [`ox-plugin-goal`][ox-plugin-goal]               | Runs configurable per-session goal loops and single-turn completeness gates over `Stop` hooks                  |
| [`ox-plugin-guard`][ox-plugin-guard]             | Evaluates declarative TOML file-edit policies, prompt checks, and subagent guard hooks                         |
| [`ox-plugin-mcp`][ox-plugin-mcp]                 | Bridges local stdio and remote Streamable HTTP MCP servers as tools, slash commands, and deferred tool indexes |
| [`ox-plugin-memory`][ox-plugin-memory]           | Persistent cross-harness memory from [`hakulab/agent-memory`][ox-plugin-memory]                                |
| [`ox-plugin-schedule`][ox-plugin-schedule]       | Provides `/schedule` and deferred model tools for one-shot timers, fixed intervals, and timezone-aware cron    |
| [`ox-plugin-stats`][ox-plugin-stats]             | Provides `/stats` with SQLite usage and cost reports plus a contextual TUI hint                                |
| [`ox-plugin-statusline`][ox-plugin-statusline]   | Renders styled TUI statuslines over a shared Unix-socket daemon or stdio                                       |
| [`ox-plugin-tools`][ox-plugin-tools]             | Provides `read`, `write`, `edit`, `glob`, `grep`, and `bash` tools with drift tracking and cancellation        |

## Installing and Locating Binaries

- **Nix (`packages.<system>.default`)**: Bundles all official plugins, including `ox-plugin-memory`, alongside `ox` (see [Nix]).
- **Homebrew and release tarballs**: Bundle the in-repo official plugins alongside `ox` (see [Getting Started]). Install [`agent-memory`][ox-plugin-memory] separately to enable `ox-plugin-memory`.

To build an in-repo plugin from source into `target/release/<binary>`, run:

```bash
cargo build --release -p <binary>
```

At runtime, `ox` looks for each official plugin binary beside the `ox` executable first, then on `PATH`.

## Auto-Enablement and Configuration

`ox` automatically enables core official plugins from a built-in allowlist when their binaries exist beside `ox` or on `PATH`. The TUI manages TUI plugins under their own configuration sections.

Config-gated plugins check [trusted][Project Trust] `<workdir>/.ox/` and `$XDG_CONFIG_HOME/ox/` for their config files, and also activate when their top-level table (`[guard]` / `[mcp]`) or inline `[[plugins]]` config is set:

| Name          | Binary                  | Host | Auto-enable policy                                                                        |
| ------------- | ----------------------- | ---- | ----------------------------------------------------------------------------------------- |
| `compaction`  | `ox-plugin-compaction`  | Core | Always enabled when installed                                                             |
| `memory`      | `ox-plugin-memory`      | Core | Always enabled when installed                                                             |
| `schedule`    | `ox-plugin-schedule`    | Core | Always enabled when installed                                                             |
| `stats`       | `ox-plugin-stats`       | Core | Always enabled when installed                                                             |
| `tools`       | `ox-plugin-tools`       | Core | Always enabled when installed                                                             |
| `auth-openai` | `ox-plugin-auth-openai` | Core | Enabled when any provider sets `auth_plugin = "auth-openai"` or `[[plugins]]` declares it |
| `goal`        | `ox-plugin-goal`        | Core | Enabled when `goal.toml` or inline `[[plugins]]` config is present                        |
| `guard`       | `ox-plugin-guard`       | Core | Enabled when `guard.toml`, `[guard]`, or inline `[[plugins]]` config is present           |
| `mcp`         | `ox-plugin-mcp`         | Core | Enabled when `mcp.toml` / `mcp.json`, `[mcp]`, or inline `[[plugins]]` config is present  |
| `statusline`  | `ox-plugin-statusline`  | TUI  | Launched by the TUI unless `[statusline].enabled = false` or `command` is set             |

When auto-enabled, `compaction`, `tools`, `goal`, `guard`, and `mcp` default to `timeout_ms = 0` so long-running completions, goal cooldowns, shell commands, and MCP requests are not cut off by the 30-second RPC default. `mcp` also defaults to `startup_timeout_ms = 0` so `ox-plugin-mcp`'s own per-server `startup_timeout_ms` governs server startup and error isolation. Missing official plugin binaries are skipped silently. Non-official binaries are never auto-discovered.

To opt out of a core official plugin, set `enabled = false` under `[[plugins]]` (no `command` needed):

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
[Compaction]: ../core/compaction.md
[Configuration]: ../core/configuration.md
[Getting Started]: ../../guides/getting-started.md
[Hooks]: ../extensions/hooks.md
[Nix]: ../../guides/nix.md
[ox-plugin-auth-openai]: ../../../plugins/ox-plugin-auth-openai/README.md
[ox-plugin-compaction]: ../../../plugins/ox-plugin-compaction/README.md
[ox-plugin-goal]: ../../../plugins/ox-plugin-goal/README.md
[ox-plugin-guard]: ../../../plugins/ox-plugin-guard/README.md
[ox-plugin-mcp]: ../../../plugins/ox-plugin-mcp/README.md
[ox-plugin-memory]: https://github.com/hakulab/agent-memory
[ox-plugin-schedule]: ../../../plugins/ox-plugin-schedule/README.md
[ox-plugin-stats]: ../../../plugins/ox-plugin-stats/README.md
[ox-plugin-statusline]: ../../../plugins/ox-plugin-statusline/README.md
[ox-plugin-tools]: ../../../plugins/ox-plugin-tools/README.md
[Plugin Protocol]: protocol.md
[Project Trust]: ../core/trust.md
[Statusline]: ../tui/statusline.md
