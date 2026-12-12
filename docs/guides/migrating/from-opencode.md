---
title: Migrating from OpenCode
description: Move from OpenCode (and Oh-My-OpenAgent / OMO) to oxide-code with config mappings, read-only profiles, and plugin comparisons.
sidebar:
  order: 5
---

This guide covers switching from OpenCode (`anomalyco/opencode`) and Oh-My-OpenAgent (`code-yeongyu/oh-my-openagent`, `OMO`) to `oxide-code` (`ox`).

## Why Switch

- **Bounded memory and clean storage**: `ox` runs as a compact native Rust binary with low idle memory usage (see [Performance]).

  - Avoids the [multi-GB memory leaks][opencode-16697] and [multi-gigabyte database growth][opencode-33356] reported in long-lived OpenCode sessions.

- **XDG-clean, read-only TOML configuration**: `ox` reads layered TOML files under `$XDG_CONFIG_HOME/ox/` without writing back to configuration paths.

  - Avoids [installing `node_modules` inside `~/.config`][opencode-27786] and [runtime `npm` installs that fail behind corporate proxies][opencode-21098].

- **Predictable prompt sections and deferred MCP**: `SystemPromptBuilder` assembles deterministic named sections for stable prompt caching.

  - Avoids [per-turn prompt re-globbing and live-date cache invalidation][hn-48978112].
  - `ox-plugin-mcp` sets `defer_tools = true` by default so unused MCP tool schemas stay out of every request until loaded.

- **Explicit trust and permission gating**: Project-local instructions, skills, profiles, guard rules, and MCP configs require explicit workspace trust in `$XDG_STATE_HOME/ox/trusted.toml` or `--trust` (see [Project Trust]).

- **Controlled subagent delegation for OMO users**: Define explicit `AgentProfile` roles with strict guardrails (see [Subagents]).

  - Cap delegation with `read_only`, `tools` allowlists, `max_turns`, and `AgentSpawner`'s `max_depth` limit to avoid runaway orchestration token burn.

## File and Concept Mapping

| OpenCode                    | `oxide-code` (`ox`)                                               | Notes                                                                         |
| --------------------------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `opencode.json`             | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml`             | Strictly read-only TOML with per-kind drop-in directories                     |
| `AGENTS.md`                 | Layered `AGENTS.md`                                               | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/` |
| Skills (`SKILL.md`)         | `.agents/skills/` or `.ox/skills/`                                | Deterministic `on-files` / `on-tools` matchers and `load_skill`               |
| Custom commands             | `SKILL.md` with `user-invocable: true` or plugin `command/invoke` | Exposed as `/<name>` slash commands in the TUI                                |
| Custom agents and Plan mode | `[profiles.<name>]` or `profiles/<name>.md`                       | Set `read_only = true` to strip `write`, `edit`, and `bash`                   |
| MCP servers                 | `.ox/mcp.toml` / `.ox/mcp.json` via [`ox-plugin-mcp`][MCP Plugin] | Deferred tool schemas enabled by default                                      |
| Bun / Effect-TS plugins     | `[[plugins]]` over `ox-protocol` v1                               | Out-of-process stdio NDJSON-RPC 2.0 in any language                           |
| `/undo`                     | `/rewind`, `/fork`, `/side`, and `/btw`                           | Non-destructive SQLite session history and side-chat workflows                |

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

## For Plugin and Extension Authors

OpenCode plugins run in-process on Bun and Effect-TS. Community reports document [breaking API shifts across major versions][opencode-48365], [hot-reload memory leaks][opencode-66944], [disconnected hook events][opencode-7006], and [proxy failures during runtime `npm` installs][opencode-21098].

In `ox`, plugins are standalone executables speaking [`ox-protocol`][Plugin Protocol] over stdio:

- **Decoupled runtime and packaging**: Ship a prebuilt binary, Nix package, or script in any language.

  - Avoids host runtime coupling and runtime package installs behind corporate proxies.

- **One wire contract for official and third-party plugins**: Tools, commands, hooks, prompt sections, compaction, and ANSI SGR views use the same JSON-RPC methods as `ox`'s official plugins (see [Building Plugins]).

- **Uniform host enforcement**: Plugin tools and hooks run under host `timeout_ms`, cancellation (`$/cancelRequest`), and permission gates.

[Building Plugins]: ../building-plugins.md
[Configuration]: ../../reference/core/configuration.md
[hn-48978112]: https://news.ycombinator.com/item?id=48978112
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[opencode-16697]: https://github.com/anomalyco/opencode/issues/16697
[opencode-21098]: https://github.com/anomalyco/opencode/issues/21098
[opencode-27786]: https://github.com/anomalyco/opencode/issues/27786
[opencode-33356]: https://github.com/anomalyco/opencode/issues/33356
[opencode-48365]: https://github.com/anomalyco/opencode/issues/48365
[opencode-66944]: https://github.com/anomalyco/opencode/issues/66944
[opencode-7006]: https://github.com/anomalyco/opencode/issues/7006
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Project Trust]: ../../reference/core/trust.md
[Skills]: ../../reference/extensions/skills.md
[Subagents]: ../../reference/extensions/subagents.md
