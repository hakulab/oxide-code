---
title: Migrating from Codex
description: Move from Codex CLI to oxide-code with read-only config mapping, compaction preservation, and out-of-process extension comparisons.
sidebar:
  order: 3
---

This guide covers switching from Codex CLI (`openai/codex`) to `oxide-code` (`ox`), focusing on configuration hygiene, multi-provider control, compaction safety, and plugin authoring.

## Why Switch

- **Compact binary without background updaters**: `ox` compiles to a stripped native Rust binary with low startup overhead (see [Performance]).

  - Avoids Codex CLI's [self-updating daemon][hn-50060694], [multi-gigabyte unpruned updater directories][codex-33256], and [heavy SQLite feedback log writes][codex-28224].

- **Strictly read-only `config.toml`**: `ox` never mutates configuration files at runtime.

  - Workspace trust approvals live separately in `$XDG_STATE_HOME/ox/trusted.toml`, keeping Nix, Home Manager, and Git-tracked dotfiles clean (avoiding [config trust mutations][codex-14601] and [symlink friction][codex-17593]).

- **Compaction preservation and session branching**: Long sessions preserve instructions and support non-destructive navigation (see [Commands]).

  - Compaction refreshes `Request.system` (`AGENTS.md`, memory, and `always` skills) from disk and deterministically reconstructs active on-demand skills inside a bounded budget, avoiding [post-compaction instruction amnesia][codex-25792].
  - Interactive sessions include `/rewind`, `/fork`, `/btw`, and `/side` (addressing [session rewind requests][codex-9203]).

- **Full multi-provider and proxy control**: `[providers.<name>]` supports `google`, `openai`, and `anthropic` wires with enterprise transport settings.

  - Configure `base_url`, `extra_headers`, `extra_ca_certs`, `no_proxy`, and `auth_command` for corporate relays and self-hosted endpoints.

- **Prompt / agent hooks and custom TUI surfaces**: `ox` ships full hook evaluation and terminal UI extensibility.

  - `ox-plugin-guard` evaluates `prompt` and `agent` hooks via `host/complete` and `invoke_subagent`.
  - `ox-plugin-statusline` and [Plugin UI] support custom statuslines and fullscreen interactive views (addressing [Codex statusline and UI extension requests][codex-17827]).

## File and Concept Mapping

| Codex CLI                          | `oxide-code` (`ox`)                                       | Notes                                                                            |
| ---------------------------------- | --------------------------------------------------------- | -------------------------------------------------------------------------------- |
| `~/.codex/config.toml`             | `$XDG_CONFIG_HOME/ox/config.toml`                         | Read-only TOML, with trust approvals stored in `$XDG_STATE_HOME/ox/trusted.toml` |
| `AGENTS.md` / `AGENTS.override.md` | Layered `AGENTS.md` + `.ox/prompts/*.md`                  | Package, user, and trusted workspace layers merge deterministically              |
| Skills (`SKILL.md`)                | `.agents/skills/` or `.ox/skills/`                        | Supports `activation: always`, `on-demand`, `on-files`, and `on-tools`           |
| Custom prompts                     | `SKILL.md` with `user-invocable: true`                    | Invoked via `/<name>` in the TUI                                                 |
| `[profiles.<name>]`                | `[profiles.<name>]` or `profiles/<name>.md`               | Shared by `ox --profile` and `invoke_subagent`                                   |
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
model = "gpt-6.3-astra"
reasoning_effort = "medium"

[models.gpt-fast]
provider = "openai"
model = "gpt-6-luna"

[profiles.fast]
model = "gpt-fast"
reasoning_effort = "low"
```

### 2. Keep `AGENTS.md` and Skills

`ox` reads `AGENTS.md` from `package_roots`, `$XDG_CONFIG_HOME/ox/AGENTS.md`, and trusted `<workdir>/AGENTS.md` in order, so existing repository instructions carry over directly. Place reusable skills in `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` (see [Skills]).

### 3. Move MCP Servers and Guard Hooks

Configure MCP servers in `$XDG_CONFIG_HOME/ox/mcp.toml` or trusted `.ox/mcp.toml` (see [MCP Plugin]). Declare command hooks under `[[hooks]]` and LLM-evaluated rules in `guard.toml` (see [Command Hooks] and [Guard Plugin]).

## For Plugin and Extension Authors

Codex plugins are declarative bundles without a general out-of-process RPC protocol or a custom TUI view API. `ox` exposes every extension surface over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Full RPC capabilities**: One standalone executable can register tools, dynamic slash commands, lifecycle hooks, prompt sections, attachment converters, compaction handlers, and fullscreen ANSI SGR views.

- **Re-entrant host callbacks**: Plugins invoke `host/complete`, `host/invoke_tool`, `host/ask_permission`, and `host/log` directly.

  - Avoids spawning cold nested CLI subprocesses for LLM evaluation or tool reuse.

- **Predictable lifecycle**: The host manages configuration injection, timeouts, and teardown consistently (see [Building Plugins]).

  - Forwards opaque `[[plugins]].config` and `env` maps in `initialize`.
  - Enforces `timeout_ms` and sends `$/cancelRequest` and `shutdown` cleanly.

[Building Plugins]: ../building-plugins.md
[codex-14601]: https://github.com/openai/codex/issues/14601
[codex-17593]: https://github.com/openai/codex/issues/17593
[codex-17827]: https://github.com/openai/codex/issues/17827
[codex-25792]: https://github.com/openai/codex/issues/25792
[codex-28224]: https://github.com/openai/codex/issues/28224
[codex-33256]: https://github.com/openai/codex/issues/33256
[codex-9203]: https://github.com/openai/codex/issues/9203
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-50060694]: https://news.ycombinator.com/item?id=50060694
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Skills]: ../../reference/extensions/skills.md
