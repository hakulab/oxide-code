# Documentation

Documentation for `oxide-code` (`ox`) is organized into three user-facing buckets plus contributor guides:

- **`guides/`**: Task-oriented tutorials and workflows for getting started and using `ox`.
- **`reference/`**: Exact specifications for CLI flags, configuration schemas, and extension protocols (added alongside the features that ship them).
- **`architecture/`**: Internal design, crate layout, and dependency boundaries.

## Guides

| Document                                     | Topic                                                |
| -------------------------------------------- | ---------------------------------------------------- |
| [Getting Started](guides/getting-started.md) | Building `ox`, minimal configuration, and first runs |
| [Nix](guides/nix.md)                         | Running `ox` with Nix, overlay, and Home Manager     |

## Reference

### Core and CLI

| Document                                    | Topic                                                                  |
| ------------------------------------------- | ---------------------------------------------------------------------- |
| [CLI](reference/cli.md)                     | Shipped subcommands, flags, and SQLite session storage                 |
| [Configuration](reference/configuration.md) | `config.toml` layering, `package_roots`, providers, and model bindings |
| [Memory](reference/memory.md)               | Per-project Markdown memory directory and prompt index injection       |
| [Models](reference/models.md)               | Data-driven model catalog TOML schema and tier profiles                |
| [Sessions](reference/sessions.md)           | SQLite session schema, `seq` invariants, rewind, and steering          |
| [System Prompt](reference/system-prompt.md) | Named system prompt sections and declarative Markdown overrides        |
| [Trust](reference/trust.md)                 | Project root trust store (`trusted.toml`) and extension gating         |

### TUI

| Document                              | Topic                                                               |
| ------------------------------------- | ------------------------------------------------------------------- |
| [Commands](reference/commands.md)     | Built-in TUI slash commands and default keybindings                 |
| [Statusline](reference/statusline.md) | Built-in statusline segments and external ANSI command protocol     |
| [Themes](reference/themes.md)         | Built-in palettes and custom TOML theme file schema                 |
| [TUI](reference/tui.md)               | Declarative `[tui]` layout, input, chrome, glyphs, and preset files |

### Extensions and Protocols

| Document                                        | Topic                                                              |
| ----------------------------------------------- | ------------------------------------------------------------------ |
| [ACP](reference/acp.md)                         | `ox acp` stdio JSON-RPC 2.0 server methods and streaming updates   |
| [Hooks](reference/hooks.md)                     | Out-of-process command hooks, lifecycle events, and error policy   |
| [MCP Plugin](reference/mcp-plugin.md)           | `ox-plugin-mcp` stdio and Streamable HTTP MCP bridge configuration |
| [Plugin Protocol](reference/plugin-protocol.md) | Stdio NDJSON-RPC 2.0 plugin host protocol and callbacks            |
| [Skills](reference/skills.md)                   | `SKILL.md` discovery roots, frontmatter schema, and `load_skill`   |
| [Subagents](reference/subagents.md)             | Unified `Agent` + `SpawnSpec` delegation and `invoke_subagent`     |

## Architecture

| Document                             | Topic                                            |
| ------------------------------------ | ------------------------------------------------ |
| [Overview](architecture/overview.md) | Workspace crate layout and dependency boundaries |

## Contributor

| Document                      | Topic                                                         |
| ----------------------------- | ------------------------------------------------------------- |
| [Conventions](conventions.md) | Repository-specific architecture, RFC, and verification rules |
| [Testing](testing.md)         | Offline test suites and opt-in live provider tests            |
