---
title: Harness Comparison & Migration
description: High-level comparison of oxide-code against Claude Code, Codex, Pi / OMP, OpenCode, and DSH, with agent-driven migration guides.
sidebar:
  order: 1
---

`oxide-code` (`ox`) pairs a minimal Rust core with out-of-process JSON-RPC plugins so daily-driver ergonomics stay predictable without runtime or prompt bloat (see [Architectural Principles] and [Performance]). Use this page for the high-level comparison and migration entry points, then open your harness's guide for specific pain points and mappings.

## At a Glance

| Harness             | Runtime                       | Surfaces                 | Config                               | Extensions                         | Prompts & Skills                                         |
| ------------------- | ----------------------------- | ------------------------ | ------------------------------------ | ---------------------------------- | -------------------------------------------------------- |
| `oxide-code` (`ox`) | Native Rust                   | TUI, `ox run`, `ox acp`  | Read-only TOML, XDG, symlinks        | Out-of-process stdio JSON-RPC 2.0  | Layered `AGENTS.md`, matcher `SKILL.md`, deferred MCP    |
| [Claude Code]       | Bundled Bun (closed-source)   | TUI, `-p`, no native ACP | Mutable `~/.claude.json`, `EROFS`    | Hooks, in-process JS mods, MCP     | `CLAUDE.md`, heuristic skill triggers, eager MCP schemas |
| [Codex CLI]         | Native monolith + daemon      | TUI, `codex exec`        | Mutates `config.toml` with trust     | Plugin bundles, hooks, MCP         | `AGENTS.md`, skills, 32 KiB truncation                   |
| [Pi] / [OMP]        | Bun / TypeScript              | TUI, headless CLI        | Mutable JS / JSON                    | In-process TS / `jiti` extensions  | Lean Pi prompt vs ~40K OMP prompt                        |
| [OpenCode]          | Bun / TypeScript              | Server, Web UI, CLI      | JSON + `node_modules` in `~/.config` | In-process Bun / Effect-TS plugins | `AGENTS.md`, heavy [OMO] orchestration layer             |
| [DSH]               | Electron / V8 (4 GB heap cap) | Desktop GUI, no TUI      | Mutable YAML / GUI write-back        | In-process Cordis plugins          | 1-level skill scan, 110 KB catalog copy                  |

## End-User Perspective

- **Native binary with predictable resources**: Compiles to a stripped Rust binary with low idle memory and no background updater daemon (see [Performance]).
- **Read-only, symlink-safe configuration**: Reads layered TOML from `$XDG_CONFIG_HOME/ox/` and `package_roots`, keeps workspace trust in `$XDG_STATE_HOME/ox/trusted.toml`, never writes plaintext shell approvals into project config, supports corporate TLS (`extra_ca_certs`, `no_proxy`), and works cleanly with Nix and Git dotfiles (see [Configuration], [Project Trust], [Nix]).
- **Deterministic prompts, skills, and MCP context**: Assembles `AGENTS.md` and `.ox/prompts/*.md` into named system prompt sections, loads `SKILL.md` via explicit matchers or `load_skill`, and defers MCP tool schemas by default (see [Skills], [MCP Plugin]).
- **Non-destructive session workflows**: Persists transcripts in transactional SQLite with `/rewind`, `/fork`, `/side`, `/btw`, and `/compact` epochs that refresh instructions from disk, with pre-edit file snapshots[^snapshots], OS-level tool sandboxing[^sandbox], and an ACP-backed desktop GUI[^desktop-gui] planned (see [Commands], [Sessions]).

## Plugin and Extension Author Perspective

AI models and agent workflows evolve quickly, so `ox` keeps its core minimal and runs every higher-level capability as an external plugin over the [plugin protocol][Plugin Protocol] v1 (stdio newline-delimited JSON-RPC 2.0). Teams can customize or replace any layer without inheriting monolithic legacy weight from tightly coupled harnesses like Claude Code and Codex:

- **Full replaceability**: Swap any capability from a single tool (`edit`) to persistent memory (`ox-plugin-memory`) or compaction (`ox-plugin-compaction`), including replacing official plugins with third-party implementations.
- **Process isolation in any language**: Write plugins in Rust, Python, TypeScript, Go, or shell scripts. A plugin crash terminates only its child process, and stderr logs cleanly to `$XDG_STATE_HOME/ox/logs/ox.log`.
- **Same contract for official and third-party plugins**: [Official plugins][Official Plugins] ship as standalone executables using the same wire protocol as third-party code (see [Building Plugins]).
- **Single protocol across surfaces**: One executable can register tools, slash commands, lifecycle hooks, prompt sections, compaction handlers, and fullscreen ANSI SGR views under host-enforced `timeout_ms` and `$/cancelRequest` (see [Plugin UI]).

## Migrate with an Agent Skill

You do not need to migrate configs, skills, hooks, or sessions by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run your existing harness or `ox` inside this repository, and invoke the matching project-scope skill:

- `/migrate-from-claude-code` (`.agents/skills/migrate-from-claude-code/SKILL.md`)
- `/migrate-from-codex` (`.agents/skills/migrate-from-codex/SKILL.md`)
- `/migrate-from-pi` (`.agents/skills/migrate-from-pi/SKILL.md`)
- `/migrate-from-opencode` (`.agents/skills/migrate-from-opencode/SKILL.md`)
- `/migrate-from-dsh` (`.agents/skills/migrate-from-dsh/SKILL.md`)

Each skill scans local configs and session stores, presents a concise migration plan for confirmation before writing any file, migrates supported items on your behalf, reports currently unsupported items with tracking issues, and can be re-run incrementally after future `ox` updates or local config changes.

## Harness-Specific Guides

- [Migrating from Claude Code] — silent regressions, telemetry gating, permission and proxy traps, `CLAUDE.md`, rules, hooks, and `.mcp.json`
- [Migrating from Codex] — rewind and `steer` UX, scroll and sandbox lockouts, daemon-free operation, read-only `config.toml`, and profiles
- [Migrating from Pi / OMP] — lean prompts, exact-match editing, UI responsiveness, `package_roots`, and isolated plugins
- [Migrating from OpenCode] — OMO orchestration and context-cap overhead, XDG-clean TOML, read-only profiles, and MCP deferral
- [Migrating from DeepSeek Harness (DSH)] — native TUI without Electron OOM, update and ACL stability, private local IPC, and decoupled plugins

[^desktop-gui]: Planned ACP-backed desktop GUI frontend reusing the `ox` core, tracked in [#1174][Issue 1174].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Claude Code]: https://github.com/anthropics/claude-code
[Codex CLI]: https://github.com/openai/codex
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[DSH]: https://github.com/deepseek-ai/deepseek-harness
[Getting Started]: ../getting-started.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 1174]: https://github.com/hakulab/oxide-code/issues/1174
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Migrating from Claude Code]: from-claude-code.md
[Migrating from Codex]: from-codex.md
[Migrating from DeepSeek Harness (DSH)]: from-dsh.md
[Migrating from OpenCode]: from-opencode.md
[Migrating from Pi / OMP]: from-pi.md
[Nix]: ../nix.md
[Official Plugins]: ../../reference/plugins/index.md
[OMO]: https://github.com/code-yeongyu/oh-my-openagent
[OMP]: https://github.com/can1357/oh-my-pi
[OpenCode]: https://github.com/anomalyco/opencode
[Performance]: ../../reference/core/performance.md
[Pi]: https://github.com/earendil-works/pi
[Plugin Protocol]: ../../reference/plugins/protocol.md
[Plugin UI]: ../../reference/plugins/ui.md
[Project Trust]: ../../reference/core/trust.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
