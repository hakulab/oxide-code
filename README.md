# oxide-code

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal, extensible Rust coding agent harness (`ox`) built for experienced engineers who want direct control over models, gateways, configuration, and extensions in an open, Vim / tmux-style ecosystem.

> [!NOTE]
> `oxide-code` is under active v0.2 development. The previous v0.1 codebase is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1).

## Highlights

- **Minimal core, language-agnostic plugins, and hooks**: Small Rust core (`ox-core`) with a multi-wire SSE client, 4 built-in tools, SQLite session persistence, a workspace trust gate, subprocess command hooks, and stdio JSON-RPC 2.0 plugins. MCP (`ox-plugin-mcp`) and external tools and slash commands run out of process, keeping `ox-core` MCP-agnostic.
- **Open Vim / tmux-style package ecosystem (`package_roots`)**: Read-only, layered declarative configuration (`config.toml`, `config.d/`, and per-kind directories) with `package_roots` that bundle themes, skills, hooks, plugins, and prompts into shareable, Nix / Home Manager-friendly packages.
- **Multi-wire native client and objective model catalog**: Direct Google, OpenAI, and Anthropic wires with custom gateways, external `auth_command` credentials, an objective `models.toml` catalog with local user / project overrides, user-defined `[profiles]`, and automatic `reasoning_effort` downward clamping.
- **Orthogonal subagents and minimal permission gate**: Unified `fresh` / `fork` context and `one_shot` / `persistent` lifecycle subagent primitives with depth caps and narrowing tool allowlists, paired with `allow` / `deny` / `ask` permissions routed through `PermissionRequest` hooks.
- **Native ACP and headless modes**: Zero-TUI-dependency `ox acp` (Agent Client Protocol) server over stdio alongside headless `ox run` and interactive `ox chat`.

## Documentation

Start with the [Getting Started guide](docs/guides/getting-started.md), or browse the [documentation index](docs/README.md) for architecture, references, and contributor conventions.

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
