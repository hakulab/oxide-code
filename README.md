# oxide-code

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal Rust coding agent harness (`ox`) with external plugins and multi-wire LLM providers.

> [!NOTE]
> `oxide-code` is under active v0.2 development. The previous v0.1 codebase is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1).

## Highlights

- **Minimal Rust core**: Single-binary core (`ox-core`, `ox-tui`, `ox`) with strict crate boundaries and no Node / JS runtime overhead.
- **Multi-wire and custom gateways**: Native Google, OpenAI Responses, and Anthropic wires with custom gateways, headers, CA certs, and external auth commands.
- **Out-of-process extensions**: Language-agnostic stdio JSON-RPC 2.0 plugins (`ox-plugin-mcp`) and subprocess command hooks with no crate dependency on `ox-core`.
- **Composable MCP in shell and scripts**: Call and pipe MCP tools directly from bash or Python via `ox mcp call` over a local Unix socket.
- **Extensible Elm / TEA TUI**: Pure `ratatui` interface with semantic themes, data-driven keymaps, pluggable commands, and inline `Overlay` primitives.
- **Declarative and local-first**: XDG config auto-discovery, Nix-friendly setup, and local SQLite session persistence.

## Documentation

Start with the [Getting Started guide](docs/guides/getting-started.md), or browse the [documentation index](docs/README.md) for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
