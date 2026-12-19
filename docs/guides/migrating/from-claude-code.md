---
title: Migrating from Claude Code
description: Move from Claude Code to oxide-code with file mappings, agent-driven migration, and plugin architecture comparisons.
sidebar:
  order: 2
---

This guide covers switching from [Claude Code] to `oxide-code` (`ox`), including the everyday pain points `ox` resolves, file and concept mappings, and how to migrate automatically with a project-scope agent skill.

## Why Switch

### Open Runtime & Prompt Fidelity

`ox` sends explicit model, reasoning-effort, and system-prompt parameters without hidden rewrites. This avoids:

- April 2026 postmortem regressions: [reasoning-effort drops][claude-code-42796], [thinking-cache wipes][claude-code-46588], and [verbosity caps][claude-code-50513]
- `v2.1.88` source-map leak: [user-frustration regexes and fake tool injection][hn-47584540]
- [Ignored `CLAUDE.md` instructions][claude-code-26160] and [skipped skill rules][claude-code-107147]

### Zero Telemetry & Provider Freedom

`ox` collects no telemetry and talks directly to any OpenAI, Anthropic, or Google API endpoint. This avoids:

- `DISABLE_TELEMETRY=1` gating [1M context][claude-code-58383] and [preview features][claude-code-34178]
- [User emails leaked in `User-Agent`][claude-code-107757] (which prompted forks like [claude-private][claude-private])
- [Sudden Max-plan quota walls][claude-code-16157] and [unexplained account bans][claude-code-5088]

### Prompt Caching & Native Memory

`ox` compiles to a stripped native Rust binary with deterministic named system prompt sections (see [Performance]). This avoids:

- [Prompt-cache TTL drops][claude-code-46829] and [full cache rebuilds on `--resume`][claude-code-34629]
- [Multi-GB memory leaks][claude-code-67433] and [long-session RAM growth][claude-code-24644] in bundled Bun

### Customizable Compaction

`ox` delegates compaction to the replaceable [`ox-plugin-compaction`][Compaction Plugin] plugin with non-destructive SQLite epochs and on-disk instruction refresh. This avoids:

- Hardcoded, non-customizable auto-compaction [prompts][claude-code-13043], [strategies][claude-code-27461], and [flows][claude-code-25528] in a closed binary
- [Silent idle compaction discarding working context][claude-code-98747] and [lost subagent outputs][claude-code-32099]

### Clean XDG State & Predictable Permissions

`ox` separates read-only TOML config (`$XDG_CONFIG_HOME/ox/`) from trust state (`$XDG_STATE_HOME/ox/trusted.toml`) and SQLite sessions (`$XDG_DATA_HOME/ox/sessions.db`), executing `[[hooks]]` command hooks directly in the host and evaluating declarative `guard.toml` rules (including the opt-in `[auto_classifier]` preset) via [`ox-plugin-guard`][Guard Plugin]. This avoids:

- Mutable `~/.claude.json` [bloat][claude-code-5024], [parallel-write corruption][claude-code-29217], and [wiped `mcpServers`][claude-code-73590]
- [Deleted symlinks][claude-code-88307] and [`EROFS` errors][claude-code-78162] on Nix / Home Manager, [hook bricking on invalid matchers][claude-code-75071], and [TUI flicker][claude-code-769]
- Overly defensive server-side auto-mode: [121/149 benign denials][claude-code-104811], overriding [`allow` rules][claude-code-64128] and [user approvals][claude-code-104794] with [hard denies][claude-code-92279]
- [Mid-session permission amnesia][claude-code-19062], [subagent `WebFetch` ignoring allow rules][claude-code-80621], and plaintext approved commands saved in `.claude/settings.local.json`

### Deferred MCP, Native ACP & Corporate TLS

`ox-plugin-mcp` defers tool schemas (`defer_tools = true`), `ox acp` speaks ACP natively, and `[[hooks]]` enforce `timeout_ms`, defaulting to fail-open (`on_error = "allow"`) unless `on_error = "block"` is configured on blocking-capable events.

- Remote Streamable HTTP MCP servers configure `url` alongside corporate TLS and bearer-token settings (see [`ox-plugin-mcp`][MCP Plugin]), avoiding the proxy and CA failures seen when [`NODE_EXTRA_CA_CERTS` is ignored][claude-code-55760].
- Planned: remote MCP OAuth 2.1[^mcp-oauth] and OS-level tool sandboxing[^sandbox].

## File and Concept Mapping

