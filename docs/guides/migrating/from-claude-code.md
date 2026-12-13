---
title: Migrating from Claude Code
description: Move from Claude Code to oxide-code with file mappings, agent-driven migration, and plugin architecture comparisons.
sidebar:
  order: 2
---

This guide covers switching from [Claude Code] to `oxide-code` (`ox`), including the everyday pain points `ox` resolves, file and concept mappings, and how to migrate automatically with a project-scope agent skill.

## Why Switch

- **Open runtime without silent prompt or reasoning regressions**: `ox` sends explicit model, reasoning-effort, and system-prompt parameters without hidden server-side or client-side rewrites. This avoids:

  - Closed-source regressions confirmed in Anthropic's April 2026 postmortem: [silent reasoning-effort drops][claude-code-42796], [per-turn thinking-cache wipes][claude-code-46588], and [verbosity-capping prompts][claude-code-50513]
  - The `v2.1.88` source-map leak exposing [user-frustration regexes and fake tool injection][hn-47584540]
  - [Ignored `CLAUDE.md` instructions][claude-code-26160] and [skipped skill rules][claude-code-107147]

- **Zero telemetry, no entitlement gating, and provider freedom**: `ox` collects no telemetry, never couples features to analytics flags, and talks directly to any OpenAI, Anthropic, or Google API endpoint. This avoids:

  - Punitive telemetry gating where `DISABLE_TELEMETRY=1` silently disables [1M context][claude-code-58383] and [preview features][claude-code-34178]
  - Outbound fetches [leaking user emails in `User-Agent`][claude-code-107757], which drove community telemetry-stripped forks like [claude-private][claude-private]
  - Single-vendor quota shocks such as [sudden Max-plan quota walls][claude-code-16157] and [unexplained account bans][claude-code-5088]

- **Stable prompt caching and bounded native memory**: `ox` compiles to a stripped native Rust binary with deterministic `SystemPromptBuilder` sections and low idle memory usage (see [Performance]). This avoids:

  - [Silent prompt-cache TTL drops][claude-code-46829] and [full cache rebuilds on `--resume`][claude-code-34629]
  - [Multi-GB memory leaks][claude-code-67433] and [long-session RAM growth][claude-code-24644] in Claude Code's bundled Bun executable

- **Customizable compaction, clean XDG state separation, and predictable permissions**: `ox` delegates compaction to the open, replaceable [`ox-plugin-compaction`][Compaction Plugin] plugin with non-destructive SQLite epochs and on-disk instruction refresh, enforces transparent declarative `[[hooks]]` and `guard.toml` rules (with a customizable auto-mode classifier planned[^auto-mode]), keeps read-only TOML config (`$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml`) separate from runtime trust state (`$XDG_STATE_HOME/ox/trusted.toml`) and SQLite sessions (`$XDG_DATA_HOME/ox/sessions.db`), and renders terminal frames cleanly. This avoids:

  - Dumping user preferences, per-project state, trust flags, MCP servers, caches, and history into one mutable `~/.claude.json` prone to [unbounded bloat][claude-code-5024], [concurrent-write corruption across parallel sessions][claude-code-29217], and [silently wiped user-scope `mcpServers`][claude-code-73590]
  - Hardcoded, non-customizable auto-compaction [prompts][claude-code-13043] and [strategies][claude-code-27461] ([with no way to customize the compaction flow][claude-code-25528]) in a closed-source binary users cannot patch without risking account enforcement
  - [Post-compaction instruction amnesia][claude-code-98747] and [lost subagent outputs on compaction][claude-code-32099]
  - [Deleted symlinks][claude-code-88307] and [`EROFS` errors][claude-code-78162] on Nix and Home Manager setups
  - [Silent hook bricking on invalid matchers][claude-code-75071] and [interactive TUI flicker][claude-code-769]
  - An overly defensive, non-customizable server-side auto-mode classifier that [false-positively blocks routine operations][claude-code-104811] (121 of 149 denials benign) and silently overrides [explicit `allow` rules][claude-code-64128] and [user approvals][claude-code-104794] with [un-overridable hard denies][claude-code-92279]
  - [Mid-session permission amnesia][claude-code-19062], [subagent `WebFetch` ignoring mid-session allow rules][claude-code-80621], and saving approved shell commands (along with any embedded plaintext secrets) verbatim into `.claude/settings.local.json`

- **Deferred MCP, native ACP, corporate TLS, and bounded fail-closed hooks**: `ox-plugin-mcp` sets `defer_tools = true` by default, `ox acp` speaks Agent Client Protocol natively, and every `[[hooks]]` entry enforces host-side `timeout_ms` and explicit `on_error = "allow" | "block"`.

  - Keeps startup context lean while supporting corporate TLS (`extra_ca_certs`, `no_proxy`, `base_url`, `auth_command`) and declarative `prompt` / `agent` guards via [`ox-plugin-guard`][Guard Plugin], avoiding corporate MITM proxies breaking MCP OAuth when [`NODE_EXTRA_CA_CERTS` is ignored][claude-code-55760].
  - Planned capabilities extend this boundary with remote MCP OAuth 2.1[^mcp-oauth] and OS-level tool sandboxing[^sandbox].

## File and Concept Mapping

Each Claude Code surface maps onto one of `ox`'s orthogonal primitives or out-of-process plugins (see [Architectural Principles]).

