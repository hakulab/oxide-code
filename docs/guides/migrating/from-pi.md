---
title: Migrating from Pi / OMP
description: Move from Pi or Oh-My-Pi (OMP) to oxide-code with file mappings, agent-driven migration, and out-of-process plugin comparisons.
sidebar:
  order: 4
---

This guide covers switching from [Pi] or [Oh-My-Pi] to `oxide-code` (`ox`). Both ecosystems value a minimal core and direct system-prompt control, while `ox` enforces a strict out-of-process boundary and a native Rust runtime.

## Why Switch

### Minimal, Deterministic Prompts

`ox` keeps the default system prompt lean via named `SystemPromptBuilder` sections and `.ox/prompts/<section>.md` overrides (see [System Prompt Sections]). This avoids:

- OMP's ~40K-token prompt [degrading tool reliability vs. vanilla Pi][oh-my-pi-1734]
- [Stacked completion rules trapping models in runaway loops][oh-my-pi-8038]

### Exact-Match Editing Without `hashline` Churn

`ox-plugin-tools` uses direct exact-match edits without custom line-hash machinery. This avoids OMP's `hashline` regressions:

- [Un-rolled-back split-node edits][oh-my-pi-15119] and [deleted valid braces][oh-my-pi-16799]
- [Stale-anchor retries overwriting unrelated lines][oh-my-pi-17874] and [regression churn][oh-my-pi-2289]

### Stable SQLite, Responsive TUI & Language-Agnostic Plugins

`ox` ships a native Rust binary with transactional SQLite (`BEGIN IMMEDIATE`, WAL, 5s busy timeout) and out-of-process [`ox-protocol`][Plugin Protocol] v1 plugins in any language (see [Performance], [Sessions]). This avoids:

- In-process TypeScript / JavaScript extension lock-in (no Rust, Go, Python, or other languages)
- [Prompt loss under SQLite WAL contention][oh-my-pi-13926] and [`/resume` hangs][oh-my-pi-8486]
- [TUI freezes][oh-my-pi-2805] ([stall regressions][oh-my-pi-12664]), [typing / scroll stutter][oh-my-pi-12423], and [thought-stream stalls][oh-my-pi-3629]
- [Broken upstream Pi extensions][oh-my-pi-8058], [broken `legacy-pi-coding-agent-shim` / `linkedom` CJS loads][oh-my-pi-5658], and [ESM resolution failures][oh-my-pi-6173]

### Official Plugins & Declarative `package_roots`

Official plugins (`ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-memory`, `ox-plugin-stats`, `ox-plugin-statusline`) run as standalone executables outside `ox-core`. Bundle configs, skills, profiles, themes, and plugins in read-only `package_roots` directories (model catalog sync[^model-catalog] and Pi / OMP extension bridge[^pi-bridge] planned per [Architectural Principles]).

## File and Concept Mapping

Each Pi and OMP concept maps onto `ox`'s orthogonal core primitives or out-of-process plugins (see [Architectural Principles]).

| Pi / OMP                      | `oxide-code` (`ox`)                                                                         | Notes                                                                                               |
| ----------------------------- | ------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| Multi-provider models / packs | `[providers]`, `[models]`, `package_roots` ([Configuration], [Models])                      | Cross-provider `[profiles]`, read-only bundle directories, and planned catalog sync[^model-catalog] |
| `AGENTS.md` / `SYSTEM.md`     | Layered `AGENTS.md` + `.ox/prompts/<section>.md` ([System Prompt Sections])                 | Override `instructions`, `skills`, or plugin sections with `{{default}}`                            |
| Skills (`SKILL.md`)           | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                 | Supports `activation: always`, `on-demand`, `on-files`, and `on-tools`                              |
| Prompt templates              | `SKILL.md` with `user-invocable: true` ([Skills])                                           | Invoked as `/<name> [args]` in the TUI                                                              |
| Subagents / roles             | `[profiles.<name>]` or `profiles/<name>.md` ([Subagents])                                   | Shared by `ox --profile` and `invoke_subagent`                                                      |
| Hooks                         | `[[hooks]]` ([Command Hooks]) + [`ox-plugin-guard`][Guard Plugin]                           | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                            |
| MCP servers                   | `mcp.toml` / `mcp.json` via [`ox-plugin-mcp`][MCP Plugin]                                   | Deferred tool schemas enabled by default (`defer_tools = true`)                                     |
| TypeScript extensions / UI    | `[[plugins]]` ([Plugin Protocol]), [`ox-plugin-statusline`][Statusline Plugin], [Plugin UI] | Standalone executables in any language with ANSI SGR UI and a planned extension bridge[^pi-bridge]  |
| `/tree` and `/fork`           | `/side`, `/btw`, `/fork`, `/rewind`, and `ox sessions` ([Commands], [Sessions])             | Named side branches, ephemeral side questions, and non-destructive SQLite epochs                    |

