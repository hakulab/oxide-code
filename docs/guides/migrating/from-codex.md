---
title: Migrating from Codex
description: Move from Codex CLI to oxide-code with read-only config mapping, compaction guarantees, and out-of-process extension comparisons.
sidebar:
  order: 3
---

This guide covers switching from Codex CLI (`openai/codex`) to `oxide-code` (`ox`), focusing on configuration hygiene, multi-provider control, compaction safety, and plugin authoring.

## Why Switch

- **Small binary without background updaters**: `ox` compiles to `12.92 MiB` (`5.62 ms` median `--version` startup on 2026-12-11) compared to Codex CLI's `406.84 MiB` monolith (`11.18 ms`), with no unsolicited self-updating daemon (`HN#50060694`), multi-gigabyte unpruned updater directories (`codex#33256`), or heavy SQLite feedback log writes (`codex#28224`).
- **Strictly read-only `config.toml`**: `ox` never mutates `config.toml` at runtime. Workspace trust approvals are stored separately in `$XDG_STATE_HOME/ox/trusted.toml`, so Nix, Home Manager, and Git-tracked dotfiles stay clean (`codex#14601`, `codex#17593`).
- **Compaction preservation and session rewind**: Compaction refreshes `Request.system` (`AGENTS.md`, memory, and `always` skills) from disk and deterministically reconstructs active on-demand skills inside a bounded budget, avoiding post-compaction amnesia (`codex#25792`, `#32169`). Interactive sessions also support `/rewind` and `/fork` (`codex#9203`).
- **Full multi-provider and proxy control**: `[providers.<name>]` supports `google`, `openai`, and `anthropic` wires with custom `base_url`, `extra_headers`, `extra_ca_certs`, `no_proxy`, and `auth_command` for enterprise relays and self-hosted endpoints.
- **Prompt / agent hooks and custom TUI surfaces**: `ox-plugin-guard` evaluates real `prompt` and `agent` hooks via `host/complete` and `invoke_subagent`, while `ox-plugin-statusline` and [Plugin UI] support custom statuslines and fullscreen interactive views (`codex#17827`, `#62235`).

## Honest Tradeoffs

- **OS sandboxing is still tracked**: Codex ships Linux `bwrap` and macOS Seatbelt sandboxes today. OS-level sandboxing in `ox` is tracked in [#133][Issue 133].
- **Structured output flag**: `codex exec --output-schema` enforces a JSON schema on final output. `ox run` streams text output and does not yet ship an `--output-schema` flag.
- **No ChatGPT OAuth subscription flow**: `ox` authenticates with explicit API keys, key files, or `auth_command` scripts.

## File and Concept Mapping

| Codex CLI                          | `oxide-code` (`ox`)                                       | Notes                                                                            |
| ---------------------------------- | --------------------------------------------------------- | -------------------------------------------------------------------------------- |
| `AGENTS.md` / `AGENTS.override.md` | Layered `AGENTS.md` + `.ox/prompts/*.md`                  | Package, user, and trusted workspace layers merge deterministically              |
| `~/.codex/config.toml`             | `$XDG_CONFIG_HOME/ox/config.toml`                         | Read-only TOML, with trust approvals stored in `$XDG_STATE_HOME/ox/trusted.toml` |
| `[profiles.<name>]`                | `[profiles.<name>]` or `profiles/<name>.md`               | Shared by `ox --profile` and `invoke_subagent`                                   |
| Custom prompts                     | `SKILL.md` with `user_invocable: true`                    | Invoked via `/<name>` in the TUI                                                 |
| Skills (`SKILL.md`)                | `.agents/skills/` or `.ox/skills/`                        | Supports `activation: always`, `on_demand`, `on_files`, and `on_tools`           |
| Hooks                              | `[[hooks]]` + [`ox-plugin-guard`][Guard Plugin]           | Deterministic `globset` matchers, `timeout_ms`, and `on_error = "block"`         |
| MCP servers                        | `mcp.toml` / `mcp.json` via [`ox-plugin-mcp`][MCP Plugin] | Deferred tool schemas enabled by default (`defer_tools = true`)                  |
| `codex exec "<prompt>"`            | `ox run -p "<prompt>"`                                    | Supports `--profile`, `--model`, `--continue`, and `--attach`                    |

## Step-by-Step Migration

### 1. Create a Read-Only `config.toml`

Place your provider, models, and profiles in `$XDG_CONFIG_HOME/ox/config.toml` (see [Configuration]):

```toml
default_model = "gpt"

[providers.openai]
wire = "openai"
base_url = "https://api.openai.com/v1"
auth_command = ["op", "read", "op://vault/openai/api-key"]

[models.gpt]
provider = "openai"
model = "gpt-5.4"
reasoning_effort = "medium"

[models.gpt-fast]
provider = "openai"
model = "gpt-5.4-mini"

[profiles.fast]
model = "gpt-fast"
reasoning_effort = "low"
```

### 2. Keep `AGENTS.md` and Skills

`ox` reads `AGENTS.md` from `package_roots`, `$XDG_CONFIG_HOME/ox/AGENTS.md`, and trusted `<workdir>/AGENTS.md` in order, so existing repository instructions carry over directly. Place reusable skills in `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` (see [Skills]).

### 3. Move MCP Servers and Guard Hooks

Configure MCP servers in `$XDG_CONFIG_HOME/ox/mcp.toml` or trusted `.ox/mcp.toml` (see [MCP Plugin]). Declare command hooks under `[[hooks]]` and LLM-evaluated rules in `guard.toml` (see [Command Hooks] and [Guard Plugin]).

## For Plugin and Extension Authors

Codex plugins are declarative bundles without a general out-of-process RPC protocol, `prompt` and `agent` hooks are skipped in practice (a May 2026 Chorus Blog port scored Codex 19 / 45 against Claude Code's 43 / 45), and the statusline and TUI expose no custom view API.

`ox` exposes every extension surface over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Full RPC capabilities**: Plugins register tools, dynamic slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, and fullscreen ANSI SGR views over one wire protocol.
- **Re-entrant host callbacks**: Plugins invoke `host/complete`, `host/invoke_tool`, `host/ask_permission`, and `host/log` without spawning cold nested CLI subprocesses.
- **Predictable lifecycle**: The host forwards opaque `[[plugins]].config` and `env` maps in `initialize`, enforces `timeout_ms`, and sends `$/cancelRequest` and `shutdown` cleanly (see [Building Plugins]).

[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Skills]: ../../reference/extensions/skills.md
