<!-- markdownlint-disable MD033 -->

# <img src="docs/assets/icon.svg" alt="oxide-code icon" width="48" height="48" align="absmiddle" /> oxide-code

<!-- markdownlint-enable MD033 -->

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)][ci]
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)][codecov]
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)][license]
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

Minimal Rust core, radically customizable. Everything-as-a-plugin coding agent harness (`ox`) with direct control over models, gateways, configuration, and extensions.

> [!NOTE]
> `oxide-code` v0.2.0 is a clean-slate rewrite. The archived v0.1 codebase lives at [hakulattic/oxide-code-v0.1].

[![oxide-code terminal UI demo](docs/assets/demo/ox-demo.webp)][themes-previews]

## Highlights

- **Minimal Rust Core**

  - Small, TUI-free Rust core (`ox-core`) with local SQLite session persistence, zero telemetry, and a workspace trust gate (see [Architecture] and [Architectural Principles]).
  - Lightweight native footprint: ~14 MiB stripped binary, <10 ms median startup, ~14 MiB idle TUI memory, and ~0.17 ms frame draws (~1% of a 60 FPS budget) (see [Performance]).

- **Everything-as-a-Plugin**

  - Process-isolated stdio JSON-RPC 2.0 plugins in any language for tools, hooks, commands, compaction, prompt sections, hints, and attachment converters (see [Building Plugins]).
  - Core filesystem and shell tools (`ox-plugin-tools`), MCP servers (`ox-plugin-mcp`), compaction (`ox-plugin-compaction`), and external persistent memory (`ox-plugin-memory` from [`hakulab/agent-memory`][agent-memory]) ship out of process, keeping `ox-core` minimal (see [Official Plugins]).

- **Declarative, Reproducible Control**

  - Layered, read-only TOML configuration (`config.toml`, `config.d/*.toml`) and shareable `package_roots` for Git, Nix, and Home Manager setups (see [Configuration], [Package Roots], and [Nix]).
  - Permission hooks (`allow` / `deny` / `ask` via `PermissionRequest`), unified subagents with depth caps and narrowing tool allowlists, and deterministic matcher-triggered skills (see [Hooks], [Subagents], and [Skills]).

- **Provider-Agnostic Wires & Gateways**

  - Direct Anthropic, OpenAI, and Google Gemini streaming wires with custom gateways, headers, and external auth commands (see [Configuration]).
  - Objective built-in model catalog with user and project overrides alongside named profiles (see [Models]).

- **Composable, Themeable TUI**

  - Composable TOML themes ([Themes]), glyph and layout presets, custom keybindings, and session resume and branching ([TUI]).
  - Configurable out-of-process statusline (`ox-plugin-statusline`, see [Statusline]) and fullscreen plugin views.

- **Headless CLI & Native ACP**

  - Scriptable non-interactive `ox run` alongside interactive `ox chat` (see [CLI]).
  - Native Agent Client Protocol stdio server (`ox acp`, zero TUI dependency) for editor and IDE integration (see [ACP]).

## Installation

```bash
# Homebrew (macOS and Linux)
brew install hakulab/tap/oxide-code

# Nix
nix run github:hakulab/oxide-code
```

Prebuilt release tarballs (bundling `ox` and the official plugins) are published on [GitHub Releases]. See [Getting Started] for archive targets, Cargo source builds, minimal configuration, and first-run setup, or the [Nix guide] for overlays and Home Manager.

## Documentation

Browse the online documentation at [ox.hakula.xyz], or read locally in the repository: start with [Getting Started], read [Building Plugins] to extend `ox`, or browse the [documentation index] for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`][agents] is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula]. Licensed under the [MIT License][license].

[ACP]: docs/reference/extensions/acp.md
[agent-memory]: https://github.com/hakulab/agent-memory
[agents]: AGENTS.md
[Architectural Principles]: docs/architecture/principles.md
[Architecture]: docs/architecture/overview.md
[Building Plugins]: docs/guides/building-plugins.md
[ci]: https://github.com/hakulab/oxide-code/actions/workflows/ci.yml
[CLI]: docs/reference/core/cli.md
[codecov]: https://codecov.io/gh/hakulab/oxide-code
[Configuration]: docs/reference/core/configuration.md
[documentation index]: docs/README.md
[Getting Started]: docs/guides/getting-started.md
[GitHub Releases]: https://github.com/hakulab/oxide-code/releases
[Hakula]: https://hakula.xyz
[hakulattic/oxide-code-v0.1]: https://github.com/hakulattic/oxide-code-v0.1
[Hooks]: docs/reference/extensions/hooks.md
[license]: LICENSE
[Models]: docs/reference/core/models.md
[Nix]: docs/guides/nix.md
[Nix guide]: docs/guides/nix.md
[Official Plugins]: docs/reference/plugins/index.md
[ox.hakula.xyz]: https://ox.hakula.xyz
[Package Roots]: docs/reference/core/configuration.md#package-roots
[Performance]: docs/reference/core/performance.md
[Skills]: docs/reference/extensions/skills.md
[Statusline]: docs/reference/tui/statusline.md
[Subagents]: docs/reference/extensions/subagents.md
[Themes]: docs/reference/tui/themes.md
[themes-previews]: docs/reference/tui/themes.md#previews
[TUI]: docs/reference/tui/tui.md
