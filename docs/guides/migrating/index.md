---
title: Harness Comparison & Migration
description: Comparison of oxide-code against Claude Code, Codex, Pi / OMP, OpenCode, and DSH, with migration guides.
sidebar:
  order: 1
---

`oxide-code` (`ox`) separates daily-driver ergonomics from a minimal Rust core by projecting instructions, skills, profiles, and hooks onto a small set of orthogonal primitives and delegating domain features to out-of-process JSON-RPC plugins (see [Architectural Principles]). This guide compares `ox` against Claude Code, Codex CLI, Pi / OMP (with OMO context where relevant), OpenCode, and DeepSeek Harness (`DSH`) from end-user and plugin-developer perspectives, then links to focused migration guides.

Measured footprint and hot-path benchmark numbers live in [Performance].

## At a Glance

| Dimension              | `oxide-code` (`ox`)                                                                 | Claude Code                                              | Codex CLI                                   | Pi / OMP                             | OpenCode                                    | DSH                                     |
| ---------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------- | ------------------------------------------- | ------------------------------------ | ------------------------------------------- | --------------------------------------- |
| Runtime & License      | Native Rust (MIT)                                                                   | Bundled Bun (proprietary)                                | Native monolith (Apache-2.0)                | Bun / TS (MIT)                       | Bun / TS (MIT)                              | Electron / V8 (open source)             |
| Footprint              | Compact native binary, low idle memory (see [Performance])                          | Large bundled Bun executable                             | Large native binary                         | Bundled Bun executable               | Bundled Bun binary + local DB               | Electron desktop app                    |
| ACP & Headless         | Native `ox acp` + `ox run`                                                          | Headless `-p`, no native ACP                             | `codex exec` with `--output-schema`         | Headless CLI                         | Server + Web UI + CLI                       | Desktop GUI, no official TUI            |
| Config Hygiene         | Read-only layered TOML, XDG-clean, follows symlinks                                 | Mutates `settings.json`, `EROFS` on symlinks             | Mutates `config.toml` with trust state      | Mutable JS / JSON config             | JSON config + `node_modules` in `~/.config` | Mutable workspace config                |
| Extension Boundary     | Out-of-process `ox-protocol` v1 stdio NDJSON-RPC 2.0                                | Hooks + in-process JS mods + MCP                         | Declarative plugin bundles + hooks + MCP    | In-process TS / `jiti` extensions    | In-process Bun / Effect-TS plugins          | In-process Cordis plugins               |
| Skill / Prompt Control | Layered `AGENTS.md`, deterministic `on-files` / `on-tools` `SKILL.md`, deferred MCP | `CLAUDE.md`, heuristic skill triggers, eager MCP schemas | `AGENTS.md`, skills, compaction drops rules | Ultra-lean prompt, `/tree` branching | `AGENTS.md`, per-turn prompt re-globbing    | 1-level skill scan, 110 KB catalog copy |

## End-User Perspective

Community issue trackers and discussions across surveyed harnesses surface the same recurring failure modes: multi-gigabyte memory leaks, mutable configuration that breaks Nix or Git dotfiles, silent hook or skill failures, and prompt-cache invalidation. `ox` addresses these directly:

- **Compact native footprint and stability**: `ox` compiles to a stripped native Rust binary with fast startup and low idle memory usage (see [Performance]).

  - Avoids the multi-GB memory leaks reported in Bun and Electron harnesses across [Claude Code][claude-code-67433], [OMP][oh-my-pi-19040], [OpenCode][opencode-16697], and [DSH][dsh-7414].
  - Avoids [unpruned updater directories][codex-33256] and [runaway feedback log writes][codex-28224] reported in Codex CLI.

- **Reproducible, read-only configuration**: `ox` reads layered TOML from `$XDG_CONFIG_HOME/ox/` and `package_roots`, follows symlinks, and never writes runtime state into the configuration directory.

  - Workspace trust approvals live separately in `$XDG_STATE_HOME/ox/trusted.toml` (see [Project Trust]).
  - Nix, Home Manager, and read-only dotfile stores work directly without wrapper scripts (see [Nix]).