| Claude Code                                  | `oxide-code` (`ox`)                                                                                  | Notes                                                                                                         |
| -------------------------------------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `~/.claude/settings.json` / `~/.claude.json` | `$XDG_CONFIG_HOME/ox/config.toml` + `config.d/*.toml` ([Configuration])                              | Strictly read-only TOML, with trust in `$XDG_STATE_HOME/ox/trusted.toml` and sessions in `sessions.db`        |
| `CLAUDE.md`                                  | Layered `AGENTS.md` + `.ox/prompts/*.md` ([System Prompt Sections])                                  | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`                                 |
| `.claude/rules/*.md`                         | `SKILL.md` with `on-files` / `on-tools` ([Skills])                                                   | Deterministic glob matching before tool execution                                                             |
| `.claude/skills/<name>/SKILL.md`             | `.agents/skills/<name>/SKILL.md` or `.ox/skills/<name>/SKILL.md` ([Skills])                          | Also discovered in `$XDG_CONFIG_HOME/ox/skills/` and `package_roots`                                          |
| `.claude/commands/*.md`                      | `SKILL.md` with `user-invocable: true` ([Skills])                                                    | Exposed as `/<name>` slash commands in the TUI                                                                |
| `.claude/agents/<name>.md`                   | `.ox/profiles/<name>.md` or `$XDG_CONFIG_HOME/ox/profiles/<name>.md` ([Subagents])                   | Shared by `ox --profile` and `invoke_subagent`                                                                |
| Command hooks (`settings.json`)              | `[[hooks]]` in `config.toml` or `hooks/<name>.toml` ([Command Hooks])                                | Same exit `0` / exit `2` and `hookSpecificOutput` convention                                                  |
| Prompt / agent hooks                         | `guard.toml` via [`ox-plugin-guard`][Guard Plugin]                                                   | Auto-enabled when `.ox/guard.toml` or `$XDG_CONFIG_HOME/ox/guard.toml` exists                                 |
| `.mcp.json`                                  | `.ox/mcp.json` or `.ox/mcp.toml` via [`ox-plugin-mcp`][MCP Plugin]                                   | Accepts Claude Code's `mcpServers` JSON key verbatim with `defer_tools = true`                                |
| `WebSearch` / `WebFetch`                     | External web plugins[^web-tools]                                                                     | Keeps network search and fetch outside `ox-core` via minimal provider passthrough                             |
| Statusline script                            | `[statusline]` via [`ox-plugin-statusline`][Statusline Plugin] or `command` ([Statusline])           | Receives enriched `StatusLineInput` JSON on stdin or RPC                                                      |
| `/btw`, rewind, and `MEMORY.md`              | `/btw`, `/side`, `/fork`, `/rewind` ([Commands], [Sessions]) and [`ox-plugin-memory`][Memory Plugin] | Non-destructive SQLite history (file snapshots[^snapshots]) and multi-harness memory (`hakulab/agent-memory`) |

## Migrate with an Agent Skill

You do not need to migrate from Claude Code by hand. Install `ox` (see [Getting Started]), clone `oxide-code`, run Claude Code (or `ox`) inside this repository, and invoke the project-scope skill `/migrate-from-claude-code` (`.agents/skills/migrate-from-claude-code/SKILL.md`).

The skill scans your local Claude Code configs, rules, skills, commands, agents, hooks, MCP definitions, and session transcripts, presents a concise migration plan for confirmation before writing any file, and migrates supported items on your behalf. Unsupported items are reported with tracking issues so you can re-run `/migrate-from-claude-code` incrementally after future `ox` releases or local config changes without clobbering existing `ox` customizations.

## For Plugin and Extension Authors

Claude Code splits extensibility across shell hooks (where [one invalid matcher can silently disable hooks][claude-code-75071] and [`marketplace.json` errors can break discovery][claude-code-35210]), MCP servers, and in-process JavaScript mods.

In `ox`, third-party extensions run as standalone executables over [`ox-protocol`][Plugin Protocol] (stdio newline-delimited JSON-RPC 2.0):

- **Process isolation and language freedom**: Ship extensions in any language without coupling to host internals.

  - Host logs capture plugin stderr in `$XDG_STATE_HOME/ox/logs/ox.log` so diagnostics never corrupt the terminal.
  - A crashing plugin terminates only its own child process.

- **Unified capability manifest**: One executable can register multiple extension surfaces (see [Building Plugins]).

  - Expose tools, slash commands, `hook/invoke` handlers, prompt sections, and ANSI SGR fullscreen views through one JSON-RPC protocol.

- **Declarative distribution**: Bundle plugins, skills, profiles, hooks, and `AGENTS.md` into a directory and include it in `package_roots` without a centralized marketplace manifest (see [Configuration]). An official Claude Code compatibility bridge plugin[^claude-bridge] is also planned for teams migrating existing hooks and plugins incrementally.

[^auto-mode]: Planned auto-mode small-model permission classifier, tracked in [#999][Issue 999].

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
[Getting Started]: ../getting-started.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[hn-47584540]: https://news.ycombinator.com/item?id=47584540
[Issue 133]: https://github.com/hakulab/oxide-code/issues/133
[Issue 292]: https://github.com/hakulab/oxide-code/issues/292
[Issue 309]: https://github.com/hakulab/oxide-code/issues/309
[Issue 999]: https://github.com/hakulab/oxide-code/issues/999
[Issue 1459]: https://github.com/hakulab/oxide-code/issues/1459
[Issue 1494]: https://github.com/hakulab/oxide-code/issues/1494
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Memory Plugin]: https://github.com/hakulab/agent-memory
[Performance]: ../../reference/core/performance.md
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Sessions]: ../../reference/core/sessions.md
[Skills]: ../../reference/extensions/skills.md
[Statusline]: ../../reference/tui/statusline.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../../reference/extensions/subagents.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
