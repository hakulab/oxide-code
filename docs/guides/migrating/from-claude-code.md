---
title: Migrating from Claude Code
description: Move from Claude Code to oxide-code with file mappings, hook and MCP migration steps, and plugin architecture comparisons.
sidebar:
  order: 2
---

This guide covers switching from Claude Code (`anthropics/claude-code`) to `oxide-code` (`ox`), including the pain points `ox` resolves, what stays different, concrete file mappings, and how to port hooks, MCP servers, and extensions.

## Why Switch

- **Minimal native footprint**: `ox` ships as a `12.92 MiB` stripped Rust binary (`5.62 ms` median `--version` startup, `13.72 MiB` idle PTY RSS on 2026-12-11) compared to Claude Code's `393.29 MiB` bundled Bun executable (`13.99 ms` startup), avoiding the multi-GB memory leaks (`claude-code#67433`, `#24644`) and TUI flicker (`claude-code#769`, `#826`) reported in long sessions.
- **Read-only, symlink-safe configuration**: `ox` reads layered TOML under `$XDG_CONFIG_HOME/ox/` and follows symlinks without writing back to configuration files, avoiding the `EROFS` failures and deleted symlinks reported on Nix and Home Manager setups (`claude-code#78162`, `#88307`).
- **Deterministic instructions and skills**: `ox` loads layered `AGENTS.md` natively (avoiding `CLAUDE.md` lock-in, `claude-code#6235`) and triggers `SKILL.md` files deterministically via `activation: always`, `on_files` / `on_tools` matchers, explicit `/<name>` invocation, or `load_skill` (avoiding heuristic auto-trigger misses, `claude-code#30387`).
- **Deferred MCP schemas by default**: `ox-plugin-mcp` sets `defer_tools = true` out of the box, sending only a compact tool index until the model calls `load_tool_schemas` and avoiding the 30% to 50% startup context tax of eager MCP schemas (`claude-code#49593`).
- **Native ACP and enterprise TLS**: `ox acp` speaks Agent Client Protocol natively (`claude-code#6686`), and `[providers.<name>]` supports `extra_ca_certs`, `no_proxy`, `base_url`, and `auth_command` for corporate gateways (`claude-code#55760`).
- **Bounded, fail-closed hooks**: Every `[[hooks]]` entry enforces parent `timeout_ms` (`claude-code#85250`) and explicit `on_error = "allow" | "block"`, and `ox-plugin-guard` provides declarative `prompt` and `agent` guard hooks outside `ox-core`.

## Honest Tradeoffs

