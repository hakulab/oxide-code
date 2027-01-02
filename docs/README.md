# Documentation

Documentation for `oxide-code` (`ox`) is organized into user-facing sections plus contributor guides:

- **`guides/`**: Task-oriented tutorials and workflows for getting started and using `ox`.
- **`reference/`**: Exact specifications for CLI flags, configuration schemas, and extension protocols.
- **`architecture/`**: Internal design, crate layout, and dependency boundaries.

## Guides

| Document                 | Topic                                                                   |
| ------------------------ | ----------------------------------------------------------------------- |
| [Getting Started]        | Installing `ox`, minimal configuration, and first runs                  |
| [Building Plugins]       | Extending `ox` with out-of-process JSON-RPC 2.0 plugins in any language |
| [Nix]                    | Running `ox` with Nix, overlay, and Home Manager                        |
| [Comparison & Migration] | Comparing `ox` with other harnesses and migrating configs and plugins   |

## Reference

### Core Reference

| Document        | Topic                                                                  |
| --------------- | ---------------------------------------------------------------------- |
| [Configuration] | `config.toml` layering, `package_roots`, providers, and model bindings |
| [CLI]           | Shipped subcommands, flags, and SQLite session storage                 |
| [Models]        | Data-driven model catalog TOML schema and tier profiles                |
| [System Prompt] | Named system prompt sections and declarative Markdown overrides        |
| [Sessions]      | SQLite conversation persistence, forking, rewind, and retention        |
| [Permissions]   | Unified tool permission gate, approval overlay, and sandbox invariants |
| [Trust]         | Project root trust store (`trusted.toml`) and extension gating         |
| [Compaction]    | Automatic and manual compaction, preservation, and session boundaries  |
| [Steering]      | Mid-stream steering channel, injection points, and persistence         |
| [Performance]   | Measured binary footprint, startup latency, RSS, and TUI frame budget  |
| [Daemon]        | Local session host daemon, routing, sockets, and plugin pooling        |

### TUI Reference

| Document      | Topic                                                               |
| ------------- | ------------------------------------------------------------------- |
| [TUI]         | Declarative `[tui]` layout, input, chrome, glyphs, and preset files |
| [Commands]    | Built-in TUI slash commands and input triggers                      |
| [Keybindings] | Default shortcuts, overlays, fullscreen modes, and `[keybindings]`  |
| [Themes]      | Built-in palettes and custom TOML theme file schema                 |
| [Statusline]  | TUI statusline host contract, one-shot command mode, and schema     |

### Extensions

| Document    | Topic                                                            |
| ----------- | ---------------------------------------------------------------- |
| [Hooks]     | Out-of-process command hooks, lifecycle events, and error policy |
| [Skills]    | `SKILL.md` discovery roots, frontmatter schema, and `load_skill` |
| [Subagents] | Subagent delegation, `invoke_subagent`, and unified profiles     |
| [ACP]       | `ox acp` stdio JSON-RPC 2.0 server methods and streaming updates |
| [Packages]  | Bundled resource packages, `package_roots`, and `package.toml`   |

### Plugins

| Document                                         | Topic                                                                                                |
| ------------------------------------------------ | ---------------------------------------------------------------------------------------------------- |
| [Official Plugins]                               | Shipped official plugins, installation, and auto-enable rules                                        |
| [Plugin Protocol]                                | Stdio NDJSON-RPC 2.0 plugin transport, lifecycle, and callbacks                                      |
| [Plugin Methods]                                 | Host-to-plugin capability request and response schemas                                               |
| [Plugin Callbacks]                               | Plugin-to-host `host/*` callback request and response schemas                                        |
| [Plugin UI]                                      | Shared render context, ANSI statusline and views, and tool cards                                     |
| [`ox-plugin-auth-openai`][ox-plugin-auth-openai] | OpenAI ChatGPT / Codex OAuth 2.0 + PKCE and headless device-code authentication                      |
| [`ox-plugin-catalog`][ox-plugin-catalog]         | Dynamic `models.dev` and `/v1/models` catalog sync and `/models` slash command                       |
| [`ox-plugin-compaction`][ox-plugin-compaction]   | Summarization, file tracking, and prompt config                                                      |
| [`ox-plugin-goal`][ox-plugin-goal]               | Per-session autonomous goal loops and single-turn completeness gates                                 |
| [`ox-plugin-guard`][ox-plugin-guard]             | Declarative TOML prompt and agent lifecycle hooks                                                    |
| [`ox-plugin-mcp`][ox-plugin-mcp]                 | Stdio and Streamable HTTP MCP bridge configuration                                                   |
| [`ox-plugin-memory`][ox-plugin-memory]           | External multi-harness persistent memory plugin (`hakulab/agent-memory`)                             |
| [`ox-plugin-schedule`][ox-plugin-schedule]       | One-shot timers, fixed intervals, timezone-aware cron, and deferred wake-up tools                    |
| [`ox-plugin-skills`][ox-plugin-skills]           | `SKILL.md` discovery, `load_skill`, `/skills`, inline `$skill` triggers, and compaction preservation |
| [`ox-plugin-stats`][ox-plugin-stats]             | Hook-based telemetry (`TurnEnd` / `PostToolUse` → `stats.db`) and `/stats` reports                   |
| [`ox-plugin-statusline`][ox-plugin-statusline]   | Shared daemon, styles, segments, and CLI / RPC                                                       |
| [`ox-plugin-tools`][ox-plugin-tools]             | Core `read`, `write`, `edit`, `glob`, `grep`, and `bash` tools                                       |

