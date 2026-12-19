---
title: Migrating from Codex
description: Move from Codex CLI to oxide-code with file mappings, agent-driven migration, and out-of-process extension comparisons.
sidebar:
  order: 3
---

This guide covers switching from [Codex CLI] to `oxide-code` (`ox`), focusing on rewind ergonomics, daemon-free operation, read-only configuration, and plugin authoring.

## Why Switch

### Rewind, Branching & Steering

`ox` persists `/rewind`, `/fork`, and `/side` in SQLite, keeps mid-stream steering in normal history, and runs `/btw` as an ephemeral side-question fork without writing to the session database (see [Commands], [Sessions]). In `/rewind`, pressing `Enter` deletes the selected turn and later rows from the current branch, while pressing `f` in the picker forks a new branch that preserves the original session history. Compaction epochs remain non-destructive, and pre-edit workspace file rollback is planned[^snapshots]. This avoids:

- [Un-rewindable][codex-60063] or [un-branchable][codex-38865] mid-turn `steer` messages, and [hidden steered messages in desktop replay / fork][codex-19975]
- [Mid-run steering derailing the primary task][codex-11062]
- [Accidental double-`Esc` rewinds][codex-26348] and [forced new forked threads][codex-42189]

### No Background Daemon or Self-Updater

`ox` runs as one compact foreground binary with no background daemon or auto-updater (see [Performance]). This avoids:

- Silent `codex app-server --managed-daemon` (~374 MB in `~/.codex/packages/app-server-daemon/`) outliving exit and hourly self-updates killing turns ([issue][codex-48195], [discussion][hn-50060694])

### Predictable TUI, Permissions & Instructions

`ox` keeps terminal input, approvals (with an opt-in `[auto_classifier]` preset in [`ox-plugin-guard`][Guard Plugin]), compaction, and layered `AGENTS.md` loading explicit and bounded (OS sandboxing planned[^sandbox]). This avoids:

- [Single `Ctrl+C` instant kills][codex-14708] and [broken macOS clipboard copy][codex-48122]
- [Stopped mouse-wheel scrolling][codex-36099] and [approval prompts blocking scroll][codex-47865]
- [Opaque sandbox approval lockouts][codex-54368] ([and lockout loops][codex-58745])
- [Auto-compaction loops][codex-61126]
- [Silent `AGENTS.md` 32 KiB truncation][codex-7138] ([across layered files][codex-13386])

### Read-Only Config & Multi-Provider Control

`ox` keeps `config.toml` strictly read-only (storing workspace trust in `$XDG_STATE_HOME/ox/trusted.toml`) for Nix, Home Manager, and Git dotfiles, and supports `google`, `openai`, and `anthropic` wires with `base_url`, `extra_headers`, `extra_ca_certs`, `no_proxy`, and `auth_command`.

## File and Concept Mapping

Each Codex CLI surface projects onto `ox`'s orthogonal core primitives or out-of-process plugins (see [Architectural Principles]).

| Codex CLI                          | `oxide-code` (`ox`)                                                                         | Notes                                                                                                                                                       |
| ---------------------------------- | ------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `~/.codex/config.toml`             | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml` ([Configuration], [Models])           | Read-only TOML, with trust approvals stored in `$XDG_STATE_HOME/ox/trusted.toml`                                                                            |
| `AGENTS.md` / `AGENTS.override.md` | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])                         | Package, user, and trusted workspace layers merge deterministically                                                                                         |
| Skills (`SKILL.md`)                | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                 | Supports `activation`: `always` / `on-demand` plus `on-files` and `on-tools` matchers                                                                       |
| Custom prompts                     | `SKILL.md` with `user-invocable: true` ([Skills])                                           | Invoked via `/<name>` in the TUI                                                                                                                            |
| `[profiles.<name>]`                | `[profiles.<name>]` or `profiles/<name>.md` ([Subagents])                                   | Shared by `ox --profile` and `invoke_subagent`                                                                                                              |
| Hooks                              | `[[hooks]]` ([Command Hooks]) + [`ox-plugin-guard`][Guard Plugin]                           | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`                                                                                    |
| MCP servers                        | `mcp.toml` / `mcp.json` via [`ox-plugin-mcp`][MCP Plugin]                                   | Deferred tool schemas enabled by default (`defer_tools = true`)                                                                                             |
| Plugins / UI                       | `[[plugins]]` ([Plugin Protocol]), [Plugin UI], [`ox-plugin-statusline`][Statusline Plugin] | Out-of-process NDJSON-RPC 2.0 plugins, custom ANSI SGR views, and planned desktop GUI[^desktop-gui]                                                         |
| Sessions and `codex exec`          | `/rewind`, `/fork`, `/side`, `/btw` ([Sessions], [Commands]) and `ox run -p` ([CLI])        | In-place `/rewind` (`f` forks non-destructively), non-destructive compaction epochs, planned file snapshots[^snapshots], and headless runs with `--profile` |

## Migrate with an Agent Skill

Run `/migrate-from-codex` (`.agents/skills/migrate-from-codex/SKILL.md`) inside a clone of `oxide-code` to scan and incrementally migrate your local Codex `config.toml`, `AGENTS.md` layers, skills, custom prompts, profiles, hooks, MCP definitions, and session transcripts. See [Migrate with an Agent Skill][migrate-skill] for setup and workflow details.

## For Plugin and Extension Authors

Codex plugins are declarative bundles without a general out-of-process RPC protocol or a custom TUI view API. `ox` exposes every extension surface over the [plugin protocol][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Full RPC capabilities**: One standalone executable can register tools, dynamic slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, and fullscreen ANSI SGR views.
- **Re-entrant host callbacks**: Plugins invoke `host/complete`, `host/invoke_tool`, `host/ask_permission`, and `host/log` directly without spawning cold nested CLI subprocesses for LLM evaluation or tool reuse.
- **Predictable lifecycle**: The host forwards opaque `[[plugins]].config` in `initialize`, passes `[[plugins]].env` in the child process environment, enforces host-side `timeout_ms`, and sends `$/cancelRequest` and `shutdown` cleanly (see [Building Plugins]).

[^desktop-gui]: Planned ACP-backed desktop GUI frontend reusing the `ox` core, tracked in [#1174][Issue 1174].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[CLI]: ../../reference/core/cli.md
[Codex CLI]: https://github.com/openai/codex
[codex-7138]: https://github.com/openai/codex/issues/7138
[codex-11062]: https://github.com/openai/codex/issues/11062
[codex-13386]: https://github.com/openai/codex/issues/13386
[codex-14708]: https://github.com/openai/codex/issues/14708
[codex-19975]: https://github.com/openai/codex/issues/19975
[codex-26348]: https://github.com/openai/codex/issues/26348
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
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-50060694]: https://news.ycombinator.com/item?id=50060694
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 1174]: https://github.com/hakulab/oxide-code/issues/1174
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[migrate-skill]: index.md#migrate-with-an-agent-skill
[Models]: ../../reference/core/models.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/plugins/protocol.md
[Plugin UI]: ../../reference/plugins/ui.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
