# Documentation

Documentation for `oxide-code` (`ox`) is organized into three user-facing buckets plus contributor guides:

- **`guides/`**: Task-oriented tutorials and workflows for getting started and using `ox`.
- **`reference/`**: Exact specifications for CLI flags, configuration schemas, and extension protocols (added alongside the features that ship them).
- **`architecture/`**: Internal design, crate layout, and dependency boundaries.

## Guides

| Document                                       | Topic                                                                   |
| ---------------------------------------------- | ----------------------------------------------------------------------- |
| [Getting Started](guides/getting-started.md)   | Building `ox`, minimal configuration, and first runs                    |
| [Building Plugins](guides/building-plugins.md) | Extending `ox` with out-of-process JSON-RPC 2.0 plugins in any language |
| [Nix](guides/nix.md)                           | Running `ox` with Nix, overlay, and Home Manager                        |

## Reference

### Core Reference

| Document                                         | Topic                                                                  |
| ------------------------------------------------ | ---------------------------------------------------------------------- |
| [CLI](reference/core/cli.md)                     | Shipped subcommands, flags, and SQLite session storage                 |
| [Configuration](reference/core/configuration.md) | `config.toml` layering, `package_roots`, providers, and model bindings |
| [Models](reference/core/models.md)               | Data-driven model catalog TOML schema and tier profiles                |
| [Sessions](reference/core/sessions.md)           | SQLite session schema, `seq` invariants, and rewind semantics          |
| [Compaction](reference/core/compaction.md)       | Automatic and manual compaction, preservation, and session boundaries  |
| [Steering](reference/core/steering.md)           | Mid-stream steering channel, injection points, and persistence         |
| [System Prompt](reference/core/system-prompt.md) | Named system prompt sections and declarative Markdown overrides        |
| [Trust](reference/core/trust.md)                 | Project root trust store (`trusted.toml`) and extension gating         |
| [Performance](reference/core/performance.md)     | Measured binary footprint, startup latency, RSS, and hot-path benches  |

### TUI Reference

| Document                                    | Topic                                                               |
| ------------------------------------------- | ------------------------------------------------------------------- |
| [TUI](reference/tui/tui.md)                 | Declarative `[tui]` layout, input, chrome, glyphs, and preset files |
| [Commands](reference/tui/commands.md)       | Built-in TUI slash commands and input triggers                      |
| [Keybindings](reference/tui/keybindings.md) | Default shortcuts, overlays, fullscreen modes, and `[keybindings]`  |
| [Themes](reference/tui/themes.md)           | Built-in palettes and custom TOML theme file schema                 |
| [Statusline](reference/tui/statusline.md)   | TUI statusline host contract, one-shot command mode, and schema     |

### Extensions

| Document                                                   | Topic                                                            |
| ---------------------------------------------------------- | ---------------------------------------------------------------- |
| [Plugin Protocol](reference/extensions/plugin-protocol.md) | Stdio NDJSON-RPC 2.0 plugin host protocol and callbacks          |
| [Plugin UI](reference/extensions/plugin-ui.md)             | Shared render context, ANSI statusline and views, and tool cards |
| [Hooks](reference/extensions/hooks.md)                     | Out-of-process command hooks, lifecycle events, and error policy |
| [Skills](reference/extensions/skills.md)                   | `SKILL.md` discovery roots, frontmatter schema, and `load_skill` |
| [Subagents](reference/extensions/subagents.md)             | Unified `Agent` + `SpawnSpec` delegation and `invoke_subagent`   |
| [Memory](reference/extensions/memory.md)                   | Per-project Markdown memory directory and prompt index injection |
| [ACP](reference/extensions/acp.md)                         | `ox acp` stdio JSON-RPC 2.0 server methods and streaming updates |

### Official Plugins

| Document                                                                                                         | Topic                                                                  |
| ---------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| [Official Plugins](reference/plugins/index.md)                                                                   | Shipped official plugins, installation, and auto-enable rules          |
| [`ox-plugin-compaction`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-compaction/README.md) | `ox-plugin-compaction` summarization, file tracking, and prompt config |
| [`ox-plugin-mcp`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-mcp/README.md)               | `ox-plugin-mcp` stdio and Streamable HTTP MCP bridge configuration     |
| [`ox-plugin-stats`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-stats/README.md)           | `ox-plugin-stats` `/stats` command and read-only SQLite usage reports  |
| [`ox-plugin-statusline`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-statusline/README.md) | `ox-plugin-statusline` shared daemon, styles, segments, and CLI / RPC  |
| [`ox-plugin-tools`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-tools/README.md)           | `ox-plugin-tools` core `read`, `write`, `edit`, and `bash` tools       |

## Architecture

| Document                             | Topic                                            |
| ------------------------------------ | ------------------------------------------------ |
| [Overview](architecture/overview.md) | Workspace crate layout and dependency boundaries |

## Contributing

| Document                      | Topic                                                         |
| ----------------------------- | ------------------------------------------------------------- |
| [Conventions](conventions.md) | Repository-specific architecture, RFC, and verification rules |
| [Testing](testing.md)         | Offline test suites and opt-in live provider tests            |