## Migrate with an Agent Skill

You do not need to migrate from Pi or OMP by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run Pi / OMP (or `ox`) inside this repository, and invoke the project-scope skill `/migrate-from-pi` (`.agents/skills/migrate-from-pi/SKILL.md`).

The skill scans your local Pi and OMP configs, `SYSTEM.md` overrides, skills, prompt templates, packages, MCP definitions, and session transcripts, presents a concise migration plan for confirmation before writing any file, and migrates supported items on your behalf. Unsupported items (such as custom TypeScript extensions) are reported with tracking issues so you can re-run `/migrate-from-pi` incrementally after future `ox` releases or local config changes without clobbering existing `ox` customizations.

## For Plugin and Extension Authors

Pi and OMP extensions are locked to in-process TypeScript / JavaScript running inside Node or Bun via TypeScript loaders (`jiti` / ESM), so you cannot author extensions in Rust, Go, Python, or other languages, and extension reliability stays coupled to runtime versions, module resolution, and host internals.

In `ox`, extensions run as standalone executables over [`ox-protocol`][Plugin Protocol]:

- **Any language, zero loader friction**: Ship a compiled Rust or Go binary, a Python script, or a Node / Bun CLI.

  - `ox` communicates strictly over stdin and stdout NDJSON without module-loader coupling.

- **Built-in interactive UI protocol**: Build custom statuslines and fullscreen tabbed views without touching host UI internals (see [Plugin UI]).

  - Emit ANSI SGR lines using the host-provided `RenderContext` (viewport size, glyph flags, and theme palette).

- **Safe failure boundaries**: Host-enforced execution limits keep the terminal responsive (see [Building Plugins]).

  - Host-side `timeout_ms`, `$/cancelRequest` cancellation, and piped stderr logging prevent a misbehaving plugin from freezing the TUI or corrupting session storage.

[^model-catalog]: Planned official model catalog and pricing sync plugin backed by `models.dev` and `/v1/models`, tracked in [#1478][Issue 1478].

[^pi-bridge]: Planned official Pi / OMP extension bridge plugin, tracked in [#1460][Issue 1460].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[Getting Started]: ../getting-started.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Issue 1460]: https://github.com/hakulab/oxide-code/issues/1460
[Issue 1478]: https://github.com/hakulab/oxide-code/issues/1478
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: ../../reference/core/models.md
[Oh-My-Pi]: https://github.com/can1357/oh-my-pi
[oh-my-pi-1734]: https://github.com/can1357/oh-my-pi/issues/1734
[oh-my-pi-2289]: https://github.com/can1357/oh-my-pi/issues/2289
[oh-my-pi-2805]: https://github.com/can1357/oh-my-pi/issues/2805
[oh-my-pi-3629]: https://github.com/can1357/oh-my-pi/issues/3629
[oh-my-pi-5658]: https://github.com/can1357/oh-my-pi/issues/5658
[oh-my-pi-6173]: https://github.com/can1357/oh-my-pi/issues/6173
[oh-my-pi-8038]: https://github.com/can1357/oh-my-pi/issues/8038
[oh-my-pi-8058]: https://github.com/can1357/oh-my-pi/issues/8058
[oh-my-pi-8486]: https://github.com/can1357/oh-my-pi/issues/8486
[oh-my-pi-12423]: https://github.com/can1357/oh-my-pi/issues/12423
[oh-my-pi-12664]: https://github.com/can1357/oh-my-pi/issues/12664
[oh-my-pi-13926]: https://github.com/can1357/oh-my-pi/issues/13926
[oh-my-pi-15119]: https://github.com/can1357/oh-my-pi/issues/15119
[oh-my-pi-16799]: https://github.com/can1357/oh-my-pi/issues/16799
[oh-my-pi-17874]: https://github.com/can1357/oh-my-pi/issues/17874
[Performance]: ../../reference/core/performance.md
[Pi]: https://github.com/earendil-works/pi
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
