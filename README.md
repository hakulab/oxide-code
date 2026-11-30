# oxide-code

[![CI](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml/badge.svg)](https://github.com/hakulab/oxide-code/actions/workflows/ci.yml)
[![Coverage](https://codecov.io/gh/hakulab/oxide-code/graph/badge.svg)](https://codecov.io/gh/hakulab/oxide-code)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![WakaTime coding time for oxide-code](https://wakatime.com/badge/user/f4a35a1f-0e29-4093-a647-e66aad164737/project/12cf90d4-91c9-44ab-b8a9-57954dba9812.svg)

A minimal Rust core AI coding agent harness (`ox`) with external extension protocols.

> [!NOTE]
> `oxide-code` is undergoing the v0.2 architecture reset (`0.2.0-alpha.1`, RFC #913). The previous v0.1 codebase is preserved on the `archive/v0.1` branch.

## Overview

oxide-code (`ox`) is a terminal-based coding agent built around a small, focused Rust core (`ox-core`, `ox-tui`, `ox`) and OS-isolated external extensions:

- **Multi-wire provider support**: Unified provider configuration supporting `google`, `openai`, and `anthropic` wire protocols, with `api_key`, `api_key_file`, or dynamic `auth_command` credentials, custom headers, extra CA certificates, and proxy exclusions.
- **Data-driven model catalog**: Configure models and map them to workload tiers (`default`, `flagship`, `standard`, `mini`, `prose`) without recompiling.
- **External extension protocols**: Extend the core without in-process runtimes using short-lived command hooks (`hookSpecificOutput` JSON + exit code `2`), long-lived stdio JSON-RPC plugins (such as `plugins/ox-plugin-mcp`), and declarative packages (skills and roles).
- **Terminal-first and scriptable**: Interactive `ratatui` terminal UI alongside headless `-p` execution for scripts and pipelines.

## Scope

- Keep the Rust core small, fast, and auditable: wire adapters, agent loop, built-in filesystem / shell tools, session persistence, and TUI.
- Push integrations (such as MCP bridges) out to external plugins over stdio JSON-RPC.
- Out of scope: in-process plugin runtimes (WASM, dynamic libraries, embedded scripting) and GUI / editor-specific extensions.

Planned work and design proposals are tracked in [GitHub issues](https://github.com/hakulab/oxide-code/issues).

## Usage

Configure a provider in your `ox` config (see [Configuration](docs/reference/configuration.md)) or export credentials, then launch:

```bash
ox
```

## Documentation

See the [documentation index](docs/README.md):

| Document                                               | Topic                                                                                 |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------- |
| [Architecture Overview](docs/architecture/overview.md) | Workspace crates and dependency boundaries                                            |
| [Plugins](docs/architecture/plugins.md)                | External extension protocols                                                          |
| [Configuration](docs/reference/configuration.md)       | `config.toml` schema (providers, model catalog, tiers, hooks, plugins, skills, roles) |
| [CLI](docs/reference/cli.md)                           | CLI flags, subcommands, and environment variables                                     |
| [Conventions](docs/conventions.md)                     | Repository-specific architecture, testing, RFC, and verification rules                |

## Development

[`AGENTS.md`](AGENTS.md) is the contributor entry point for both people and coding agents.

## License

Copyright (c) 2026 [Hakula](https://hakula.xyz). Licensed under the [MIT License](LICENSE).
