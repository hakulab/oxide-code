---
title: Harness Comparison & Migration
description: Evidence-based comparison of oxide-code against Claude Code, Codex, Pi / OMP, OpenCode, and DSH, with migration guides.
sidebar:
  order: 1
---

`oxide-code` (`ox`) separates daily-driver ergonomics from a minimal Rust core by projecting instructions, skills, profiles, and hooks onto a small set of orthogonal primitives and delegating domain features to out-of-process JSON-RPC plugins (see [Architectural Principles]). This guide compares `ox` against Claude Code, Codex CLI, Pi / OMP (with OMO context where relevant), OpenCode, and DeepSeek Harness (`DSH`) from end-user and plugin-developer perspectives, then links to focused migration guides.

External issue counts, runtime measurements, and ecosystem notes reflect primary community reports and benchmarks collected on 2026-12-11. All `ox` footprint numbers come from [Performance], and planned capabilities link directly to their tracking issues.

## At a Glance

| Dimension                     | `oxide-code` (`ox`)                                                                 | Claude Code                                              | Codex CLI                                   | Pi / OMP                             | OpenCode                                    | DSH                                          |
| ----------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------- | ------------------------------------------- | ------------------------------------ | ------------------------------------------- | -------------------------------------------- |
| Runtime & License             | Native Rust (MIT)                                                                   | Bundled Bun (proprietary)                                | Native monolith (Apache-2.0)                | Bun / TS (MIT)                       | Bun / TS (MIT)                              | Electron / V8 (open source, issues disabled) |
| Binary / Startup (2026-12-11) | `12.92 MiB`, `5.62 ms`, `13.72 MiB` idle RSS                                        | `393.29 MiB`, `13.99 ms`                                 | `406.84 MiB`, `11.18 ms`                    | `239.77 MiB`, `13.45 ms` (`omp`)     | Bundled Bun binary + DB                     | Electron desktop app                         |
| ACP & Headless                | Native `ox acp` + `ox run`                                                          | Headless `-p`, no native ACP                             | `codex exec` with `--output-schema`         | Headless CLI                         | Server + Web UI + CLI                       | Desktop GUI, no official TUI                 |
| Config Hygiene                | Read-only layered TOML, XDG-clean, follows symlinks                                 | Mutates `settings.json`, `EROFS` on symlinks             | Mutates `config.toml` with trust state      | Mutable JS / JSON config             | JSON config + `node_modules` in `~/.config` | Mutable workspace config                     |
| Extension Boundary            | Out-of-process `ox-protocol` v1 stdio NDJSON-RPC 2.0                                | Hooks + in-process JS mods + MCP                         | Declarative plugin bundles + hooks + MCP    | In-process TS / `jiti` extensions    | In-process Bun / Effect-TS plugins          | In-process Cordis plugins                    |
| Skill / Prompt Control        | Layered `AGENTS.md`, deterministic `on_files` / `on_tools` `SKILL.md`, deferred MCP | `CLAUDE.md`, heuristic skill triggers, eager MCP schemas | `AGENTS.md`, skills, compaction drops rules | Ultra-lean prompt, `/tree` branching | `AGENTS.md`, per-turn prompt re-globbing    | 1-level skill scan, 110 KB catalog copy      |

## End-User Perspective

Community issue trackers across all surveyed harnesses surface the same recurring failure modes: multi-gigabyte memory leaks, mutable configuration that breaks Nix or Git dotfiles, silent hook or skill failures, and prompt-cache invalidation.

- **Runtime footprint and stability**: `ox` compiles to a stripped `12.92 MiB` Rust binary with `5.62 ms` median `--version` startup and `13.72 MiB` idle PTY RSS (measured on Apple M1 Pro, 2026-12-11). That avoids the multi-GB memory leaks reported in Bun and Electron harnesses (`claude-code#67433`, `oh-my-pi#19040`, `opencode#16697`, `dsh#7414`) and avoids standalone updater bloat (`codex#33256`) or runaway feedback log writes (`codex#28224`).
- **Reproducible, read-only configuration**: `ox` reads layered TOML from `$XDG_CONFIG_HOME/ox/` and `package_roots`, follows symlinks, and never writes runtime state into the configuration directory. Project trust lives separately in `$XDG_STATE_HOME/ox/trusted.toml`, so Nix, Home Manager, and read-only dotfile stores work without wrapper scripts (see [Nix]).
- **Deterministic instructions, skills, and MCP context**: Layered `AGENTS.md` files and `.ox/prompts/*.md` overrides feed a single `SystemPromptBuilder`. `SKILL.md` files support explicit `activation: always`, `on_demand` via `load_skill`, user-invoked `/<name>` slash commands, and deterministic `on_files` / `on_tools` matchers. `ox-plugin-mcp` defers tool schemas by default (`defer_tools = true`), keeping startup context lean until the model calls `load_tool_schemas`.
- **Provider and gateway control**: `[providers.<name>]` supports `google`, `openai`, and `anthropic` wires with `base_url`, `api_key_file`, `auth_command`, `extra_headers`, `extra_ca_certs`, and `no_proxy`. Subagents and profiles resolve models across providers on demand.
- **Compaction and session safety**: `ox` stores transcripts in SQLite with `/fork`, `/rewind`, and non-destructive `/compact` epochs. Compaction refreshes `Request.system` (`AGENTS.md`, memory, and `always` skills) from disk and reconstructs active on-demand skills deterministically.

