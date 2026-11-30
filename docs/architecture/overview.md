# Architecture Overview

oxide-code (`ox`) v0.2 is a minimal Rust core agent harness paired with external extension protocols. The core owns the session loop, wire adapters, built-in filesystem and shell tools, terminal UI, and process-isolated extension boundaries. Capabilities outside that core (such as MCP bridges, custom tools, and policy checks) live in external plugins, hooks, or declarative packages.

## Workspace Layout

| Crate / Path            | Role                                                                                                                                                                                                         |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `crates/ox-core`        | Core library: unified LLM wire adapters (`google`, `openai`, `anthropic`), data-driven model catalog, agent loop, built-in tools, session store, configuration loader, and hook / plugin / package runtimes. |
| `crates/ox-tui`         | Terminal UI library built on `ratatui`: streaming Markdown renderer, input editor, status line, modals, and theme system.                                                                                    |
| `crates/ox`             | Binary entry point: CLI parsing (`clap`), headless runner (`-p`), interactive TUI bootstrap, and top-level wiring.                                                                                           |
| `plugins/ox-plugin-mcp` | First-party reference plugin implementing the Model Context Protocol (MCP) bridge over the stdio JSON-RPC plugin protocol.                                                                                   |

## Dependency Boundaries

Dependencies flow strictly downward:

```text
crates/ox
  ├── crates/ox-tui
  │     └── crates/ox-core
  └── crates/ox-core

plugins/ox-plugin-mcp  (standalone binary, communicates with ox-core over stdio JSON-RPC)
```

- `ox-core` must never depend on `ox-tui`, `ox`, or any terminal rendering crate.
- `ox-tui` depends on `ox-core` for domain types, events, and commands. It does not perform direct network I/O or CLI parsing.
- `ox` wires `ox-core` and `ox-tui` together and owns process exit codes, signals, and stdio streams.
- External plugins (including `plugins/ox-plugin-mcp`) are separate executables with no Rust crate dependency on `ox-core` internals. They interact solely through the wire protocols in [Plugins](plugins.md).
