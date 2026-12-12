---
title: Architecture Overview
description: Workspace layout, dependency boundaries, and out-of-process extension architecture of oxide-code.
sidebar:
  order: 1
---

`oxide-code` (`ox`) is a minimal Rust core agent harness designed around process-isolated external extensions. The core owns the session loop, wire adapters, tool and extension hosts, terminal UI, and Agent Client Protocol (ACP) frontend. Filesystem / shell tools (`ox-plugin-tools`), guard hooks (`ox-plugin-guard`), MCP bridges, compaction, memory (`ox-plugin-memory`), stats, statusline, and custom tools run out of process as plugins.

## Workspace Layout

| Path                     | Role                                                                                                                                          |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/ox-sys`          | Leaf crate providing Unix OS primitives: filesystem helpers, process-group lifecycle management, and XDG directory resolution.                |
| `crates/ox-jsonrpc`      | Protocol-agnostic leaf crate providing JSON-RPC 2.0 wire types and NDJSON async framing helpers.                                              |
| `crates/ox-protocol`     | Wire DTO leaf crate providing shared plugin, tool display, and TUI plugin protocol types with no `ox-core`, `tokio`, or `ratatui` dependency. |
| `crates/ox-core`         | Frontend-agnostic core library: message types, provider configuration, wire adapters, tool registry, and extension hosts.                     |
| `crates/ox-tui-ansi`     | Leaf crate rendering a `ratatui::buffer::Buffer` or widget to minimal-diff ANSI SGR lines.                                                    |
| `crates/ox-tui-svg`      | Leaf crate rendering a `ratatui::buffer::Buffer` to deterministic SVG snapshots with vector box-drawing.                                      |
| `crates/ox-tui`          | Terminal UI crate built on `ox-core`.                                                                                                         |
| `crates/ox-tui-previews` | Internal tooling crate (`publish = false`) generating deterministic `ox-tui` SVG previews, animated demo frames, and SHA-256 parity tests.    |
| `crates/ox-acp`          | Agent Client Protocol (ACP) stdio server crate built on `ox-core`.                                                                            |
| `crates/ox`              | Binary crate (`ox`): CLI parsing and runtime bootstrap.                                                                                       |
| `plugins/*`              | Official out-of-process plugins: stdio JSON-RPC core plugins and Unix-socket / stdio TUI plugins. See [Official Plugins].                     |

## Dependency Boundaries

### Core and Frontends

```mermaid
---
config:
  flowchart:
    wrappingWidth: 360
---
flowchart TB
  ox["crates/ox"] --> ox_tui["crates/ox-tui"]
  ox --> ox_acp["crates/ox-acp"]
  ox --> ox_core["crates/ox-core"]
  ox_tui --> ox_core
  ox_acp --> ox_core

  ox_tui_previews["crates/ox-tui-previews"] --> ox_tui
  ox_tui_previews --> ox_tui_svg["crates/ox-tui-svg"]
  ox_tui -. "dev" .-> ox_tui_svg
```

### Official Plugins and Shared Leaf Crates

```mermaid
---
config:
  flowchart:
    wrappingWidth: 360
---
flowchart TB
  ox_core["crates/ox-core"] -. "stdio JSON-RPC" .-> core_plugins["plugins/* (core)"]
  ox_tui["crates/ox-tui"] -. "Unix socket / stdio JSON-RPC" .-> tui_plugins["plugins/* (TUI)"]

  subgraph leaves["Shared Leaf Crates (zero ox-core dependency)"]
    direction LR
    ox_protocol["crates/ox-protocol"] --> ox_jsonrpc["crates/ox-jsonrpc"]
    ox_sys["crates/ox-sys"]
    ox_tui_ansi["crates/ox-tui-ansi"]
  end

  core_plugins --> leaves
  tui_plugins --> leaves
  ox_core --> leaves
  ox_tui --> leaves
```

- `ox` is the only crate that parses CLI flags and bootstraps the runtime.
- `ox-tui` depends on `ox-core` for domain types, events, and commands, and `ox-jsonrpc` to talk to out-of-process TUI plugins. It does not perform direct network I/O or CLI parsing.
- `ox-tui-previews` is an internal preview-generator crate depending on `ox-tui`, `ox-tui-svg`, `ox-core`, `ox-protocol`, `ox-jsonrpc`, and `ox-plugin-stats`. Neither `ox` nor `ox-tui` depends on it.
- `ox-acp` depends on `ox-core` and `ox-jsonrpc` to expose sessions over stdio JSON-RPC 2.0. It does not perform CLI parsing or terminal rendering.
- `ox-core` never depends on `ox-tui`, `ox-acp`, or `ox`.
- `ox-sys` is a leaf crate for Unix OS primitives (`fs`, `process`, `xdg`) with no dependency on `ox-core`, shared by `ox`, `ox-core`, `ox-tui`, and plugins under `plugins/`.
- `ox-tui-ansi` is a zero-`ox`-dependency leaf crate rendering Ratatui buffers and widgets to minimal-diff ANSI SGR lines.
- `ox-protocol` is a wire-only leaf crate depending only on `ox-jsonrpc`, `serde`, and `serde_json`, shared by `ox-core`, `ox-tui`, `ox-tui-previews`, and the plugins under `plugins/`. `ox-core` passes tool `display` and plugin `view` payloads through as opaque `Option<serde_json::Value>` and lets frontends decode and clamp them.
- `ox-jsonrpc` is a protocol-agnostic leaf crate with no dependency on `ox-core`, shared by `ox`, `ox-protocol`, `ox-core`, `ox-tui`, `ox-acp`, and the plugins under `plugins/`.
- External plugins under `plugins/` are separate executables with no Rust crate dependency on `ox-core` internals.

[Official Plugins]: ../reference/plugins/index.md
