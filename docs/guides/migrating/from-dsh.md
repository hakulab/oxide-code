---
title: Migrating from DeepSeek Harness (DSH)
description: Move from DeepSeek Harness (DSH) to oxide-code with file mappings, agent-driven migration, and isolated plugin architecture comparisons.
sidebar:
  order: 6
---

This guide covers switching from [DeepSeek Harness] to `oxide-code` (`ox`), focusing on native terminal stability, configuration safety, security boundaries, and plugin protocol stability.

## Why Switch

- **Native Rust TUI with no 4 GB Electron / V8 heap ceiling**: `ox` ships an official terminal UI inside a compact stripped native binary with low idle memory usage (see [Performance]).

  - Avoids DSH's hard 4 GB Electron V8 OOM crashes ([heap exhaustion][dsh-13597], [long-session OOM][dsh-15208]), [session and boot bloat][dsh-15334], and [110 KB per-turn skill catalog duplication][dsh-14006].
  - An ACP-backed desktop GUI[^desktop-gui] is planned on top of the same `ox-core` runtime for users who want a graphical shell without Electron heap limits.

- **Isolated plugins and read-only configuration**: Every `ox` plugin runs in its own child process over stdio NDJSON-RPC 2.0, and configuration files stay strictly read-only TOML.

  - Avoids DSH's breaking plugin churn ([silent `prepareCall` breaks][dsh-4013], [desktop auto-update skew blocking startup][dsh-13748] and [triggering `DesktopHostFatalError`][dsh-13956], [broken `engines.dsh` compatibility gates][dsh-12213]), [one bad `cordis.patch.yml` row preventing boot][dsh-3473], [GUI write-back deleting custom providers][dsh-11074], and [strict session migration lockouts][dsh-6355].
  - Also avoids desktop-host changes disabling web-runtime support and breaking [community plugins][dsh-8028] and [filesystem skills][dsh-8649].

- **Private local IPC, clean workspace permissions, and lean token usage**: Local control paths stay private by default, and progressive skill disclosure plus deferred MCP keep input-token overhead low.

  - `ox-core` plugins communicate over private stdio pipes, `ox-tui` launches `ox-plugin-statusline` over a shared user-only Unix socket (`0o700` directory, `0o600` socket), and `ox-plugin-mcp --listen` is opt-in, avoiding DSH's [local control-plane auth-bypass vulnerability (CVE-2026-82533 / GHSA-8m2g-8cgm-3vcp)][ghsa-8m2g-8cgm-3vcp], [plaintext signing files in read-permissive workspaces][dsh-8678], [Windows ACL regressions breaking child Node, Electron, and `esbuild` processes][dsh-9641], and [heavy input-token burn][hn-49289293].
  - OS-level tool sandboxing[^sandbox] is planned outside the core loop (see [Architectural Principles]).

## File and Concept Mapping

Each DeepSeek Harness surface projects onto `ox`'s orthogonal primitives or out-of-process plugins (see [Architectural Principles]).