- **No compatibility shim in `ox-core`**: Claude Code plugins, marketplaces, and `.claude/settings.json` hooks do not load directly in `ox-core`. An optional out-of-process compatibility bridge plugin is tracked in [#1459][Issue 1459].
- **No Anthropic subscription OAuth**: `ox` uses explicit API keys (`api_key`, `api_key_file`, or `auth_command`) across Anthropic, OpenAI, and Google wires.
- **Roadmap features still in progress**: OS-level sandboxing ([#133][Issue 133]), an auto-mode permission classifier ([#999][Issue 999]), and `/btw` ephemeral side questions plus agent teams ([#1474][Issue 1474]) are planned work.

## File and Concept Mapping

| Claude Code                      | `oxide-code` (`ox`)                                                  | Notes                                                                                 |
| -------------------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `CLAUDE.md`                      | `AGENTS.md`                                                          | Layered across `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`      |
| `.claude/rules/*.md`             | `SKILL.md` with `on_files` / `on_tools`                              | Deterministic glob matching before tool execution                                     |
| `.claude/skills/<name>/SKILL.md` | `.ox/skills/<name>/SKILL.md` or `.agents/skills/<name>/SKILL.md`     | Also discovered in `$XDG_CONFIG_HOME/ox/skills/` and `package_roots`                  |
| `.claude/commands/*.md`          | `SKILL.md` with `user_invocable: true`                               | Exposed as `/<name>` slash commands in the TUI                                        |
| `.claude/agents/<name>.md`       | `.ox/profiles/<name>.md` or `$XDG_CONFIG_HOME/ox/profiles/<name>.md` | Shared by `ox --profile` and `invoke_subagent`                                        |
| `~/.claude/settings.json`        | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml`                | Strictly read-only TOML, with trust state stored in `$XDG_STATE_HOME/ox/trusted.toml` |
| Command hooks (`settings.json`)  | `[[hooks]]` in `config.toml` or `hooks/<name>.toml`                  | Same exit `0` / exit `2` and `hookSpecificOutput` convention                          |
| Prompt / agent hooks             | `guard.toml` via [`ox-plugin-guard`][Guard Plugin]                   | Auto-enabled when `.ox/guard.toml` or `$XDG_CONFIG_HOME/ox/guard.toml` exists         |
| `.mcp.json`                      | `.ox/mcp.json` or `.ox/mcp.toml` via [`ox-plugin-mcp`][MCP Plugin]   | Accepts Claude Code's `mcpServers` JSON key verbatim                                  |
| Statusline script                | `[statusline]` (`ox-plugin-statusline` or `command`)                 | Receives enriched `StatusLineInput` JSON on stdin or RPC                              |
| Project `MEMORY.md`              | `[memory]` (`global` or `local`)                                     | Bounded index injected into the `memory` prompt section                               |

## Step-by-Step Migration

### 1. Configure an Anthropic Provider

Create `$XDG_CONFIG_HOME/ox/config.toml`:

```toml
default_model = "claude"

[providers.anthropic]
wire = "anthropic"
api_key_file = "/path/to/anthropic.key"

[models.claude]
provider = "anthropic"
model = "claude-sonnet-5-5"
```

### 2. Move Instructions, Rules, and Subagents

Rename or symlink `CLAUDE.md` to `AGENTS.md` at the repository root (and place user-global instructions at `$XDG_CONFIG_HOME/ox/AGENTS.md`). Convert path-scoped `.claude/rules/` files into `SKILL.md` files with `on_files` globs, and convert `.claude/agents/<name>.md` into `profiles/<name>.md` (see [Skills] and [Subagents]):

```markdown
---
name: reviewer
description: Read-only code reviewer
model: claude
read_only: true
tools: ['read', 'load_skill']
max_turns: 16
---

Review the diff for correctness, edge cases, and missing tests.
```

### 3. Reuse `.mcp.json`

`ox-plugin-mcp` reads JSON files using the top-level `mcpServers` key, so you can copy `.mcp.json` directly to `.ox/mcp.json` (trusted workspace) or `$XDG_CONFIG_HOME/ox/mcp.json`. `ox` auto-enables `ox-plugin-mcp` when that file is present and defers tool schemas by default.

### 4. Port Command and Guard Hooks

Command hooks keep the familiar stdin JSON payload, exit `2` block behavior, and `hookSpecificOutput` JSON response (see [Command Hooks]):

```toml
[[hooks]]
event = "PreToolUse"
matchers = ["bash"]
command = ["/path/to/check-bash.sh"]
timeout_ms = 5000
on_error = "block"
```

For LLM-evaluated prompt or agent hooks, add `$XDG_CONFIG_HOME/ox/guard.toml` (or `.ox/guard.toml`):

```toml
[[rules]]
name = "verify-tests"
event = "Stop"
kind = "prompt"
on_error = "allow"
prompt = "Return {\"ok\": false, \"reason\": \"...\"} if tests were not run after edits. Last message: {{last_assistant_message}}"
```

## For Plugin and Hook Authors

Claude Code splits extensibility across shell hooks (where one invalid matcher can silently disable hooks, `claude-code#75071`, and `marketplace.json` errors can break discovery, `claude-code#35210`), MCP servers, and in-process JavaScript mods.

In `ox`, third-party extensions run as standalone executables over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Process isolation and language freedom**: Write plugins in any language, and rely on the host to route stderr lines to `$XDG_STATE_HOME/ox/logs/ox.log` without corrupting the terminal.
- **Unified capability manifest**: One process can register tools, slash commands, `hook/invoke` handlers, prompt sections, and ANSI SGR fullscreen views (see [Building Plugins]).
- **Declarative distribution**: Bundle plugins, skills, profiles, hooks, and `AGENTS.md` into a directory and include it in `package_roots` without a centralized marketplace manifest (see [Configuration]).

[Building Plugins]: ../building-plugins.md
[Command Hooks]: ../../reference/extensions/hooks.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 999]: https://github.com/hakulab/oxide-code/issues/999
[Issue 1459]: https://github.com/hakulab/oxide-code/issues/1459
[Issue 1474]: https://github.com/hakulab/oxide-code/issues/1474
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Skills]: ../../reference/extensions/skills.md
[Subagents]: ../../reference/extensions/subagents.md
