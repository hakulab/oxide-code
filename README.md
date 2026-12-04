# oxide-code

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal, extensible Rust coding agent harness (`ox`) built for experienced engineers who want direct control over models, gateways, configuration, and extensions in an open, customizable ecosystem.

> [!NOTE]
> `oxide-code` is under active v0.2 development. v0.1 is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1).

[![oxide-code terminal UI preview](docs/assets/themes/catppuccin-mocha.svg)](docs/reference/tui/themes.md#previews)

## Highlights

- **Interactive TUI built for daily workflows**

  - Customizable themes, rounded `pill` statusline, multi-chord keybindings (`Esc Esc`, `Ctrl+X Ctrl+E`), and multimodal attachments.
  - Built-in `/compact`, `/rewind`, `/copy`, `/export`, `/fork`, and `/stats` commands alongside mid-stream steering and inline `@file` / `$skill` triggers.

- **Minimal core and customizable extensions**

  - Small Rust core (`ox-core`) with a multi-wire SSE client, 4 built-in tools, SQLite session persistence, and a workspace trust gate.
  - Customizable subprocess command hooks, language-agnostic stdio JSON-RPC 2.0 plugins, and replaceable system prompt sections. See [Building Plugins](docs/guides/building-plugins.md) to extend tools, commands, compaction, hooks, prompts, and attachments.
  - Out-of-process MCP (`ox-plugin-mcp`), external tools, and slash commands, keeping `ox-core` MCP-agnostic.

- **Open, customizable package ecosystem**

  - Read-only, layered declarative configuration with user and project overrides.
  - Shareable `package_roots` bundling themes, skills, hooks, plugins, and prompts for Nix / Home Manager setups.

- **Customizable multi-wire client and model catalog**

  - Direct Google, OpenAI, and Anthropic wires with custom gateways, headers, and external credential commands.
  - Objective model catalog with user and project overrides alongside user-defined profiles.

- **Customizable subagents and permission gate**

  - Unified context and lifecycle subagent primitives with configurable depth caps and narrowing tool allowlists.
  - Minimal `allow` / `deny` / `ask` permission gate routed through `PermissionRequest` hooks, so users can customize or replace permission policies with their own handlers.

- **Native ACP and headless modes**

  - Zero-TUI-dependency `ox acp` (Agent Client Protocol) server over stdio for custom editor and IDE integrations.
  - Headless `ox run` alongside interactive `ox chat`.

## Documentation

Start with the [Getting Started guide](docs/guides/getting-started.md), read [Building Plugins](docs/guides/building-plugins.md) to extend `ox`, or browse the [documentation index](docs/README.md) for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
