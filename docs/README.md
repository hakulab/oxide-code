# Documentation

Documentation for `oxide-code` (`ox`) is organized into three user-facing buckets plus contributor guides:

- **`guides/`**: Task-oriented tutorials and workflows for getting started and using `ox`.
- **`reference/`**: Exact specifications for CLI flags, configuration schemas, and extension protocols (added alongside the features that ship them).
- **`architecture/`**: Internal design, crate layout, and dependency boundaries.

## Guides

| Document                             | Topic                                                                   |
| ------------------------------------ | ----------------------------------------------------------------------- |
| [Getting Started][getting-started]   | Building `ox`, minimal configuration, and first runs                    |
| [Building Plugins][building-plugins] | Extending `ox` with out-of-process JSON-RPC 2.0 plugins in any language |
| [Nix][nix]                           | Running `ox` with Nix, overlay, and Home Manager                        |

## Reference

### Core Reference

| Document                       | Topic                                                                  |
| ------------------------------ | ---------------------------------------------------------------------- |
| [CLI][cli]                     | Shipped subcommands, flags, and SQLite session storage                 |
| [Configuration][configuration] | `config.toml` layering, `package_roots`, providers, and model bindings |
| [Models][models]               | Data-driven model catalog TOML schema and tier profiles                |
| [Sessions][sessions]           | SQLite session schema, `seq` invariants, and rewind semantics          |
| [Compaction][compaction]       | Automatic and manual compaction, preservation, and session boundaries  |
| [Steering][steering]           | Mid-stream steering channel, injection points, and persistence         |
| [System Prompt][system-prompt] | Named system prompt sections and declarative Markdown overrides        |
| [Trust][trust]                 | Project root trust store (`trusted.toml`) and extension gating         |
| [Performance][performance]     | Measured binary footprint, startup latency, RSS, and hot-path benches  |

### TUI Reference

| Document                   | Topic                                                               |
| -------------------------- | ------------------------------------------------------------------- |
| [TUI][tui]                 | Declarative `[tui]` layout, input, chrome, glyphs, and preset files |
| [Commands][commands]       | Built-in TUI slash commands and input triggers                      |
| [Keybindings][keybindings] | Default shortcuts, overlays, fullscreen modes, and `[keybindings]`  |
| [Themes][themes]           | Built-in palettes and custom TOML theme file schema                 |
| [Statusline][statusline]   | TUI statusline host contract, one-shot command mode, and schema     |

### Extensions

| Document                           | Topic                                                            |
| ---------------------------------- | ---------------------------------------------------------------- |
| [Plugin Protocol][plugin-protocol] | Stdio NDJSON-RPC 2.0 plugin host protocol and callbacks          |
| [Plugin UI][plugin-ui]             | Shared render context, ANSI statusline and views, and tool cards |
| [Hooks][hooks]                     | Out-of-process command hooks, lifecycle events, and error policy |
| [Skills][skills]                   | `SKILL.md` discovery roots, frontmatter schema, and `load_skill` |
| [Subagents][subagents]             | Unified `Agent` + `SpawnSpec` delegation and `invoke_subagent`   |
| [Memory][memory]                   | Per-project Markdown memory directory and prompt index injection |
| [ACP][acp]                         | `ox acp` stdio JSON-RPC 2.0 server methods and streaming updates |

### Official Plugins

| Document                                       | Topic                                                                  |
| ---------------------------------------------- | ---------------------------------------------------------------------- |
| [Official Plugins][official-plugins]           | Shipped official plugins, installation, and auto-enable rules          |
| [`ox-plugin-compaction`][ox-plugin-compaction] | `ox-plugin-compaction` summarization, file tracking, and prompt config |
| [`ox-plugin-mcp`][ox-plugin-mcp]               | `ox-plugin-mcp` stdio and Streamable HTTP MCP bridge configuration     |
| [`ox-plugin-stats`][ox-plugin-stats]           | `ox-plugin-stats` `/stats` command and read-only SQLite usage reports  |
| [`ox-plugin-statusline`][ox-plugin-statusline] | `ox-plugin-statusline` shared daemon, styles, segments, and CLI / RPC  |
| [`ox-plugin-tools`][ox-plugin-tools]           | `ox-plugin-tools` core `read`, `write`, `edit`, and `bash` tools       |

## Architecture

| Document             | Topic                                            |
| -------------------- | ------------------------------------------------ |
| [Overview][overview] | Workspace crate layout and dependency boundaries |

## Contributing

| Document                   | Topic                                                         |
| -------------------------- | ------------------------------------------------------------- |
| [Conventions][conventions] | Repository-specific architecture, RFC, and verification rules |
| [Testing][testing]         | Offline test suites and opt-in live provider tests            |

[acp]: reference/extensions/acp.md
[building-plugins]: guides/building-plugins.md
[cli]: reference/core/cli.md
[commands]: reference/tui/commands.md
[compaction]: reference/core/compaction.md
[configuration]: reference/core/configuration.md
[conventions]: conventions.md
[getting-started]: guides/getting-started.md
[hooks]: reference/extensions/hooks.md
[keybindings]: reference/tui/keybindings.md
[memory]: reference/extensions/memory.md
[models]: reference/core/models.md
[nix]: guides/nix.md
[official-plugins]: reference/plugins/index.md
[overview]: architecture/overview.md
[ox-plugin-compaction]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-compaction/README.md
[ox-plugin-mcp]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-mcp/README.md
[ox-plugin-stats]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-stats/README.md
[ox-plugin-statusline]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-statusline/README.md
[ox-plugin-tools]: https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-tools/README.md
[performance]: reference/core/performance.md
[plugin-protocol]: reference/extensions/plugin-protocol.md
[plugin-ui]: reference/extensions/plugin-ui.md
[sessions]: reference/core/sessions.md
[skills]: reference/extensions/skills.md
[statusline]: reference/tui/statusline.md
[steering]: reference/core/steering.md
[subagents]: reference/extensions/subagents.md
[system-prompt]: reference/core/system-prompt.md
[testing]: testing.md
[themes]: reference/tui/themes.md
[trust]: reference/core/trust.md
[tui]: reference/tui/tui.md
