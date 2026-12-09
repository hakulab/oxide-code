---
title: Architecture Overview
description: Workspace layout, dependency boundaries, and out-of-process extension architecture of oxide-code.
---

`oxide-code` (`ox`) is a minimal Rust core agent harness designed around process-isolated external extensions. The core owns the session loop, wire adapters, built-in filesystem / shell tools, terminal UI, and Agent Client Protocol (ACP) frontend. Extensions such as MCP bridges, hooks, and custom tools run out of process.

## Workspace Layout

| Path                | Role                                                                                                                                                                   |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/ox-jsonrpc` | Protocol-agnostic leaf crate providing JSON-RPC 2.0 wire types and NDJSON async framing helpers.                                                                       |
| `crates/ox-core`    | Frontend-agnostic core library: message types, provider configuration, wire adapters, tools, and extension hosts.                                                      |
| `crates/ox-tui-svg` | Leaf crate rendering a `ratatui::buffer::Buffer` to deterministic SVG snapshots with vector box-drawing.                                                               |
| `crates/ox-tui`     | Terminal UI crate built on `ox-core`.                                                                                                                                  |
| `crates/ox-acp`     | Agent Client Protocol (ACP) stdio server crate built on `ox-core`.                                                                                                     |
| `crates/ox`         | Binary crate (`ox`): CLI parsing and runtime bootstrap.                                                                                                                |
| `plugins/*`         | Official out-of-process plugins: stdio JSON-RPC core plugins and Unix-socket / stdio TUI plugins. See [Official Plugins](../reference/extensions/official-plugins.md). |

## Dependency Boundaries

```mermaid
---
config:
  flowchart:
    wrappingWidth: 360
---
flowchart LR
  ox["crates/ox"] --> ox_tui["crates/ox-tui"] --> ox_core["crates/ox-core"]
  ox --> ox_acp["crates/ox-acp"] --> ox_core
  ox --> ox_core
  ox --> ox_jsonrpc
  ox_core --> ox_jsonrpc["crates/ox-jsonrpc"]
  ox_tui --> ox_jsonrpc
  ox_acp --> ox_jsonrpc
  ox_core -. "stdio JSON-RPC" .-> core_plugins["plugins/* (core plugins)"]
  core_plugins --> ox_jsonrpc
  ox_tui -. "Unix socket / stdio JSON-RPC" .-> tui_plugins["plugins/* (TUI plugins)"]
  tui_plugins --> ox_jsonrpc
  ox_tui -. "dev" .-> ox_tui_svg["crates/ox-tui-svg"]
```

- `ox` is the only crate that parses CLI flags and bootstraps the runtime.
- `ox-tui` depends on `ox-core` for domain types, events, and commands, and `ox-jsonrpc` to talk to out-of-process TUI plugins. It does not perform direct network I/O or CLI parsing.
- `ox-acp` depends on `ox-core` and `ox-jsonrpc` to expose sessions over stdio JSON-RPC 2.0. It does not perform CLI parsing or terminal rendering.
- `ox-core` never depends on `ox-tui`, `ox-acp`, or `ox`.
- `ox-jsonrpc` is a protocol-agnostic leaf crate with no dependency on `ox-core`, shared by `ox`, `ox-core`, `ox-tui`, `ox-acp`, and the plugins under `plugins/`.
- External plugins under `plugins/` are separate executables with no Rust crate dependency on `ox-core` internals.
