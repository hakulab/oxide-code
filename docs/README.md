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

### Core and CLI

| Document                                         | Topic                                                                  |
| ------------------------------------------------ | ---------------------------------------------------------------------- |
| [CLI](reference/core/cli.md)                     | Shipped subcommands, flags, and SQLite session storage                 |
| [Compaction](reference/core/compaction.md)       | Automatic and manual compaction, preservation, and session boundaries  |
| [Configuration](reference/core/configuration.md) | `config.toml` layering, `package_roots`, providers, and model bindings |
| [Models](reference/core/models.md)               | Data-driven model catalog TOML schema and tier profiles                |
| [Performance](reference/performance.md)          | Measured binary footprint, startup latency, RSS, and hot-path benches  |
| [Sessions](reference/core/sessions.md)           | SQLite session schema, `seq` invariants, and rewind semantics          |
| [Steering](reference/core/steering.md)           | Mid-stream steering channel, injection points, and persistence         |
| [System Prompt](reference/core/system-prompt.md) | Named system prompt sections and declarative Markdown overrides        |
| [Trust](reference/core/trust.md)                 | Project root trust store (`trusted.toml`) and extension gating         |

### TUI

| Document                                    | Topic                                                               |
| ------------------------------------------- | ------------------------------------------------------------------- |
| [Commands](reference/tui/commands.md)       | Built-in TUI slash commands and input triggers                      |
| [Keybindings](reference/tui/keybindings.md) | Default shortcuts, overlays, fullscreen modes, and `[keybindings]`  |
| [Statusline](reference/tui/statusline.md)   | Built-in statusline segments and external ANSI command protocol     |
| [Themes](reference/tui/themes.md)           | Built-in palettes and custom TOML theme file schema                 |
| [TUI](reference/tui/tui.md)                 | Declarative `[tui]` layout, input, chrome, glyphs, and preset files |

### Extensions and Protocols

| Document                                                     | Topic                                                                                                  |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ |
| [ACP](reference/extensions/acp.md)                           | `ox acp` stdio JSON-RPC 2.0 server methods and streaming updates                                       |
| [Hooks](reference/extensions/hooks.md)                       | Out-of-process command hooks, lifecycle events, and error policy                                       |
| [MCP Plugin](reference/extensions/mcp-plugin.md)             | `ox-plugin-mcp` stdio and Streamable HTTP MCP bridge configuration                                     |
| [Memory](reference/extensions/memory.md)                     | Per-project Markdown memory directory and prompt index injection                                       |
| [Official Plugins](reference/extensions/official-plugins.md) | Shipped `ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`, and `ox-plugin-statusline` plugins |
| [Plugin Protocol](reference/extensions/plugin-protocol.md)   | Stdio NDJSON-RPC 2.0 plugin host protocol and callbacks                                                |
| [Skills](reference/extensions/skills.md)                     | `SKILL.md` discovery roots, frontmatter schema, and `load_skill`                                       |
| [Subagents](reference/extensions/subagents.md)               | Unified `Agent` + `SpawnSpec` delegation and `invoke_subagent`                                         |

## Architecture

| Document                             | Topic                                            |
| ------------------------------------ | ------------------------------------------------ |
| [Overview](architecture/overview.md) | Workspace crate layout and dependency boundaries |

## Contributor

| Document                      | Topic                                                         |
| ----------------------------- | ------------------------------------------------------------- |
| [Conventions](conventions.md) | Repository-specific architecture, RFC, and verification rules |
| [Testing](testing.md)         | Offline test suites and opt-in live provider tests            |
