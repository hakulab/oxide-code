<!-- markdownlint-disable MD033 -->

# <img src="docs/assets/icon.svg" alt="oxide-code icon" width="48" height="48" align="absmiddle" /> oxide-code

<!-- markdownlint-enable MD033 -->

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal, extensible Rust coding agent harness (`ox`) built for experienced engineers who want direct control over models, gateways, configuration, and extensions in an open, customizable ecosystem.

> [!NOTE]
> `oxide-code` is under active v0.2 development. v0.1 is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1).

[![oxide-code terminal UI demo](docs/assets/demo/ox-demo.webp)](docs/reference/tui/themes.md#previews)

## Highlights

- **Minimal Rust core and language-agnostic extensions**

  - Small, TUI-free Rust core (`ox-core`) with 4 built-in tools, SQLite session persistence, zero telemetry, and a workspace trust gate.
  - Lightweight native footprint: 12.45 MiB stripped binary, 7.14 ms median `--version` startup, 12.03 MiB idle TUI RSS, and 171 µs full 120x40 frame draws on Apple M1 Pro (see [Performance](docs/reference/performance.md)).
  - Process-isolated stdio JSON-RPC 2.0 plugins in any language for tools, commands, compaction, hooks, prompt sections, hints, and attachment converters (see [Building Plugins](docs/guides/building-plugins.md)).
  - Out-of-process MCP (`ox-plugin-mcp`), keeping `ox-core` MCP-agnostic.

- **Customizable permission gate, subagents, and deterministic skills**

  - Minimal `allow` / `deny` / `ask` permission gate routed through `PermissionRequest` hooks, so users can customize or replace permission policies with their own handlers.
  - Unified subagent primitives with configurable depth caps and narrowing tool allowlists.
  - Always-active and matcher-triggered skills that load deterministically at session start or on matching tool calls without duplicate injection.

- **Open, reproducible configuration and package ecosystem**

  - Layered, read-only declarative TOML configuration across `config.toml`, `config.d/*.toml`, per-kind drop-in directories, and CLI overrides.
  - Shareable `package_roots` bundling themes, skills, hooks, plugins, and prompts for Nix and Home Manager setups.

- **Provider-agnostic multi-wire client and model catalog**

  - Direct Anthropic, OpenAI, and Google Gemini streaming wires with custom gateways, headers, and external credential commands.
  - Objective built-in model catalog with user and project overrides alongside named profiles.

- **Composable, declarative TUI**

  - Mix TOML color palettes with glyph and layout presets (`default`, `nerd`, `ascii`, `compact`).
  - Out-of-process statusline (`ox-plugin-statusline`) running as a shared Unix-socket daemon across concurrent TUI sessions with `pill`, `plain`, and `powerline` styles and custom command segments.

- **Native ACP and headless modes**

  - Native `ox acp` (Agent Client Protocol) server over stdio (`ox-acp`, with zero TUI dependency) for editor and IDE integrations.
  - Headless `ox run` alongside interactive `ox chat`.

## Installation

### Prebuilt Binaries

Download prebuilt archives for macOS Apple Silicon (`aarch64-apple-darwin`), Linux x86_64 (`x86_64-unknown-linux-gnu`), and Windows x86_64 (`x86_64-pc-windows-msvc`) from [GitHub Releases](https://github.com/hakulab/oxide-code/releases). Each archive bundles `ox` alongside the four official plugins (`ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`, `ox-plugin-statusline`), `LICENSE`, and `THIRD-PARTY-NOTICES`, with `.sha256` checksums and GitHub build provenance attestations (`gh attestation verify <archive> --repo hakulab/oxide-code`).

### Homebrew

Install on macOS or Linux via the Homebrew tap:

```bash
brew install hakulab/tap/oxide-code
```

### Nix and Home Manager

Run `ox` directly from the flake (binary cache hosted at `https://hakula.cachix.org`):

```bash
nix run github:hakulab/oxide-code
```

The flake exports `packages.<system>.default` (`ox` bundled with the official plugins), `packages.<system>.ox` (minimal core), `ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`, `ox-plugin-statusline`, `overlays.default`, and `homeManagerModules.default` (`programs.oxide-code` with `enable`, `package`, `defaultPlugins`, `plugins`, and `settings` options).

### Build from Source

Building from source requires Rust 1.96 or newer (matching `rust-version` in `Cargo.toml`):

```bash
git clone https://github.com/hakulab/oxide-code.git
cd oxide-code
cargo build --release --locked
```

Compiled binaries (`ox` and the four official plugins) are placed in `target/release/`.

## Documentation

Browse the online documentation at [ox.hakula.xyz](https://ox.hakula.xyz), or read locally in the repository: start with the [Getting Started guide](docs/guides/getting-started.md), read [Building Plugins](docs/guides/building-plugins.md) to extend `ox`, or browse the [documentation index](docs/README.md) for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
