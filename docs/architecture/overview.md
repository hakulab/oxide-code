# Architecture Overview

`oxide-code` (`ox`) is a minimal Rust core agent harness designed around process-isolated external extensions. The core owns the session loop, wire adapters, built-in filesystem / shell tools, and terminal UI. Extensions such as MCP bridges, hooks, and custom tools run out of process.

## Workspace Layout

| Path                    | Role                                                                                                              |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `crates/ox-core`        | Frontend-agnostic core library: message types, provider configuration, wire adapters, tools, and extension hosts. |
| `crates/ox-tui`         | Terminal UI crate built on `ox-core`.                                                                             |
| `crates/ox`             | Binary crate (`ox`): CLI parsing and runtime bootstrap.                                                           |
| `plugins/ox-plugin-mcp` | Standalone MCP bridge plugin communicating with `ox-core` over stdio JSON-RPC.                                    |

## Dependency Boundaries

```text
crates/ox ──► crates/ox-tui ──► crates/ox-core
     └────────────────────────► crates/ox-core

plugins/ox-plugin-mcp  (standalone binary, communicates with ox-core over stdio JSON-RPC)
```

- `ox` is the only crate that parses CLI flags and bootstraps the runtime.
- `ox-tui` depends on `ox-core` for domain types, events, and commands. It does not perform direct network I/O or CLI parsing.
- `ox-core` never depends on `ox-tui` or `ox`.
- External plugins under `plugins/` are separate executables with no Rust crate dependency on `ox-core` internals.
