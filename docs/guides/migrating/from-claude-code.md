---
title: Migrating from Claude Code
description: Move from Claude Code to oxide-code with file mappings, hook and MCP migration steps, and plugin architecture comparisons.
sidebar:
  order: 2
---

This guide covers switching from Claude Code (`anthropics/claude-code`) to `oxide-code` (`ox`), including the pain points `ox` resolves, concrete file mappings, and how to port hooks, MCP servers, and extensions.

## Why Switch

- **Compact native footprint and TUI stability**: `ox` compiles to a stripped native Rust binary with low idle memory usage (see [Performance]).

  - Avoids the [multi-GB memory leaks][claude-code-67433] and [long-session growth][claude-code-24644] reported in Claude Code's bundled Bun executable.
  - Renders terminal frames cleanly without the [TUI flicker][claude-code-769] reported in interactive sessions.

- **Read-only, symlink-safe configuration**: `ox` reads layered TOML under `$XDG_CONFIG_HOME/ox/` and never writes back to configuration files.

  - Follows symlinks cleanly without hitting [`EROFS` errors][claude-code-78162] or [deleted symlinks][claude-code-88307] on Nix and Home Manager setups.
  - Stores workspace trust approvals separately in `$XDG_STATE_HOME/ox/trusted.toml`.

- **Deterministic instructions and skills**: `ox` loads layered `AGENTS.md` natively without [`CLAUDE.md` lock-in][claude-code-6235].

  - Triggers `SKILL.md` files deterministically via `activation: always`, `on-files` / `on-tools` matchers, explicit `/<name>` invocation, or `load_skill`, avoiding [heuristic auto-trigger misses][claude-code-30387].

- **Deferred MCP schemas by default**: `ox-plugin-mcp` sets `defer_tools = true` out of the box.

  - Sends only a compact tool index until the model calls `load_tool_schemas`, avoiding the [startup context tax of eager MCP schemas][claude-code-49593].

- **Native ACP and enterprise TLS**: `ox` integrates with editors and corporate gateways out of the box.

  - `ox acp` speaks Agent Client Protocol natively (tracked as a [missing capability in Claude Code][claude-code-6686]).
  - `[providers.<name>]` supports `extra_ca_certs`, `no_proxy`, `base_url`, and `auth_command` for [corporate proxies and custom CAs][claude-code-55760].

- **Bounded, fail-closed hooks and side-chat workflows**: Lifecycle hooks and session controls stay predictable under load.

  - Every `[[hooks]]` entry enforces parent `timeout_ms` (avoiding [hung hooks][claude-code-85250]) and explicit `on_error = "allow" | "block"`.
  - `ox-plugin-guard` provides declarative `prompt` and `agent` guard hooks outside `ox-core`, and the TUI includes `/btw` ephemeral side questions, `/side` branches, `/fork`, and `/rewind` (see [Commands]).

## File and Concept Mapping

| Claude Code                      | `oxide-code` (`ox`)                                                  | Notes                                                                                 |
| -------------------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `~/.claude/settings.json`        | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml`                | Strictly read-only TOML, with trust state stored in `$XDG_STATE_HOME/ox/trusted.toml` |
| `CLAUDE.md`                      | `AGENTS.md`                                                          | Layered across `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`      |
| `.claude/rules/*.md`             | `SKILL.md` with `on-files` / `on-tools`                              | Deterministic glob matching before tool execution                                     |
| `.claude/skills/<name>/SKILL.md` | `.ox/skills/<name>/SKILL.md` or `.agents/skills/<name>/SKILL.md`     | Also discovered in `$XDG_CONFIG_HOME/ox/skills/` and `package_roots`                  |
| `.claude/commands/*.md`          | `SKILL.md` with `user-invocable: true`                               | Exposed as `/<name>` slash commands in the TUI                                        |
| `.claude/agents/<name>.md`       | `.ox/profiles/<name>.md` or `$XDG_CONFIG_HOME/ox/profiles/<name>.md` | Shared by `ox --profile` and `invoke_subagent`                                        |
| Command hooks (`settings.json`)  | `[[hooks]]` in `config.toml` or `hooks/<name>.toml`                  | Same exit `0` / exit `2` and `hookSpecificOutput` convention                          |
| Prompt / agent hooks             | `guard.toml` via [`ox-plugin-guard`][Guard Plugin]                   | Auto-enabled when `.ox/guard.toml` or `$XDG_CONFIG_HOME/ox/guard.toml` exists         |
| `.mcp.json`                      | `.ox/mcp.json` or `.ox/mcp.toml` via [`ox-plugin-mcp`][MCP Plugin]   | Accepts Claude Code's `mcpServers` JSON key verbatim                                  |
| Statusline script                | `[statusline]` (`ox-plugin-statusline` or `command`)                 | Receives enriched `StatusLineInput` JSON on stdin or RPC                              |
| `/btw` and session rewind        | `/btw`, `/side`, `/fork`, and `/rewind`                              | Ephemeral side questions, named side branches, and non-destructive SQLite history     |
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

Rename or symlink `CLAUDE.md` to `AGENTS.md` at the repository root (and place user-global instructions at `$XDG_CONFIG_HOME/ox/AGENTS.md`). Convert path-scoped `.claude/rules/` files into `SKILL.md` files with `on-files` globs, and convert `.claude/agents/<name>.md` into `profiles/<name>.md` (see [Skills] and [Subagents]):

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

## For Plugin and Extension Authors

Claude Code splits extensibility across shell hooks (where [one invalid matcher can silently disable hooks][claude-code-75071] and [`marketplace.json` errors can break discovery][claude-code-35210]), MCP servers, and in-process JavaScript mods.

In `ox`, third-party extensions run as standalone executables over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Process isolation and language freedom**: Ship extensions in any language without coupling to host internals.

  - Host logs capture plugin stderr in `$XDG_STATE_HOME/ox/logs/ox.log` so diagnostics never corrupt the terminal.
  - A crashing plugin terminates only its own child process.

- **Unified capability manifest**: One executable can register multiple extension surfaces (see [Building Plugins]).

  - Expose tools, slash commands, `hook/invoke` handlers, prompt sections, and ANSI SGR fullscreen views through one JSON-RPC protocol.

- **Declarative distribution**: Bundle plugins, skills, profiles, hooks, and `AGENTS.md` into a directory and include it in `package_roots` without a centralized marketplace manifest (see [Configuration]).

[Building Plugins]: ../building-plugins.md
[claude-code-24644]: https://github.com/anthropics/claude-code/issues/24644
[claude-code-30387]: https://github.com/anthropics/claude-code/issues/30387
[claude-code-35210]: https://github.com/anthropics/claude-code/issues/35210
[claude-code-49593]: https://github.com/anthropics/claude-code/issues/49593
[claude-code-55760]: https://github.com/anthropics/claude-code/issues/55760
[claude-code-6235]: https://github.com/anthropics/claude-code/issues/6235
[claude-code-6686]: https://github.com/anthropics/claude-code/issues/6686
[claude-code-67433]: https://github.com/anthropics/claude-code/issues/67433
[claude-code-75071]: https://github.com/anthropics/claude-code/issues/75071
[claude-code-769]: https://github.com/anthropics/claude-code/issues/769
[claude-code-78162]: https://github.com/anthropics/claude-code/issues/78162
[claude-code-85250]: https://github.com/anthropics/claude-code/issues/85250
[claude-code-88307]: https://github.com/anthropics/claude-code/issues/88307
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Skills]: ../../reference/extensions/skills.md
[Subagents]: ../../reference/extensions/subagents.md
