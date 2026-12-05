# oxide-code

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal, extensible Rust coding agent harness (`ox`) built for experienced engineers who want direct control over models, gateways, configuration, and extensions in an open, customizable ecosystem.

> [!NOTE]
> `oxide-code` is under active v0.2 development. v0.1 is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1).

[![oxide-code terminal UI demo](docs/assets/demo/ox-demo.webp)](docs/reference/tui/themes.md#previews)

## Highlights

- **Minimal Rust core with out-of-process JSON-RPC extensions**: Fast native binary (`ox`) built on a TUI-free Rust core library (`ox-core`). Tools, prompts, slash commands, compaction, hooks, and attachments extend via language-agnostic stdio JSON-RPC 2.0 plugins (see [Building Plugins](docs/guides/building-plugins.md)), out-of-process MCP (`ox-plugin-mcp`), and a native `ox acp` server.
- **Provider-agnostic wire layer**: Direct streaming across Anthropic, OpenAI, and Google Gemini wires with custom gateways, headers, and external credential commands, backed by layered TOML profiles and a workspace trust gate.
- **Composable, declarative TUI**: Mix TOML color palettes, glyph and layout presets (`default`, `nerd`, `ascii`, `compact`), and configurable statusline styles (`pill`, `plain`, `powerline`) with external command segments.
- **Local-first and reproducible**: SQLite-backed session persistence, zero telemetry, and shareable `package_roots` designed for Nix and Home Manager setups.

## Documentation

Browse the online documentation at [ox.hakula.xyz](https://ox.hakula.xyz), or read locally in the repository: start with the [Getting Started guide](docs/guides/getting-started.md), read [Building Plugins](docs/guides/building-plugins.md) to extend `ox`, or browse the [documentation index](docs/README.md) for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