### Honest Tradeoffs and Planned Work

`ox` keeps `ox-core` deliberately small and does not embed compatibility shims for other harnesses inside the core runtime. Evaluate these gaps before switching:

- **No built-in third-party compatibility shims**: Claude Code hooks / plugins and Pi / OMP extensions do not run inside `ox-core`. Optional out-of-process bridge plugins are tracked in [#1459][Issue 1459] and [#1460][Issue 1460], alongside broader migration tooling in [#1461][Issue 1461].
- **Planned security and workflow features**: OS-level process sandboxing ([#133][Issue 133]), an auto-mode permission classifier ([#999][Issue 999]), and ephemeral `/btw` forks plus persistent agent teams ([#1474][Issue 1474]) are tracked on the roadmap.
- **BYOK authentication**: `ox` authenticates to model providers via API keys, key files, or `auth_command` scripts, with no proprietary OAuth subscription login flows.
- **Terminal-first interface**: `ox` ships an interactive TUI, headless `ox run`, and `ox acp` for editor integration, with no web or desktop GUI.

## Plugin and Extension Author Perspective

In-process plugin architectures couple extensions to host internals, runtime loaders, and release cadence. Across surveyed harnesses, that coupling has caused host crashes when one plugin throws (`dsh#14959`), heavy breaking churn across minor upgrades (`opencode#48365`, 52 explicit `!:` breaking commits across 20 pre-release tags in DSH), loader fragility (`pi#7011`), and SQLite lock corruption (`oh-my-pi#15586`).

`ox` moves every extension surface across an out-of-process stdio newline-delimited JSON-RPC 2.0 (`NDJSON`) boundary defined by [`ox-protocol`][Plugin Protocol]:

- **Language-agnostic isolation**: Write plugins in Rust, Python, TypeScript, Go, or shell scripts. A plugin crash or panic terminates only its child process, and the host pipes plugin stderr into diagnostic logs (`$XDG_STATE_HOME/ox/logs/ox.log`) so diagnostics never corrupt the TUI.
- **Zero core crate coupling**: Official `ox-core` plugins under `plugins/` (`ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-stats`) implement the exact same `ox-protocol` v1 wire protocol as third-party plugins, while `ox-plugin-statusline` speaks the `ox-tui` `[statusline]` JSON-RPC / stdin contract without an `initialize` handshake, all with no Rust dependency on `ox-core`.
- **Single protocol across surfaces**: One executable can declare tools, slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, contextual hints, and ANSI SGR fullscreen views (see [Building Plugins] and [Plugin UI]).
- **Bounded execution and cancellation**: The host enforces per-request `timeout_ms`, sends `$/cancelRequest` on cancellation, and exposes re-entrant `host/*` callbacks (`host/log`, `host/ask_permission`, `host/invoke_tool`, `host/complete`, `host/emit_hint`).

## Quick Migration Checklist

1. **Install `ox` and official plugins**: Use Homebrew, prebuilt release archives, or `nix run github:hakulab/oxide-code` (see [Getting Started]).
2. **Configure providers and models**: Create `$XDG_CONFIG_HOME/ox/config.toml` with `[providers.<name>]`, `[models.<name>]`, and `default_model` (see [Configuration]).
3. **Reuse repository instructions and skills**: Keep `AGENTS.md` (or rename `CLAUDE.md` to `AGENTS.md`) and place `SKILL.md` directories under `.agents/skills/`, `.ox/skills/`, or `$XDG_CONFIG_HOME/ox/skills/`.
4. **Port profiles, hooks, and MCP servers**: Move custom agent definitions to `profiles/<name>.md`, move shell hooks to `[[hooks]]` (and LLM policy hooks to `guard.toml`), and copy `mcp.json` or write `mcp.toml` under `$XDG_CONFIG_HOME/ox/` or `.ox/`.
5. **Trust your workspace and verify**: Run `ox --trust` for a one-shot test or approve the workspace prompt to record it in `$XDG_STATE_HOME/ox/trusted.toml` (see [Project Trust]).

## Harness-Specific Migration Guides

- [Migrating from Claude Code] — `CLAUDE.md`, rules, skills, hooks, `.mcp.json`, and subagents
- [Migrating from Codex] — read-only `config.toml`, profiles, compaction, and out-of-process extensions
- [Migrating from Pi / OMP] — prompt overrides, `package_roots`, session branching, and isolated plugins
- [Migrating from OpenCode] — XDG-clean TOML config, read-only profiles, MCP deferral, and OMO guardrails
- [Migrating from DeepSeek Harness (DSH)] — native TUI, OpenAI-compatible relays, and decoupled plugins

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Configuration]: ../../reference/core/configuration.md
[Getting Started]: ../getting-started.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 999]: https://github.com/hakulab/oxide-code/issues/999
[Issue 1459]: https://github.com/hakulab/oxide-code/issues/1459
[Issue 1460]: https://github.com/hakulab/oxide-code/issues/1460
[Issue 1461]: https://github.com/hakulab/oxide-code/issues/1461
[Issue 1474]: https://github.com/hakulab/oxide-code/issues/1474
[Migrating from Claude Code]: from-claude-code.md
[Migrating from Codex]: from-codex.md
[Migrating from DeepSeek Harness (DSH)]: from-dsh.md
[Migrating from OpenCode]: from-opencode.md
[Migrating from Pi / OMP]: from-pi.md
[Nix]: ../nix.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Project Trust]: ../../reference/core/trust.md
