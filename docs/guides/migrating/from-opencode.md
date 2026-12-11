---
title: Migrating from OpenCode
description: Move from OpenCode (and Oh-My-OpenAgent / OMO) to oxide-code with config mappings, read-only profiles, and plugin comparisons.
sidebar:
  order: 5
---

This guide covers switching from OpenCode (`anomalyco/opencode`) and Oh-My-OpenAgent (`code-yeongyu/oh-my-openagent`, `OMO`) to `oxide-code` (`ox`).

## Why Switch

- **Bounded memory and clean storage**: `ox` runs as a `12.92 MiB` native Rust binary with `13.72 MiB` idle PTY RSS (2026-12-11), avoiding the multi-GB memory leaks (`opencode#16697`, `#20695`) and multi-gigabyte `opencode.db` growth (`opencode#33356`) reported in long-lived OpenCode sessions.
- **XDG-clean, read-only TOML configuration**: `ox` reads layered TOML files under `$XDG_CONFIG_HOME/ox/` without installing `node_modules` inside `~/.config` (`opencode#27786`) or requiring runtime `npm` installs that fail behind corporate proxies (`opencode#21098`).
- **Predictable prompt sections and deferred MCP**: `SystemPromptBuilder` assembles deterministic named sections without per-turn re-globbing or live-date prompt invalidation (`HN#48978112`). `ox-plugin-mcp` sets `defer_tools = true` by default so unused MCP tool schemas do not bloat every request.
- **Explicit trust and permission gating**: Project-local instructions, skills, profiles, guard rules, and MCP configs require explicit workspace trust in `$XDG_STATE_HOME/ox/trusted.toml` or `--trust` (see [Project Trust]).
- **Controlled subagent delegation for OMO users**: Teams hitting runaway orchestration token burn and upgrade breakage with OMO can define explicit `AgentProfile` roles with `read_only`, `tools` allowlists, and `max_turns` caps under `AgentSpawner`'s `max_depth` limit (see [Subagents]).

## Honest Tradeoffs

- **No built-in Web UI**: OpenCode ships a web interface alongside its TUI. `ox` is terminal-first, with `ox run` for scripting and `ox acp` for editor clients.
- **Explicit provider configuration**: OpenCode offers `/v1/models` auto-discovery and a large built-in provider preset catalog. `ox` requires configuring `[providers.<name>]` over its `google`, `openai`, or `anthropic` wires (with `base_url` for OpenAI-compatible gateways).
- **Build / Plan switching and OS sandboxing**: OpenCode ships a `Tab` Build / Plan mode toggle in the TUI. In `ox`, you select a read-only profile with `ox --profile plan` or delegate to it via `invoke_subagent`. OS-level process sandboxing is tracked in [#133][Issue 133].

## File and Concept Mapping

| OpenCode                    | `oxide-code` (`ox`)                                               | Notes                                                                         |
| --------------------------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `AGENTS.md`                 | Layered `AGENTS.md`                                               | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/` |
| `opencode.json`             | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml`             | Strictly read-only TOML with per-kind drop-in directories                     |
| Custom agents and Plan mode | `[profiles.<name>]` or `profiles/<name>.md`                       | Set `read_only = true` to strip `write`, `edit`, and `bash`                   |
| Custom commands             | `SKILL.md` with `user_invocable: true` or plugin `command/invoke` | Exposed as `/<name>` slash commands in the TUI                                |
| Skills (`SKILL.md`)         | `.agents/skills/` or `.ox/skills/`                                | Deterministic `on_files` / `on_tools` matchers and `load_skill`               |
| MCP servers                 | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin] | Deferred tool schemas enabled by default                                      |
| Bun / Effect-TS plugins     | `[[plugins]]` over `ox-protocol` v1                               | Out-of-process stdio NDJSON-RPC 2.0 in any language                           |
| `/undo`                     | `/rewind` and `/fork`                                             | Non-destructive SQLite session history                                        |

## Step-by-Step Migration

### 1. Translate `opencode.json` to `config.toml`

Define your OpenAI-compatible gateway or direct providers and a `plan` profile in `$XDG_CONFIG_HOME/ox/config.toml` (see [Configuration]):

```toml
default_model = "sonnet"

[providers.gateway]
wire = "openai"
base_url = "https://gateway.example.com/v1"
api_key_file = "/path/to/gateway.key"

[models.sonnet]
provider = "gateway"
model = "claude-sonnet-5-5"

[profiles.plan]
description = "Read-only architecture and planning mode"
read_only = true
tools = ["read", "load_skill"]
max_turns = 16
```

Run `ox --profile plan` for read-only planning sessions, or invoke `plan` as a subagent from an interactive session.

### 2. Move MCP Servers and Skills

Place MCP server definitions in `$XDG_CONFIG_HOME/ox/mcp.toml` or trusted `.ox/mcp.toml` (see [MCP Plugin]). Existing `AGENTS.md` and `SKILL.md` files carry over with minimal frontmatter adjustments (see [Skills]).

## For Plugin Authors

OpenCode plugins run in-process on Bun and Effect-TS. Community reports document breaking API shifts from v1 to v2 (`opencode#48365`), hot-reload memory leaks (`opencode#66944`), disconnected hook events (`opencode#7006`, `#14808`), and proxy failures during runtime `npm` installs (`opencode#21098`).

In `ox`, plugins are standalone executables speaking [`ox-protocol`][Plugin Protocol] over stdio:

- **Decoupled runtime and packaging**: Ship a prebuilt binary, Nix package, or script in any language with no host runtime coupling or runtime package installs.
- **One wire contract for official and third-party plugins**: Tools, commands, hooks, prompt sections, compaction, and ANSI SGR views use the same JSON-RPC methods as `ox`'s official plugins (see [Building Plugins]).
- **Uniform host enforcement**: Plugin tools and hooks run under host `timeout_ms`, cancellation (`$/cancelRequest`), and permission gates.

[Building Plugins]: ../building-plugins.md
[Configuration]: ../../reference/core/configuration.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Project Trust]: ../../reference/core/trust.md
[Skills]: ../../reference/extensions/skills.md
[Subagents]: ../../reference/extensions/subagents.md