Each Claude Code surface maps onto one of `ox`'s orthogonal primitives or out-of-process plugins (see [Architectural Principles]).

| Claude Code                                  | `oxide-code` (`ox`)                                                                                  | Notes                                                                                                                                                                                                                        |
| -------------------------------------------- | ---------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `~/.claude/settings.json` / `~/.claude.json` | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml` ([Configuration])                              | Strictly read-only TOML, with trust in `$XDG_STATE_HOME/ox/trusted.toml` and sessions in `sessions.db`                                                                                                                       |
| `CLAUDE.md`                                  | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])                                  | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`                                                                                                                                                |
| `.claude/rules/*.md`                         | `SKILL.md` with `on-files` / `on-tools` ([Skills])                                                   | Deterministic glob matching before tool execution                                                                                                                                                                            |
| `.claude/skills/<name>/SKILL.md`             | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                          | Also discovered in `$XDG_CONFIG_HOME/ox/skills/` and `package_roots`                                                                                                                                                         |
| `.claude/commands/*.md`                      | `SKILL.md` with `user-invocable: true` ([Skills])                                                    | Exposed as `/<name>` slash commands in the TUI                                                                                                                                                                               |
| `.claude/agents/<name>.md`                   | `.ox/profiles/<name>.md` or `$XDG_CONFIG_HOME/ox/profiles/<name>.md` ([Subagents])                   | Shared by `ox --profile` and `invoke_subagent`                                                                                                                                                                               |
| Command hooks (`settings.json`)              | `[[hooks]]` in `config.toml` or `hooks/<name>.toml` ([Command Hooks])                                | Same exit `0` / exit `2` and `hookSpecificOutput` convention                                                                                                                                                                 |
| Prompt / agent hooks                         | `guard.toml` via [`ox-plugin-guard`][Guard Plugin]                                                   | Auto-enabled when `$XDG_CONFIG_HOME/ox/guard.toml` or a trusted `<workdir>/.ox/guard.toml` exists                                                                                                                            |
| `.mcp.json`                                  | `.ox/mcp.json` or `.ox/mcp.toml` via [`ox-plugin-mcp`][MCP Plugin]                                   | Accepts Claude Code's `mcpServers` JSON key verbatim with `defer_tools = true`                                                                                                                                               |
| `WebSearch` / `WebFetch`                     | External web plugins[^web-tools]                                                                     | Keeps network search and fetch outside the core via minimal provider passthrough                                                                                                                                             |
| Statusline script                            | `[statusline]` via [`ox-plugin-statusline`][Statusline Plugin] or `command` ([Statusline])           | Receives enriched statusline JSON on stdin or RPC                                                                                                                                                                            |
| `/btw`, rewind, and `MEMORY.md`              | `/btw`, `/side`, `/fork`, `/rewind` ([Commands], [Sessions]) and [`ox-plugin-memory`][Memory Plugin] | In-place `/rewind` (`Enter` deletes the selected turn and later rows, `f` forks non-destructively), non-destructive compaction epochs, planned file snapshots[^snapshots], and multi-harness memory (`hakulab/agent-memory`) |

## Migrate with an Agent Skill

Run `/migrate-from-claude-code` (`.agents/skills/migrate-from-claude-code/SKILL.md`) inside a clone of `oxide-code` to scan and incrementally migrate your local Claude Code configs, rules, skills, commands, agents, hooks, MCP definitions, and session transcripts. See [Migrate with an Agent Skill][migrate-skill] for setup and workflow details.

## For Plugin and Extension Authors

Claude Code splits extensibility across shell hooks (where [one invalid matcher can silently disable hooks][claude-code-75071] and [`marketplace.json` errors can break discovery][claude-code-35210]), MCP servers, and in-process JavaScript mods.