| DeepSeek Harness (DSH)   | `oxide-code` (`ox`)                                                                         | Notes                                                                                        |
| ------------------------ | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| DeepSeek / OpenAI relays | `[providers.<name>]` (`wire = "openai"`) ([Configuration], [Models])                        | Configure `base_url`, `api_key_file`, `auth_command`, `extra_headers`, and `extra_ca_certs`  |
| Workspace instructions   | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])                         | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`                |
| Skills                   | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                 | Progressive disclosure via `load_skill`, `/<name>`, and `on-files` / `on-tools`              |
| Lifecycle hooks          | `[[hooks]]` ([Command Hooks]) and [`ox-plugin-guard`][Guard Plugin]                         | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                     |
| MCP servers              | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin]                           | Supports stdio and Streamable HTTP with `defer_tools = true`                                 |
| Cordis plugins / UI      | `[[plugins]]` ([Plugin Protocol]), [Plugin UI], [`ox-plugin-statusline`][Statusline Plugin] | Standalone executables with zero dependency on `ox-core` internals                           |
| Sessions                 | SQLite sessions with `/rewind`, `/fork`, `/side`, `/btw` ([Sessions], [Commands])           | Transactional SQLite epochs with non-destructive branching and planned snapshots[^snapshots] |

## Migrate with an Agent Skill

You do not need to migrate from DeepSeek Harness by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run DSH (or `ox`) inside this repository, and invoke the project-scope skill `/migrate-from-dsh` (`.agents/skills/migrate-from-dsh/SKILL.md`).

The skill scans your local DSH configuration, provider relays, workspace instructions, skills, hooks, MCP definitions, and session storage, presents a concise migration plan for confirmation before writing any file, and migrates supported items on your behalf. Unsupported items (such as in-process Cordis plugins or desktop-only settings) are reported with tracking issues so you can re-run `/migrate-from-dsh` incrementally after future `ox` releases or local config changes without clobbering existing `ox` customizations.

## For Plugin and Extension Authors

DSH's in-process Cordis architecture exposes internal monorepo packages directly to plugins, leading to frequent breaking changes across pre-release updates while [`SlotBoundary` swallows UI exceptions silently][dsh-14186].

`ox` isolates plugins behind [`ox-protocol`][Plugin Protocol]:

- **Narrow wire contract**: Plugins depend only on JSON-RPC 2.0 messages over stdio, with zero coupling to `ox-core` crates or monorepo build tooling.

- **Self-hosted official plugins**: Official plugins exercise the exact same external contracts as third-party code.

  - `ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-memory`, and `ox-plugin-stats` implement the same `ox-protocol` v1 wire protocol as third-party plugins.
  - `ox-plugin-statusline` speaks the `ox-tui` `[statusline]` JSON-RPC / stdin contract without an `initialize` handshake.

- **Explicit diagnostics and lifecycle**: Host logs capture plugin stderr, host-side `timeout_ms` bounds hung calls, and `$/cancelRequest` plus `shutdown` provide clean teardown (see [Building Plugins]).

[^desktop-gui]: Planned ACP-backed desktop GUI frontend reusing `ox-core`, tracked in [#1174][Issue 1174].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[DeepSeek Harness]: https://github.com/deepseek-ai/deepseek-harness
[dsh-11074]: https://github.com/deepseek-ai/deepseek-harness/discussions/11074
[dsh-12213]: https://github.com/deepseek-ai/deepseek-harness/discussions/12213
[dsh-13597]: https://github.com/deepseek-ai/deepseek-harness/discussions/13597
[dsh-13748]: https://github.com/deepseek-ai/deepseek-harness/discussions/13748
[dsh-13956]: https://github.com/deepseek-ai/deepseek-harness/discussions/13956
[dsh-14006]: https://github.com/deepseek-ai/deepseek-harness/discussions/14006
[dsh-14186]: https://github.com/deepseek-ai/deepseek-harness/discussions/14186
[dsh-15208]: https://github.com/deepseek-ai/deepseek-harness/discussions/15208
[dsh-15334]: https://github.com/deepseek-ai/deepseek-harness/discussions/15334
[dsh-3473]: https://github.com/deepseek-ai/deepseek-harness/discussions/3473
[dsh-4013]: https://github.com/deepseek-ai/deepseek-harness/discussions/4013
[dsh-6355]: https://github.com/deepseek-ai/deepseek-harness/discussions/6355
[dsh-8028]: https://github.com/deepseek-ai/deepseek-harness/discussions/8028
[dsh-8649]: https://github.com/deepseek-ai/deepseek-harness/discussions/8649
[dsh-8678]: https://github.com/deepseek-ai/deepseek-harness/discussions/8678
[dsh-9641]: https://github.com/deepseek-ai/deepseek-harness/discussions/9641
[Getting Started]: ../getting-started.md
[ghsa-8m2g-8cgm-3vcp]: https://github.com/advisories/GHSA-8m2g-8cgm-3vcp
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-49289293]: https://news.ycombinator.com/item?id=49289293
[Issue 1174]: https://github.com/hakulab/oxide-code/issues/1174
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: ../../reference/core/models.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
