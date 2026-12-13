---
title: Migrating from Codex
description: Move from Codex CLI to oxide-code with file mappings, agent-driven migration, and out-of-process extension comparisons.
sidebar:
  order: 3
---

This guide covers switching from [Codex CLI] to `oxide-code` (`ox`), focusing on rewind ergonomics, daemon-free operation, read-only configuration, and plugin authoring.

## Why Switch

- **Ergonomic rewind, branching, and mid-stream steering**: `ox` separates `/rewind`, `/fork`, `/side`, and `/btw` on a single SQLite session store and persists mid-stream steering messages inside normal conversation history (see [Commands] and [Sessions]). Pre-edit file snapshots[^snapshots] are planned so `/rewind` can restore workspace edits alongside transcript state. This avoids Codex's rewind traps:

  - [Mid-turn `steer` messages that cannot be rewound][codex-60063] or [branched][codex-38865]
  - [Desktop replay and fork hiding steered user messages][codex-19975]
  - [Mid-run steering derailing the primary task][codex-11062]
  - Conversation rewind [leaving workspace edits dirty][codex-11626] ([repeatedly reported across workflows][codex-27636])
  - [Accidental double-`Esc` rewinds without confirmation][codex-26348]
  - [Rewind forcing a new forked thread][codex-42189]

- **No silent background daemon or self-updater bloat**: `ox` runs as a single compact foreground binary with zero background daemons and no auto-updater (see [Performance]).

  - Avoids Codex silently spawning `codex app-server --managed-daemon`, copying roughly 374 MB into `~/.codex/packages/app-server-daemon/`, outliving terminal exit, and running an hourly self-updater that can kill active turns ([issue report][codex-48195], [community discussion][hn-50060694]).

- **Predictable TUI, permissions, and instruction loading**: `ox` keeps terminal input, approval prompts, compaction, and layered `AGENTS.md` loading explicit and bounded. OS-level tool sandboxing[^sandbox] and an auto-mode permission classifier[^auto-mode] are planned on top of `ox`'s hook and permission gates. This avoids:

  - [Single `Ctrl+C` instant kills][codex-14708] and [broken macOS clipboard copy][codex-48122]
  - [Mouse-wheel scrolling stopping][codex-36099] and [approval prompts blocking chat scrolling][codex-47865]
  - [Opaque sandbox approval lockouts][codex-54368] ([and repeated lockout loops][codex-58745])
  - [Auto-compaction loops][codex-61126]
  - [Silent `AGENTS.md` truncation at 32 KiB][codex-7138] ([across layered instruction files][codex-13386])

- **Strictly read-only `config.toml` and multi-provider control**: `ox` never mutates configuration files at runtime and stores workspace trust approvals separately in `$XDG_STATE_HOME/ox/trusted.toml`.

  - Works cleanly with Nix, Home Manager, and Git-tracked dotfiles while supporting `google`, `openai`, and `anthropic` wires with `base_url`, `extra_headers`, `extra_ca_certs`, `no_proxy`, and `auth_command`.

## File and Concept Mapping

Each Codex CLI surface projects onto `ox`'s orthogonal core primitives or out-of-process plugins (see [Architectural Principles]).

