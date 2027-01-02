---
title: Architecture Overview
description: Workspace layout, dependency boundaries, and out-of-process extension architecture of oxide-code.
sidebar:
  order: 1
---

`oxide-code` (`ox`) is a minimal Rust core agent harness built around process-isolated external extensions. The core owns the session loop, wire adapters, tool and extension hosts, [terminal UI][TUI], and [Agent Client Protocol (ACP)][ACP] frontend.

Domain capabilities run out of process as [plugins][Official Plugins]. See [Architectural Principles] for the design rationale behind the minimal core, orthogonal primitives, and one-way projections.

## Workspace Layout

| Path                     | Role                                                                                                                                                                                                                    |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/ox-sys`          | Leaf crate providing Unix OS primitives: environment helpers, filesystem helpers, process-group lifecycle management, OS sandboxing, Unix domain socket helpers, synchronization helpers, and XDG directory resolution. |
| `crates/ox-oauth`        | Leaf crate providing shared OAuth 2.0 / PKCE primitives, endpoint URL validation, loopback callback server, token refresh helpers, and file-locked JSON token store with no `ox-core` or `reqwest` dependency.          |
| `crates/ox-frontmatter`  | Leaf crate providing YAML 1.2 frontmatter parsing for Markdown documents with no `ox-core` or `ox-protocol` dependency.                                                                                                 |
| `crates/ox-jsonrpc`      | Protocol-agnostic leaf crate providing JSON-RPC 2.0 wire types and NDJSON async framing helpers.                                                                                                                        |
| `crates/ox-protocol`     | Wire DTO leaf crate providing shared plugin, tool display, and TUI plugin protocol types with no `ox-core`, `tokio`, or `ratatui` dependency.                                                                           |
| `crates/ox-core`         | Frontend-agnostic core library: message types, provider configuration, wire adapters, tool registry, and extension hosts.                                                                                               |
| `crates/ox-tui-ansi`     | Leaf crate rendering a `ratatui::buffer::Buffer` or widget to minimal-diff ANSI SGR lines.                                                                                                                              |
| `crates/ox-tui-svg`      | Leaf crate rendering a `ratatui::buffer::Buffer` to deterministic SVG snapshots with vector box-drawing.                                                                                                                |
| `crates/ox-tui`          | Terminal UI crate built on `ox-core`.                                                                                                                                                                                   |
| `crates/ox-tui-previews` | Internal tooling crate generating deterministic `ox-tui` SVG previews, animated demo frames, and SHA-256 parity tests.                                                                                                  |
| `crates/ox-acp`          | Agent Client Protocol (ACP) multi-client `SessionHost` and stdio server crate built on `ox-core`.                                                                                                                       |
| `crates/ox-daemon`       | Local Unix-socket session host daemon client (default `client` feature, no `ox-acp` dependency) and optional `server` feature built on `ox-acp`.                                                                        |
| `crates/ox`              | Binary crate (`ox`): CLI parsing and runtime bootstrap.                                                                                                                                                                 |
| `plugins/*`              | Official out-of-process plugins: stdio JSON-RPC core plugins and Unix-socket / stdio TUI plugins. See [Official Plugins].                                                                                               |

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
  ox --> ox_daemon["crates/ox-daemon"]
  ox --> ox_core["crates/ox-core"]
  ox_daemon -. "server feature" .-> ox_acp
  ox_daemon -. "server feature" .-> ox_core
  ox_tui -. "client feature" .-> ox_daemon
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
  ox_tui["crates/ox-tui"] -. "Unix socket / stdio<br/>JSON-RPC" .-> tui_plugins["plugins/* (TUI)"]

  subgraph leaves["Shared Leaf Crates"]
    direction LR
    ox_protocol["crates/ox-protocol"] --> ox_jsonrpc["crates/ox-jsonrpc"]
    ox_sys["crates/ox-sys"] --> ox_protocol
    ox_oauth["crates/ox-oauth"] --> ox_sys
    ox_frontmatter["crates/ox-frontmatter"]
    ox_tui_ansi["crates/ox-tui-ansi"]
  end

  core_plugins --> leaves
  tui_plugins --> leaves
  ox_core --> leaves
  ox_tui --> leaves
  ox_acp["crates/ox-acp"] --> leaves
  ox_daemon["crates/ox-daemon"] --> leaves
```

- [`ox`][ox] owns CLI parsing and runtime startup.
- [`ox-tui`][ox-tui] renders `ox-core` sessions and daemon-hosted sessions via `ox-daemon`'s `client` feature with zero `ox-acp` dependency, and communicates with TUI plugins over JSON-RPC. It leaves network requests to the core and CLI parsing to `ox`.
- [`ox-tui-previews`][ox-tui-previews] depends on the TUI for preview generation and stays outside the runtime dependency graph.
- [`ox-acp`][ox-acp] exposes `ox-core` sessions through a multi-client `SessionHost` and stdio JSON-RPC 2.0 wrapper without CLI parsing or terminal rendering.
- [`ox-daemon`][ox-daemon] provides the local Unix-socket daemon client (`client` feature, decoupled from `ox-acp`) and optional multi-client daemon server (`server` feature) with workspace plugin pooling.
- [`ox-core`][ox-core] runs sessions independently of the CLI and frontends.
- [`ox-sys`][ox-sys] provides Unix OS primitives without depending on `ox-core`.
- [`ox-oauth`][ox-oauth] provides shared OAuth 2.0 / PKCE helpers, endpoint URL validation, a loopback callback listener, and a file-locked JSON token store without depending on `ox-core` or `reqwest`.
- [`ox-frontmatter`][ox-frontmatter] parses YAML 1.2 frontmatter from Markdown documents without depending on `ox-core` or `ox-protocol`.
- [`ox-tui-ansi`][ox-tui-ansi] and [`ox-tui-svg`][ox-tui-svg] render Ratatui buffers independently of the rest of the workspace.
- [`ox-protocol`][ox-protocol] defines wire types independently of `ox-core`. The core passes tool `display` and plugin `view` payloads through as opaque JSON for frontends to decode and clamp. See [Plugin Protocol] and [Plugin UI].
- [`ox-jsonrpc`][ox-jsonrpc] handles JSON-RPC framing independently of the application protocols.
- [Official Plugins] run as separate executables without linking to `ox-core`.

[ACP]: ../reference/extensions/acp.md
[Architectural Principles]: principles.md
[Official Plugins]: ../reference/plugins/index.md
[ox]: ../../crates/ox/Cargo.toml
[ox-acp]: ../../crates/ox-acp/Cargo.toml
[ox-core]: ../../crates/ox-core/Cargo.toml
[ox-daemon]: ../../crates/ox-daemon/Cargo.toml
[ox-frontmatter]: ../../crates/ox-frontmatter/Cargo.toml
[ox-jsonrpc]: ../../crates/ox-jsonrpc/Cargo.toml
[ox-oauth]: ../../crates/ox-oauth/Cargo.toml
[ox-protocol]: ../../crates/ox-protocol/Cargo.toml
[ox-sys]: ../../crates/ox-sys/Cargo.toml
[ox-tui]: ../../crates/ox-tui/Cargo.toml
[ox-tui-ansi]: ../../crates/ox-tui-ansi/Cargo.toml
[ox-tui-previews]: ../../crates/ox-tui-previews/Cargo.toml
[ox-tui-svg]: ../../crates/ox-tui-svg/Cargo.toml
[Plugin Protocol]: ../reference/plugins/protocol.md
[Plugin UI]: ../reference/plugins/ui.md
[TUI]: ../reference/tui/tui.md
