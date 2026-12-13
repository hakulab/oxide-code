---
title: Migrating from OpenCode
description: Move from OpenCode (and Oh-My-OpenAgent / OMO) to oxide-code with file mappings, agent-driven migration, and plugin comparisons.
sidebar:
  order: 5
---

This guide covers switching from [OpenCode] and [Oh-My-OpenAgent] (OMO) to `oxide-code` (`ox`).

## Why Switch

- **Lean startup context without OMO orchestration overhead**: `ox` builds deterministic named prompt sections, defers MCP tool schemas by default (`defer_tools = true`), and delegates only when you or a profile explicitly invokes a subagent (see [Subagents]). This avoids Oh-My-OpenAgent's orchestration overhead:

  - [Roughly 22K startup context overhead][omo-379], [24K+ token subagent prompts][omo-951], and [redundant prompt pollution][omo-3250] ([with duplicate instruction injection][omo-4091])
  - [Runaway pay-per-token worker burn][omo-10305] and [10+ second cold starts][omo-465]
  - [Hardcoded 200K context ceilings triggering premature compaction on 1M-window models][omo-1753]
  - 38 behavioral hooks, multi-hop delegation overhead, and retry nag loops that pushed users toward [oh-my-opencode-slim][omo-slim] as modern frontier models outgrew heavy subagent orchestration layers

- **Bounded native memory and responsive diff rendering**: `ox` runs as a compact stripped Rust binary with low idle memory usage and predictable frame budgets (see [Performance]). This avoids:

  - OpenCode's [multi-GB memory leaks][opencode-16697] ([tracked in the Memory Megathread][opencode-20695])
  - [10-12s UI freezes on large diffs][opencode-31195]

- **XDG-clean, read-only TOML configuration**: `ox` reads layered TOML files under `$XDG_CONFIG_HOME/ox/` without writing runtime files or packages into configuration paths. This avoids:

  - [Installing `node_modules` inside `~/.config`][opencode-27786]
  - [Runtime `npm` installs that fail behind corporate proxies][opencode-21098]
  - Unpinned SDK or plugin auto-installs that trigger startup hangs or `ERR_MODULE_NOT_FOUND` crashes

- **Explicit trust and bounded subagent guardrails**: Project-local instructions, skills, profiles, guard rules, and MCP configs require explicit workspace trust in `$XDG_STATE_HOME/ox/trusted.toml` or `--trust` (see [Project Trust]).

  - Cap delegation with `read_only`, `tools` allowlists, `max_turns`, and `AgentSpawner`'s `max_depth` limit, with external model catalog sync[^model-catalog], remote MCP OAuth 2.1[^mcp-oauth], and OS-level tool sandboxing[^sandbox] planned outside `ox-core` (see [Architectural Principles]).

## File and Concept Mapping

Each OpenCode and OMO concept projects onto `ox`'s orthogonal primitives or out-of-process plugins (see [Architectural Principles]).

| OpenCode                    | `oxide-code` (`ox`)                                                               | Notes                                                                                              |
| --------------------------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `opencode.json`             | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml` ([Configuration], [Models]) | Strictly read-only TOML with per-kind drop-in directories and planned catalog sync[^model-catalog] |
| `AGENTS.md`                 | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])               | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`                      |
| Skills (`SKILL.md`)         | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])       | Deterministic `on-files` / `on-tools` matchers and `load_skill`                                    |
| Custom commands             | `SKILL.md` with `user-invocable: true` ([Skills]) or plugin `command/invoke`      | Exposed as `/<name>` slash commands in the TUI                                                     |
| Custom agents and Plan mode | `[profiles.<name>]` or `profiles/<name>.md` ([Subagents])                         | Set `read_only = true` to strip `write`, `edit`, and `bash`                                        |
| Hooks                       | `[[hooks]]` ([Command Hooks]) + [`ox-plugin-guard`][Guard Plugin]                 | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                           |
| MCP servers                 | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin]                 | Deferred tool schemas enabled by default (`defer_tools = true`)                                    |
| Bun / Effect-TS plugins     | `[[plugins]]` over `ox-protocol` v1 ([Plugin Protocol], [Plugin UI])              | Out-of-process stdio NDJSON-RPC 2.0 in any language                                                |
| `/undo` and sessions        | `/rewind`, `/fork`, `/side`, and `/btw` ([Commands], [Sessions])                  | Non-destructive SQLite history (file snapshots[^snapshots]) and side-chat workflows                |