| Codex CLI                          | `oxide-code` (`ox`)                                                                         | Notes                                                                                               |
| ---------------------------------- | ------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| `~/.codex/config.toml`             | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml` ([Configuration], [Models])           | Read-only TOML, with trust approvals stored in `$XDG_STATE_HOME/ox/trusted.toml`                    |
| `AGENTS.md` / `AGENTS.override.md` | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])                         | Package, user, and trusted workspace layers merge deterministically                                 |
| Skills (`SKILL.md`)                | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                 | Supports `activation: always`, `on-demand`, `on-files`, and `on-tools`                              |
| Custom prompts                     | `SKILL.md` with `user-invocable: true` ([Skills])                                           | Invoked via `/<name>` in the TUI                                                                    |
| `[profiles.<name>]`                | `[profiles.<name>]` or `profiles/<name>.md` ([Subagents])                                   | Shared by `ox --profile` and `invoke_subagent`                                                      |
| Hooks                              | `[[hooks]]` ([Command Hooks]) + [`ox-plugin-guard`][Guard Plugin]                           | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                            |
| MCP servers                        | `mcp.toml` / `mcp.json` via [`ox-plugin-mcp`][MCP Plugin]                                   | Deferred tool schemas enabled by default (`defer_tools = true`)                                     |
| Plugins / UI                       | `[[plugins]]` ([Plugin Protocol]), [Plugin UI], [`ox-plugin-statusline`][Statusline Plugin] | Out-of-process NDJSON-RPC 2.0 plugins, custom ANSI SGR views, and planned desktop GUI[^desktop-gui] |
| Sessions and `codex exec`          | `/rewind`, `/fork`, `/side`, `/btw` ([Sessions], [Commands]) and `ox run -p` ([CLI])        | Non-destructive SQLite epochs (file snapshots[^snapshots]) and headless runs with `--profile`       |

## Migrate with an Agent Skill

You do not need to migrate from Codex CLI by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run Codex (or `ox`) inside this repository, and invoke the project-scope skill `/migrate-from-codex` (`.agents/skills/migrate-from-codex/SKILL.md`).

The skill scans your local Codex `config.toml`, `AGENTS.md` layers, skills, custom prompts, profiles, hooks, MCP definitions, and session transcripts, presents a concise migration plan for confirmation before writing any file, and migrates supported items on your behalf. Unsupported items are reported with tracking issues so you can re-run `/migrate-from-codex` incrementally after future `ox` releases or local config changes without clobbering existing `ox` customizations.

## For Plugin and Extension Authors

Codex plugins are declarative bundles without a general out-of-process RPC protocol or a custom TUI view API. `ox` exposes every extension surface over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Full RPC capabilities**: One standalone executable can register tools, dynamic slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, and fullscreen ANSI SGR views.

- **Re-entrant host callbacks**: Plugins invoke `host/complete`, `host/invoke_tool`, `host/ask_permission`, and `host/log` directly.

  - Avoids spawning cold nested CLI subprocesses for LLM evaluation or tool reuse.

- **Predictable lifecycle**: The host manages configuration injection, timeouts, and teardown consistently (see [Building Plugins]).

  - Forwards opaque `[[plugins]].config` and `env` maps in `initialize`.
  - Enforces host-side `timeout_ms` and sends `$/cancelRequest` and `shutdown` cleanly.

[^auto-mode]: Planned auto-mode small-model permission classifier, tracked in [#999][Issue 999].

[^desktop-gui]: Planned ACP-backed desktop GUI frontend reusing `ox-core`, tracked in [#1174][Issue 1174].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[CLI]: ../../reference/core/cli.md
[Codex CLI]: https://github.com/openai/codex
[codex-7138]: https://github.com/openai/codex/issues/7138
[codex-11062]: https://github.com/openai/codex/issues/11062
[codex-11626]: https://github.com/openai/codex/issues/11626
[codex-13386]: https://github.com/openai/codex/issues/13386
[codex-14708]: https://github.com/openai/codex/issues/14708
[codex-19975]: https://github.com/openai/codex/issues/19975
[codex-26348]: https://github.com/openai/codex/issues/26348
[codex-27636]: https://github.com/openai/codex/issues/27636
[codex-36099]: https://github.com/openai/codex/issues/36099
[codex-38865]: https://github.com/openai/codex/issues/38865
[codex-42189]: https://github.com/openai/codex/issues/42189
[codex-47865]: https://github.com/openai/codex/issues/47865
[codex-48122]: https://github.com/openai/codex/issues/48122
[codex-48195]: https://github.com/openai/codex/issues/48195
[codex-54368]: https://github.com/openai/codex/issues/54368
[codex-58745]: https://github.com/openai/codex/issues/58745
[codex-60063]: https://github.com/openai/codex/issues/60063
[codex-61126]: https://github.com/openai/codex/issues/61126
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[Getting Started]: ../getting-started.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-50060694]: https://news.ycombinator.com/item?id=50060694
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 999]: https://github.com/hakulab/oxide-code/issues/999
[Issue 1174]: https://github.com/hakulab/oxide-code/issues/1174
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: ../../reference/core/models.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
