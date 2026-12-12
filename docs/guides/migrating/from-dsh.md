---
title: Migrating from DeepSeek Harness (DSH)
description: Move from DeepSeek Harness (DSH) to oxide-code with native TUI ergonomics, relay configuration, and isolated plugin architecture comparisons.
sidebar:
  order: 6
---

This guide covers switching from DeepSeek Harness (`deepseek-ai/deepseek-harness`, `DSH`) to `oxide-code` (`ox`), focusing on native terminal stability, security boundaries, and plugin protocol stability.

## Why Switch

- **Native Rust TUI with no Electron / V8 heap ceiling**: `ox` ships an official terminal UI inside a compact stripped Rust binary with low idle memory usage (see [Performance]).

  - Avoids DSH's [V8 / Electron OOM crashes][dsh-7414], [missing official TUI][dsh-5496], and [leaked `ELECTRON_RUN_AS_NODE` environment variables][dsh-9599].

- **Process-isolated plugins**: Every `ox` plugin runs in its own child process over stdio newline-delimited JSON-RPC 2.0 (`NDJSON`).

  - Avoids DSH's failure mode where [a single throwing in-process Cordis plugin forces the host into a crash-restart loop][dsh-14959].
  - Routes plugin stderr to `$XDG_STATE_HOME/ox/logs/ox.log` without crashing the host or corrupting the terminal.

- **No unauthenticated loopback HTTP control port**: Local IPC stays private by default.

  - `ox-core` plugins communicate over private stdio pipes, `ox-tui` launches `ox-plugin-statusline` over a shared user-only Unix socket (`0o700` directory, `0o600` socket), and `ox-plugin-mcp --listen` is opt-in, avoiding DSH's [loopback HTTP auth-bypass vulnerability][ghsa-8m2g-8cgm-3vcp].

- **Compact skill discovery without per-turn catalog duplication**: `ox` injects a concise on-demand `- <name>: <description>` index and loads full `SKILL.md` bodies via `load_skill` or deterministic `on-files` / `on-tools` matchers.

  - Avoids DSH's [110 KB per-turn skill catalog duplication][dsh-14006].

- **Open issue tracking and MIT license**: `oxide-code` is MIT-licensed with public GitHub Issues and PRs.

## File and Concept Mapping

| DeepSeek Harness (DSH)   | `oxide-code` (`ox`)                                               | Notes                                                                                       |
| ------------------------ | ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| DeepSeek / OpenAI relays | `[providers.<name>]` (`wire = "openai"`)                          | Configure `base_url`, `api_key_file`, `auth_command`, `extra_headers`, and `extra_ca_certs` |
| Workspace instructions   | Layered `AGENTS.md` + `.ox/prompts/*.md`                          | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`               |
| Skills                   | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md`  | Progressive disclosure via `load_skill`, `/<name>`, and `on-files` / `on-tools`             |
| Lifecycle hooks          | `[[hooks]]` and [`ox-plugin-guard`][Guard Plugin]                 | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                    |
| MCP servers              | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin] | Supports stdio and Streamable HTTP with `defer_tools = true`                                |
| Cordis plugins           | `[[plugins]]` over `ox-protocol` v1                               | Standalone executables with zero dependency on `ox-core` internals                          |

## Step-by-Step Migration

### 1. Configure DeepSeek or an OpenAI-Compatible Relay

Add a provider and model entry in `$XDG_CONFIG_HOME/ox/config.toml` (see [Configuration]):

```toml
default_model = "deepseek"

[providers.deepseek]
wire = "openai"
base_url = "https://api.deepseek.com/v1"
api_key_file = "/path/to/deepseek.key"
timeout_ms = 60000

[models.deepseek]
provider = "deepseek"
model = "deepseek-reasoner"

[compaction]
auto_compact_pct = 70
reserve_tokens = 24576
```

### 2. Move Skills, Hooks, and MCP Servers

- **Skills**: Place each skill in `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` with YAML frontmatter (`name`, `description`, and optional `activation`, `on-files`, `on-tools`, and `user-invocable`). See [Skills].
- **Hooks**: Port shell lifecycle hooks to `[[hooks]]` entries in `config.toml` (or `hooks/<name>.toml`), and define LLM-evaluated `prompt` or `agent` rules in `guard.toml` (see [Command Hooks] and [Guard Plugin]).
- **MCP servers**: Configure MCP servers in `$XDG_CONFIG_HOME/ox/mcp.toml` or trusted `.ox/mcp.toml` (see [MCP Plugin]).

## For Plugin and Extension Authors

DSH's in-process Cordis architecture exposes internal monorepo packages directly to plugins, leading to frequent breaking changes across pre-release updates while [`SlotBoundary` swallows UI exceptions silently][dsh-14186].

`ox` isolates plugins behind [`ox-protocol`][Plugin Protocol]:

- **Narrow wire contract**: Plugins depend only on JSON-RPC 2.0 messages over stdio, with zero coupling to `ox-core` crates or monorepo build tooling.

- **Self-hosted official plugins**: Official plugins exercise the exact same external contracts as third-party code.

  - `ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, and `ox-plugin-stats` implement the same `ox-protocol` v1 wire protocol as third-party plugins.
  - `ox-plugin-statusline` speaks the `ox-tui` `[statusline]` JSON-RPC / stdin contract without an `initialize` handshake.

- **Explicit diagnostics and lifecycle**: Host logs capture plugin stderr, `timeout_ms` bounds hung calls, and `$/cancelRequest` plus `shutdown` provide clean teardown (see [Building Plugins]).

[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Configuration]: ../../reference/core/configuration.md
[dsh-14006]: https://github.com/deepseek-ai/deepseek-harness/discussions/14006
[dsh-14186]: https://github.com/deepseek-ai/deepseek-harness/discussions/14186
[dsh-14959]: https://github.com/deepseek-ai/deepseek-harness/discussions/14959
[dsh-5496]: https://github.com/deepseek-ai/deepseek-harness/discussions/5496
[dsh-7414]: https://github.com/deepseek-ai/deepseek-harness/discussions/7414
[dsh-9599]: https://github.com/deepseek-ai/deepseek-harness/discussions/9599
[ghsa-8m2g-8cgm-3vcp]: https://github.com/advisories/GHSA-8m2g-8cgm-3vcp
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Skills]: ../../reference/extensions/skills.md
