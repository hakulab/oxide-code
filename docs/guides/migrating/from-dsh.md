---
title: Migrating from DeepSeek Harness (DSH)
description: Move from DeepSeek Harness (DSH) to oxide-code with native TUI ergonomics, relay configuration, and isolated plugin architecture comparisons.
sidebar:
  order: 6
---

This guide covers switching from DeepSeek Harness (`deepseek-ai/deepseek-harness`, `DSH`) to `oxide-code` (`ox`), focusing on native terminal stability, security boundaries, and plugin protocol stability.

## Why Switch

- **Native Rust TUI with no Electron / V8 heap ceiling**: `ox` ships an official terminal UI inside a `12.92 MiB` stripped Rust binary (`5.62 ms` startup, `13.72 MiB` idle PTY RSS on 2026-12-11), avoiding DSH's 4 GB V8 / Electron OOM crashes (`dsh#7414`, `#14006`), missing official TUI (`dsh#5496`), and leaked `ELECTRON_RUN_AS_NODE` environment variables (`dsh#9599`).
- **Process-isolated plugins**: In DSH, a single throwing in-process Cordis plugin can force the entire Host into a crash-restart loop (`dsh#14959`). In `ox`, every plugin runs in its own child process over stdio newline-delimited JSON-RPC 2.0 (`NDJSON`), and plugin stderr goes to `$XDG_STATE_HOME/ox/logs/ox.log` without crashing the host or corrupting the terminal.
- **No unauthenticated loopback HTTP control port**: `ox-core` plugins communicate over private stdio pipes, `ox-tui` launches `ox-plugin-statusline` over a shared user-only Unix socket (`0o700` directory, `0o600` socket) by default, and `ox-plugin-mcp --listen` is opt-in, avoiding DSH's loopback HTTP auth-bypass exposure (`GHSA-8m2g-8cgm-3vcp` / `CVE-2026-82533`).
- **Compact skill discovery without per-turn catalog duplication**: `ox` injects a concise on-demand `- <name>: <description>` index and loads full `SKILL.md` bodies via `load_skill` or deterministic `on_files` / `on_tools` matchers, avoiding DSH's 110 KB per-turn skill catalog duplication (`dsh#14006`).
- **Open issue tracking and MIT license**: `oxide-code` is MIT-licensed with public GitHub Issues and PRs.

## Honest Tradeoffs

- **Terminal-first workflow**: DSH offers a desktop GUI, a per-request trace viewer, hot-reloadable in-process plugins, and domestic IM / intranet integrations. `ox` focuses on the terminal UI, headless `ox run`, and `ox acp` for editor clients.
- **CJK token estimation in compaction**: `ox` estimates message size at `chars / 4` tokens during compaction cut-point selection (see [Compaction]). For dense CJK conversations, lower `auto_compact_pct` or raise `reserve_tokens` under `[compaction]`. CJK-aware token estimation is tracked in [#1491][Issue 1491].
- **Plugin restart on upgrade**: Because plugins run as standalone executables, updating a plugin binary requires restarting the `ox` session to spawn the new process.

## File and Concept Mapping

| DeepSeek Harness (DSH)   | `oxide-code` (`ox`)                                               | Notes                                                                                       |
| ------------------------ | ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Workspace instructions   | Layered `AGENTS.md` + `.ox/prompts/*.md`                          | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`               |
| Skills                   | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md`  | Progressive disclosure via `load_skill`, `/<name>`, and `on_files` / `on_tools`             |
| Lifecycle hooks          | `[[hooks]]` and [`ox-plugin-guard`][Guard Plugin]                 | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                    |
| MCP servers              | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin] | Supports stdio and Streamable HTTP with `defer_tools = true`                                |
| DeepSeek / OpenAI relays | `[providers.<name>]` (`wire = "openai"`)                          | Configure `base_url`, `api_key_file`, `auth_command`, `extra_headers`, and `extra_ca_certs` |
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

Place each skill in `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` with YAML frontmatter (`name`, `description`, and optional `activation`, `on_files`, `on_tools`). Configure MCP servers in `$XDG_CONFIG_HOME/ox/mcp.toml` or trusted `.ox/mcp.toml` (see [Skills] and [MCP Plugin]).

## For Plugin Authors

DSH's in-process Cordis architecture exposes hundreds of internal monorepo packages directly to plugins. Across 20 pre-release tags surveyed on 2026-12-11, DSH accumulated 52 explicit `!:` breaking commits and 255 breaking items, forcing external authors to maintain dedicated upgrade skills while `SlotBoundary` swallowed UI exceptions silently (`dsh#14186`).

`ox` isolates plugins behind [`ox-protocol`][Plugin Protocol]:

- **Narrow wire contract**: Plugins depend only on JSON-RPC 2.0 messages over stdio, with zero coupling to `ox-core` crates or monorepo build tooling.
- **Self-hosted official plugins**: Official `ox-core` plugins (`ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-stats`) implement the exact same `ox-protocol` v1 wire protocol as third-party plugins, while `ox-plugin-statusline` speaks the `ox-tui` `[statusline]` JSON-RPC / stdin contract without an `initialize` handshake.
- **Explicit diagnostics and lifecycle**: Host logs capture plugin stderr, `timeout_ms` bounds hung calls, and `$/cancelRequest` plus `shutdown` provide clean teardown (see [Building Plugins]).

[Building Plugins]: ../building-plugins.md
[Compaction]: ../../reference/core/compaction.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Issue 1491]: https://github.com/hakulab/oxide-code/issues/1491
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Skills]: ../../reference/extensions/skills.md