## Architecture

| Document          | Topic                                                                         |
| ----------------- | ----------------------------------------------------------------------------- |
| [Overview]        | Workspace crate layout and dependency boundaries                              |
| [Principles]      | Minimal core, orthogonal primitives, one-way projections, and plugin boundary |
| [TUI Layer Model] | Z-order rendering stack, above-input chrome invariants, and slot sizing       |

## Contributing

| Document      | Topic                                                               |
| ------------- | ------------------------------------------------------------------- |
| [Conventions] | Repository-specific architecture, boundary, and documentation rules |
| [Testing]     | Offline test suites, live provider tests, and Criterion baselines   |

[ACP]: reference/extensions/acp.md
[Building Plugins]: guides/building-plugins.md
[CLI]: reference/core/cli.md
[Commands]: reference/tui/commands.md
[Compaction]: reference/core/compaction.md
[Comparison & Migration]: guides/migrating/index.md
[Configuration]: reference/core/configuration.md
[Conventions]: conventions.md
[Daemon]: reference/core/daemon.md
[Getting Started]: guides/getting-started.md
[Hooks]: reference/extensions/hooks.md
[Keybindings]: reference/tui/keybindings.md
[Models]: reference/core/models.md
[Nix]: guides/nix.md
[Official Plugins]: reference/plugins/index.md
[Overview]: architecture/overview.md
[ox-plugin-auth-openai]: ../plugins/ox-plugin-auth-openai/README.md
[ox-plugin-catalog]: ../plugins/ox-plugin-catalog/README.md
[ox-plugin-compaction]: ../plugins/ox-plugin-compaction/README.md
[ox-plugin-goal]: ../plugins/ox-plugin-goal/README.md
[ox-plugin-guard]: ../plugins/ox-plugin-guard/README.md
[ox-plugin-mcp]: ../plugins/ox-plugin-mcp/README.md
[ox-plugin-memory]: https://github.com/hakulab/agent-memory
[ox-plugin-schedule]: ../plugins/ox-plugin-schedule/README.md
[ox-plugin-skills]: ../plugins/ox-plugin-skills/README.md
[ox-plugin-stats]: ../plugins/ox-plugin-stats/README.md
[ox-plugin-statusline]: ../plugins/ox-plugin-statusline/README.md
[ox-plugin-tools]: ../plugins/ox-plugin-tools/README.md
[Packages]: reference/extensions/packages.md
[Performance]: reference/core/performance.md
[Permissions]: reference/core/permissions.md
[Plugin Callbacks]: reference/plugins/callbacks.md
[Plugin Methods]: reference/plugins/methods.md
[Plugin Protocol]: reference/plugins/protocol.md
[Plugin UI]: reference/plugins/ui.md
[Principles]: architecture/principles.md
[Sessions]: reference/core/sessions.md
[Skills]: reference/extensions/skills.md
[Statusline]: reference/tui/statusline.md
[Steering]: reference/core/steering.md
[Subagents]: reference/extensions/subagents.md
[System Prompt]: reference/core/system-prompt.md
[Testing]: testing.md
[Themes]: reference/tui/themes.md
[Trust]: reference/core/trust.md
[TUI]: reference/tui/tui.md
[TUI Layer Model]: architecture/tui-layers.md