- **Deterministic instructions, skills, and MCP context**: Layered `AGENTS.md` files and `.ox/prompts/*.md` overrides feed a single `SystemPromptBuilder`.

  - `SKILL.md` files support explicit `activation: always`, `on-demand` via `load_skill`, user-invoked `/<name>` slash commands, and deterministic `on-files` / `on-tools` matchers.
  - `ox-plugin-mcp` defers tool schemas by default (`defer_tools = true`), keeping startup context lean until the model calls `load_tool_schemas`.

- **Provider and gateway control**: `[providers.<name>]` supports `google`, `openai`, and `anthropic` wires with full enterprise transport options.

  - Configure `base_url`, `api_key_file`, `auth_command`, `extra_headers`, `extra_ca_certs`, and `no_proxy` per provider.
  - Subagents and profiles resolve models across providers on demand.

- **Compaction and interactive session workflows**: `ox` stores transcripts in SQLite with non-destructive history operations (see [Commands]).

  - Use `/btw` for ephemeral read-only side questions, `/side` for named side-chat branches, and `/fork` or `/rewind` to branch or roll back turns.
  - Non-destructive `/compact` epochs refresh `Request.system` (`AGENTS.md`, memory, and `always` skills) from disk and reconstruct active on-demand skills deterministically.

## Plugin and Extension Author Perspective

In-process plugin architectures couple extensions to host internals, runtime loaders, and release cadence. Across surveyed harnesses, that coupling has caused [host crash loops when one plugin throws][dsh-14959], [breaking API churn across upgrades][opencode-48365], [TypeScript loader fragility][pi-7011], and [SQLite lock corruption][oh-my-pi-15586].

`ox` moves every extension surface across an out-of-process stdio newline-delimited JSON-RPC 2.0 (`NDJSON`) boundary defined by [`ox-protocol`][Plugin Protocol]:

- **Language-agnostic isolation**: Write plugins in Rust, Python, TypeScript, Go, or shell scripts.

  - A plugin crash or panic terminates only its child process.
  - The host pipes plugin stderr into diagnostic logs (`$XDG_STATE_HOME/ox/logs/ox.log`) so diagnostics never corrupt the TUI.

- **Zero core crate coupling**: Official plugins under `plugins/` ship as standalone executables with no Rust dependency on `ox-core`.

  - `ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, and `ox-plugin-stats` implement the exact same `ox-protocol` v1 wire contract as third-party plugins.
  - `ox-plugin-statusline` speaks the `ox-tui` `[statusline]` JSON-RPC / stdin contract without an `initialize` handshake.

- **Single protocol across surfaces**: One executable can expose any combination of extension capabilities (see [Building Plugins] and [Plugin UI]).

  - Register tools, dynamic slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, contextual hints, and ANSI SGR fullscreen views over one wire protocol.

- **Bounded execution and cancellation**: The host manages timeouts, cancellation, and host callbacks uniformly.

  - Enforces per-request `timeout_ms` and sends `$/cancelRequest` on cancellation.
  - Exposes re-entrant `host/*` callbacks (`host/log`, `host/ask_permission`, `host/invoke_tool`, `host/complete`, `host/emit_hint`).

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
[claude-code-67433]: https://github.com/anthropics/claude-code/issues/67433
[codex-28224]: https://github.com/openai/codex/issues/28224
[codex-33256]: https://github.com/openai/codex/issues/33256
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[dsh-14959]: https://github.com/deepseek-ai/deepseek-harness/discussions/14959
[dsh-7414]: https://github.com/deepseek-ai/deepseek-harness/discussions/7414
[Getting Started]: ../getting-started.md
[Migrating from Claude Code]: from-claude-code.md
[Migrating from Codex]: from-codex.md
[Migrating from DeepSeek Harness (DSH)]: from-dsh.md
[Migrating from OpenCode]: from-opencode.md
[Migrating from Pi / OMP]: from-pi.md
[Nix]: ../nix.md
[oh-my-pi-15586]: https://github.com/can1357/oh-my-pi/issues/15586
[oh-my-pi-19040]: https://github.com/can1357/oh-my-pi/issues/19040
[opencode-16697]: https://github.com/anomalyco/opencode/issues/16697
[opencode-48365]: https://github.com/anomalyco/opencode/issues/48365
[Performance]: ../../reference/core/performance.md
[pi-7011]: https://github.com/earendil-works/pi/pull/7011
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Project Trust]: ../../reference/core/trust.md