## Migrate with an Agent Skill

You do not need to migrate from OpenCode or OMO by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run OpenCode (or `ox`) inside this repository, and invoke the project-scope skill `/migrate-from-opencode` (`.agents/skills/migrate-from-opencode/SKILL.md`).

The skill scans your local `opencode.json`, `AGENTS.md`, skills, custom commands, agent / plan profiles, MCP definitions, and session storage, presents a concise migration plan for confirmation before writing any file, and migrates supported items on your behalf. Unsupported items (such as custom Bun / Effect-TS plugins or OMO orchestration hooks) are reported with tracking issues so you can re-run `/migrate-from-opencode` incrementally after future `ox` releases or local config changes without clobbering existing `ox` customizations.

## For Plugin and Extension Authors

OpenCode plugins run in-process on Bun and Effect-TS. Community reports document [breaking API shifts across major versions][opencode-48365], [hot-reload memory leaks][opencode-66944], [disconnected hook events][opencode-7006], and [proxy failures during runtime `npm` installs][opencode-21098].

In `ox`, plugins are standalone executables speaking [`ox-protocol`][Plugin Protocol] over stdio:

- **Decoupled runtime and packaging**: Ship a prebuilt binary, Nix package, or script in any language.

  - Avoids host runtime coupling and runtime package installs behind corporate proxies.

- **One wire contract for official and third-party plugins**: Tools, commands, hooks, prompt sections, compaction, and ANSI SGR views use the same JSON-RPC methods as `ox`'s official plugins (see [Building Plugins]).

- **Uniform host enforcement**: Plugin tools and hooks run under host-side `timeout_ms`, cancellation (`$/cancelRequest`), and permission gates.

[^mcp-oauth]: Planned remote MCP OAuth 2.1, pagination caps, and auto-reconnect in `ox-plugin-mcp`, tracked in [#1494][Issue 1494].

[^model-catalog]: Planned official model catalog and pricing sync plugin backed by `models.dev` and `/v1/models`, tracked in [#1478][Issue 1478].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[Getting Started]: ../getting-started.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 1478]: https://github.com/hakulab/oxide-code/issues/1478
[Issue 1494]: https://github.com/hakulab/oxide-code/issues/1494
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: ../../reference/core/models.md
[Oh-My-OpenAgent]: https://github.com/code-yeongyu/oh-my-openagent
[omo-379]: https://github.com/code-yeongyu/oh-my-openagent/issues/379
[omo-465]: https://github.com/code-yeongyu/oh-my-openagent/issues/465
[omo-951]: https://github.com/code-yeongyu/oh-my-openagent/issues/951
[omo-1753]: https://github.com/code-yeongyu/oh-my-openagent/issues/1753
[omo-3250]: https://github.com/code-yeongyu/oh-my-openagent/issues/3250
[omo-4091]: https://github.com/code-yeongyu/oh-my-openagent/issues/4091
[omo-10305]: https://github.com/code-yeongyu/oh-my-openagent/issues/10305
[omo-slim]: https://github.com/alvinunreal/oh-my-opencode-slim
[OpenCode]: https://github.com/anomalyco/opencode
[opencode-7006]: https://github.com/anomalyco/opencode/issues/7006
[opencode-16697]: https://github.com/anomalyco/opencode/issues/16697
[opencode-20695]: https://github.com/anomalyco/opencode/issues/20695
[opencode-21098]: https://github.com/anomalyco/opencode/issues/21098
[opencode-27786]: https://github.com/anomalyco/opencode/issues/27786
[opencode-31195]: https://github.com/anomalyco/opencode/issues/31195
[opencode-48365]: https://github.com/anomalyco/opencode/issues/48365
[opencode-66944]: https://github.com/anomalyco/opencode/issues/66944
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Project Trust]: ../../reference/core/trust.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
