<!-- markdownlint-disable MD033 -->

# <img src="docs/assets/icon.svg" alt="oxide-code icon" width="48" height="48" align="absmiddle" /> oxide-code

<!-- markdownlint-enable MD033 -->

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)][ci]
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)][codecov]
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)][license]
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal, extensible Rust coding agent harness (`ox`) built for experienced engineers who want direct control over models, gateways, configuration, and extensions in an open, customizable ecosystem.

> [!NOTE]
> `oxide-code` is under active v0.2 development. v0.1 is archived at [hakulattic/oxide-code-v0.1].

[![oxide-code terminal UI demo](docs/assets/demo/ox-demo.webp)][themes-previews]

## Highlights

- **Minimal Rust core and language-agnostic extensions**

  - Small, TUI-free Rust core (`ox-core`) with SQLite session persistence, zero telemetry, and a workspace trust gate. Core filesystem and shell tools ship in the auto-enabled `ox-plugin-tools` plugin.
  - Lightweight native footprint: ~13 MiB stripped binary, <10 ms median startup, ~14 MiB idle TUI RAM, and ~0.17 ms frame draws (~1% of a 60 FPS frame budget) (see [Performance]).
  - Process-isolated stdio JSON-RPC 2.0 plugins in any language for tools, commands, compaction, hooks, prompt sections, hints, and attachment converters (see [Building Plugins]).
  - Out-of-process MCP (`ox-plugin-mcp`), keeping `ox-core` MCP-agnostic.

- **Customizable permission gate, subagents, and deterministic skills**

  - Minimal `allow` / `deny` / `ask` permission gate routed through `PermissionRequest` hooks, so users can customize or replace permission policies with their own handlers.
  - Unified subagent primitives with configurable depth caps and narrowing tool allowlists.
  - Always-active and matcher-triggered skills that load deterministically at session start or on matching tool calls without duplicate injection.

- **Open, reproducible configuration and package ecosystem**

  - Layered, read-only declarative TOML configuration across `config.toml`, `config.d/*.toml`, per-kind drop-in directories, and CLI overrides.
  - Shareable `package_roots` bundling reusable declarative configuration and resources for Nix and Home Manager setups (see [Package Roots]).

- **Provider-agnostic multi-wire client and model catalog**

  - Direct Anthropic, OpenAI, and Google Gemini streaming wires with custom gateways, headers, and external credential commands.
  - Objective built-in model catalog with user and project overrides alongside named profiles.

- **Composable, declarative TUI**

  - Mix TOML color palettes ([Themes]) with composable glyph and layout presets ([TUI]).
  - Configurable out-of-process statusline (`ox-plugin-statusline`, see [Statusline]) with layout styles and custom command segments, alongside fullscreen plugin views such as `/stats`.

- **Native ACP and headless modes**

  - Native `ox acp` (Agent Client Protocol) server over stdio (`ox-acp`, with zero TUI dependency) for editor and IDE integrations.
  - Headless `ox run` alongside interactive `ox chat`.

## Installation

### Prebuilt Binaries

```bash
curl -fsSL https://github.com/hakulab/oxide-code/releases/latest/download/oxide-code-<target>.tar.gz | tar -xz
```

Replace `<target>` with `aarch64-apple-darwin` (macOS Apple Silicon) or `x86_64-unknown-linux-gnu` (Linux x86_64). Each archive on [GitHub Releases] bundles `ox` and the official plugins, with `.sha256` checksums and build attestations.

### Homebrew

```bash
brew install hakulab/tap/oxide-code
```

Available on macOS and Linux.

### Nix

```bash
nix run github:hakulab/oxide-code
```

See the [Nix guide] for flake outputs, overlays, and Home Manager.

### Build from Source

```bash
git clone https://github.com/hakulab/oxide-code.git
cd oxide-code
cargo build --release --locked
```

Requires Rust 1.96 or newer. Compiled binaries are written to `target/release/`.

## Documentation

Browse the online documentation at [ox.hakula.xyz], or read locally in the repository: start with the [Getting Started guide], read [Building Plugins] to extend `ox`, or browse the [documentation index] for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`][agents] is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula]. Licensed under the [MIT License][license].

[agents]: AGENTS.md
[Building Plugins]: docs/guides/building-plugins.md
[ci]: https://github.com/hakulab/oxide-code/actions/workflows/ci.yml
[codecov]: https://codecov.io/gh/hakulab/oxide-code
[documentation index]: docs/README.md
[Getting Started guide]: docs/guides/getting-started.md
[GitHub Releases]: https://github.com/hakulab/oxide-code/releases
[Hakula]: https://hakula.xyz
[hakulattic/oxide-code-v0.1]: https://github.com/hakulattic/oxide-code-v0.1
[license]: LICENSE
[Nix guide]: docs/guides/nix.md
[ox.hakula.xyz]: https://ox.hakula.xyz
[Package Roots]: docs/reference/core/configuration.md#package-roots
[Performance]: docs/reference/core/performance.md
[Statusline]: docs/reference/tui/statusline.md
[Themes]: docs/reference/tui/themes.md
[themes-previews]: docs/reference/tui/themes.md#previews
[TUI]: docs/reference/tui/tui.md