In `ox`, third-party extensions run as standalone executables over the [plugin protocol][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Process isolation and language freedom**: Ship extensions in any language without coupling to host internals. Host logs capture plugin stderr in `$XDG_STATE_HOME/ox/logs/ox.log` so diagnostics never corrupt the terminal, and a crashing plugin terminates only its own child process.
- **Unified capability manifest**: Expose tools, slash commands, `hook/invoke` handlers, prompt sections, and ANSI SGR fullscreen views from a single executable over one JSON-RPC protocol (see [Building Plugins]).
- **Declarative distribution**: Bundle plugins, skills, profiles, hooks, and `AGENTS.md` into a directory and include it in `package_roots` without a centralized marketplace manifest (see [Configuration]). An official Claude Code compatibility bridge plugin[^claude-bridge] is also planned for teams migrating existing hooks and plugins incrementally.

[^claude-bridge]: Planned official Claude Code compatibility bridge plugin for hooks and plugins, tracked in [#1459][Issue 1459].

[^mcp-oauth]: Planned remote MCP OAuth 2.1, pagination caps, and auto-reconnect in `ox-plugin-mcp`, tracked in [#1494][Issue 1494].

[^sandbox]: Planned OS-level sandboxing for bash and file tools, tracked in [#133][Issue 133].

[^snapshots]: Planned pre-edit file snapshots so `/rewind` can restore workspace files alongside transcript state, tracked in [#292][Issue 292].

[^web-tools]: Planned web search and web fetch external plugins, tracked in [#309][Issue 309].

[Architectural Principles]: ../../architecture/principles.md
[Building Plugins]: ../building-plugins.md
[Claude Code]: https://github.com/anthropics/claude-code
[claude-code-769]: https://github.com/anthropics/claude-code/issues/769
[claude-code-5024]: https://github.com/anthropics/claude-code/issues/5024
[claude-code-5088]: https://github.com/anthropics/claude-code/issues/5088
[claude-code-13043]: https://github.com/anthropics/claude-code/issues/13043
[claude-code-16157]: https://github.com/anthropics/claude-code/issues/16157
[claude-code-19062]: https://github.com/anthropics/claude-code/issues/19062
[claude-code-24644]: https://github.com/anthropics/claude-code/issues/24644
[claude-code-25528]: https://github.com/anthropics/claude-code/issues/25528
[claude-code-26160]: https://github.com/anthropics/claude-code/issues/26160
[claude-code-27461]: https://github.com/anthropics/claude-code/issues/27461
[claude-code-29217]: https://github.com/anthropics/claude-code/issues/29217
[claude-code-32099]: https://github.com/anthropics/claude-code/issues/32099
[claude-code-34178]: https://github.com/anthropics/claude-code/issues/34178
[claude-code-34629]: https://github.com/anthropics/claude-code/issues/34629
[claude-code-35210]: https://github.com/anthropics/claude-code/issues/35210
[claude-code-42796]: https://github.com/anthropics/claude-code/issues/42796
[claude-code-46588]: https://github.com/anthropics/claude-code/issues/46588
[claude-code-46829]: https://github.com/anthropics/claude-code/issues/46829
[claude-code-50513]: https://github.com/anthropics/claude-code/issues/50513
[claude-code-55760]: https://github.com/anthropics/claude-code/issues/55760
[claude-code-58383]: https://github.com/anthropics/claude-code/issues/58383
[claude-code-64128]: https://github.com/anthropics/claude-code/issues/64128
[claude-code-67433]: https://github.com/anthropics/claude-code/issues/67433
[claude-code-73590]: https://github.com/anthropics/claude-code/issues/73590
[claude-code-75071]: https://github.com/anthropics/claude-code/issues/75071
[claude-code-78162]: https://github.com/anthropics/claude-code/issues/78162
[claude-code-80621]: https://github.com/anthropics/claude-code/issues/80621
[claude-code-88307]: https://github.com/anthropics/claude-code/issues/88307
[claude-code-92279]: https://github.com/anthropics/claude-code/issues/92279
[claude-code-98747]: https://github.com/anthropics/claude-code/issues/98747
[claude-code-104794]: https://github.com/anthropics/claude-code/issues/104794
[claude-code-104811]: https://github.com/anthropics/claude-code/issues/104811
[claude-code-107147]: https://github.com/anthropics/claude-code/issues/107147
[claude-code-107757]: https://github.com/anthropics/claude-code/issues/107757
[claude-private]: https://github.com/ultrmgns/claude-private
[Command Hooks]: ../../reference/extensions/hooks.md
[Commands]: ../../reference/tui/commands.md
[Compaction Plugin]: ../../../plugins/ox-plugin-compaction/README.md
[Configuration]: ../../reference/core/configuration.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-47584540]: https://news.ycombinator.com/item?id=47584540
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 309]: https://github.com/hakulab/oxide-code/issues/309
[Issue 1459]: https://github.com/hakulab/oxide-code/issues/1459
[Issue 1494]: https://github.com/hakulab/oxide-code/issues/1494
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Memory Plugin]: https://github.com/hakulab/agent-memory
[migrate-skill]: index.md#migrate-with-an-agent-skill
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/plugins/protocol.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline]: ../../reference/tui/statusline.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
