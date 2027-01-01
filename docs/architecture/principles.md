---
title: Architectural Principles
description: Minimal core, orthogonal primitives, single source of truth, and the out-of-process plugin boundary.
sidebar:
  order: 2
---

`oxide-code` (`ox`) separates user-facing ergonomics from core runtime mechanics. Dedicated subsystems with separate discovery rules, state stores, and execution paths compound complexity across a harness.

`ox` keeps `ox-core` small by converging overlapping features onto orthogonal primitives, keeping one canonical source of truth with one-way projections, and isolating domain capabilities behind an out-of-process plugin boundary.

## Minimal Core and Out-of-Process Extensions

`ox-core` owns only the universal session loop, provider wire adapters, SQLite persistence, tool registry, and extension hosts. Domain capabilities such as filesystem and shell tools, MCP server bridging, conversation compaction, guardrails, telemetry, and TUI statuslines ship as standalone executables under `plugins/` communicating over [`ox-protocol`][Plugin Protocol] JSON-RPC with zero Rust crate dependency on `ox-core` internals (see [Architecture Overview]).

```mermaid
---
config:
  flowchart:
    wrappingWidth: 260
---
flowchart TD
  Frontends["Frontends<br/>ox-tui / ox-acp / ox run"] --> Core["ox-core<br/>Loop, wires, SQLite, hosts"]
  Core -. "NDJSON-RPC 2.0<br/>ox-protocol" .-> Plugins["Out-of-process plugins<br/>tools, mcp, compaction, guard, stats, memory"]
  Plugins -. "opaque JSON<br/>ToolDisplay, PluginViewPayload" .-> Core
  Core -. "pass-through" .-> Frontends
```

Before adding a feature to `ox-core`, check these questions:

1. Can an out-of-process plugin implement it over [`ox-protocol`][Plugin Protocol] using existing host callbacks?
2. Can it be expressed as a configuration parameter, profile field, or override on an existing primitive?
3. Does it require direct access to core loop state or the SQLite transcript that no existing hook or callback exposes?

If the first or second answer is yes, keep it outside `ox-core`.

## Orthogonal Primitives

`ox-core` projects familiar harness workflows onto a small set of composable primitives:

- **Context Unit**: Assembles ordered named prompt sections through `SystemPromptBuilder` and a shared template renderer, feeding `AGENTS.md`, `SKILL.md`, `.ox/prompts/*.md` overrides, plugin sections, and CLI `--system` text through one pipeline (see [System Prompt] and [Skills]).
- **Tool**: Registers typed `ToolDefinition` entries in `ToolRegistry` with JSON Schema inputs, optional deferred loading, and `ToolDisplay` metadata, exposing core tools from [`ox-plugin-tools`][Tools Plugin] and bridged MCP tools from [`ox-plugin-mcp`][MCP Plugin] through one interface (see [Official Plugins]).
- **Lifecycle Hook**: Gates agent-loop events including `PreToolUse` and `PermissionRequest` to inspect payloads, block operations, rewrite inputs, or inject context, running shell commands via `[[hooks]]` and LLM prompt or agent checks via [`ox-plugin-guard`][Guard Plugin] (see [Hooks]).
- **Execution Profile**: Bundles model, reasoning effort, tool allowlist, `read_only` flag, turn cap, system prompt, and pinned skills into `AgentProfile`, sharing one schema, trust-gated discovery, and lookup path between `ox --profile` and `invoke_subagent` (see [Configuration] and [Subagents]).
- **Session and Agent Lifecycle**: Stores SQLite transcripts supporting append, rewind, non-destructive fork, and compaction epochs, and delegates subagents recursively via `AgentSpawner` with depth limits and monotonically narrowing tool allowlists (see [Sessions], [Compaction], and [Subagents]).
- **External Plugin Protocol**: Runs standalone JSON-RPC executables over [`ox-protocol`][Plugin Protocol] to supply tools, slash commands, guardrails, compaction, statistics, and custom TUI views (see [Plugin Protocol] and [Plugin UI]).

### Shipped Convergences

Concrete designs in the current codebase illustrate how overlapping features collapse onto shared primitives:

#### Unified Attachments (`ContentBlock::Attachment`)

File attachments, clipboard images, and large bracketed text pastes (`text/plain` via [`insert_pasted_text`][tokens-rs]) all flow through [`ContentBlock::Attachment`][message-rs] and the content-addressed `blobs` table. Large pastes require no separate paste store, custom replay path, or special token accounting. See [TUI][tui-attachments] and [Sessions].

#### Cooperative Background Promotion (`DetachHandle` + `BackgroundTaskStore`)

Foreground and background execution share one task model. Arming a [`DetachHandle`][agent-rs] lets an interactive frontend signal `task/detach` (`Ctrl+B Ctrl+B`) to promote a running `bash` command into [`BackgroundTaskStore`][tools-tasks] or promote a foreground `invoke_subagent` call into a background subagent while keeping live output intact. See [Subagents] and [Plugin Methods].

#### Opaque UI Pass-Through (`ox-protocol`)

Tool `display` payloads (`ToolDisplay`) and fullscreen plugin `view` payloads (`PluginViewPayload`) are defined in [`ox-protocol`][ox-protocol] and pass through `ox-core` as opaque JSON. `ox-core` stays frontend-agnostic while `ox-tui` decodes, sanitizes, and clamps UI payloads to terminal bounds. See [Plugin UI].

#### Shared Session Host (`SessionHost`)

[`ox chat`, `ox run`, and `ox acp --daemon`][CLI] share the same ACP session host over a local Unix socket. Under `[daemon].enabled = "auto"`, `ox chat` and `ox run` route through `ox daemon` automatically, while `ox acp` stays standalone unless `--daemon` is passed:

- **Interactive TUI (`ox chat`, TTY `ox attach`)**: Drives the TUI over `ox-daemon`'s client feature.
- **Headless runs (`ox run`)**: Submits a prompt and streams the result, or detaches via `--detach`.
- **Editor integration (`ox acp --daemon`)**: Forwards ACP requests from an editor.

## Single Source of Truth and One-Way Projections

Derived views, prompt blocks, and wire schemas are projected one-way from a single canonical source so consumers never drift or parse formatted prose back into structured state:

| Canonical Source                                                       | One-Way Projection                                                                                      | Invariant Protected                                                                                                                                            |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`SessionContextSnapshot`][protocol-commands] raw token counters       | `SessionContextSnapshot::reconcile()` returning `ReconciledSessionContext`                              | TUI and ACP `/context`, and plugins share one calculation for totals, provider delta, and window                                                               |
| SQLite `messages.loaded_skills` and `compactions` (`CompactionInsert`) | `<compaction-summary>`, `<active-skills>`, `<subagent-outputs>`, and `<archived-transcript>` prompt XML | Compaction and replay reconstruct XML deterministically without parsing prompt prose (see [Compaction])                                                        |
| Rust `JsonSchema` wire types in [`ox-protocol`][ox-protocol]           | Committed [`wire-schema.json`][wire-schema] verified by [`wire_schema_matches_golden`][schema-tests]    | Any protocol v1 wire schema drift fails CI, and `v1_wire_types_tolerate_unknown_fields` enforces unknown-field tolerance (see [Testing] and [Plugin Protocol]) |

## Mapping Familiar Concepts

In `oxide-code`, familiar concepts from Claude Code, Codex, Cursor, DeepSeek Harness (DSH), OpenCode, Pi / OMP, and AGY map to a specific primitive, trigger mechanism, or execution boundary:

| Concept                        | Elsewhere                                                                              | `oxide-code` Mapping                                                                                                                                                     |
| ------------------------------ | -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Repository instructions        | `CLAUDE.md`, Codex / OpenCode `AGENTS.md`, `AGENTS.override.md`                        | **Context Unit**: always-loaded `instructions` section from layered `AGENTS.md` and `.ox/prompts/*.md`                                                                   |
| Scoped rules                   | `.claude/rules`, `.cursor/rules`, AGY rules                                            | **Context Unit**: path- or tool-triggered `SKILL.md` matched via `on-files` or `on-tools`                                                                                |
| Skills                         | Claude Code / Codex / DSH / OpenCode / AGY skills, `SKILL.md`                          | **Context Unit**: model-selected `SKILL.md` with `activation: on-demand` loaded via `load_skill`                                                                         |
| Workflows and prompt templates | Claude Code / AGY workflows, Codex custom prompts, Pi prompt templates                 | **Context Unit**: user-invoked `SKILL.md` with `user-invocable: true` expanded via `/<name>` or `$name`                                                                  |
| Slash commands                 | Interactive commands, Pi / Claude Code / OpenCode commands                             | **Plugin Protocol**: deterministic built-in TUI commands or plugin `command/invoke` actions                                                                              |
| Execution profiles             | Codex `[profiles]`, Cursor / OpenCode modes, agent presets                             | **Execution Profile**: reusable `AgentProfile` in `config.toml` or `profiles/*.md` used by `ox --profile` and child runs                                                 |
| Subagents                      | Claude Code / Codex / OpenCode custom agents, delegated workers                        | **Session and Agent Lifecycle**: isolated child run launched via `invoke_subagent` using an `AgentProfile`                                                               |
| Agent teams and teammates      | Claude Code agent teams, swarm workers                                                 | **Session and Agent Lifecycle**: persistent teammates (`persistent: true`) coordinated through a shared mailbox over `AgentSpawner` and `AgentProfile` (see [Subagents]) |
| Session branching              | Pi session tree / `/fork`, transcript checkpoints                                      | **Session and Agent Lifecycle**: SQLite session tree with `/fork`, `/rewind`, and non-destructive `/compact` epochs                                                      |
| Ephemeral side questions       | Claude Code `/btw`                                                                     | **Session and Agent Lifecycle**: read-only, single-turn fork via `/btw` that answers without mutating the parent transcript                                              |
| Side chat                      | AGY side chat                                                                          | **Session and Agent Lifecycle**: persistent concurrent read-only branch via `/side` forked from the active session with independent history                              |
| Command hooks                  | Claude Code / Codex / DSH hooks                                                        | **Lifecycle Hook**: deterministic shell interceptor declared under `[[hooks]]` on agent-loop events                                                                      |
| Prompt and agent guardrails    | Claude Code prompt / agent hooks, Codex `execpolicy`, permission rules                 | **Lifecycle Hook + Plugin Protocol**: LLM policy checks in `ox-plugin-guard` via `hook/invoke`, `host/complete`, `host/invoke_tool`                                      |
| MCP servers                    | Claude Code / Codex / DSH / OpenCode MCP, `mcp.json`                                   | **Tool + Plugin Protocol**: external tool and prompt bridge in `ox-plugin-mcp` via `tool/call` and `command/invoke`                                                      |
| Persistent memory              | Claude Code / Codex memories, `MEMORY.md`                                              | **Plugin Protocol**: cross-session persistent memory via external [`ox-plugin-memory`][ox-plugin-memory] (`hakulab/agent-memory`)                                        |
| Statusline and custom UI       | Pi custom UI, statusline scripts                                                       | **Plugin Protocol**: live footer via `ox-plugin-statusline` and interactive [Plugin UI] views                                                                            |
| Packages and extensions        | Claude Code plugins / marketplaces, Pi extensions and packages, DSH / OpenCode plugins | **Plugin Protocol + Config**: out-of-process `ox-protocol` v1 `[[plugins]]` and declarative `package_roots`                                                              |

[agent-rs]: ../../crates/ox-core/src/agent.rs
[Architecture Overview]: overview.md
[CLI]: ../reference/core/cli.md
[Compaction]: ../reference/core/compaction.md
[Configuration]: ../reference/core/configuration.md
[Guard Plugin]: ../../plugins/ox-plugin-guard/README.md
[Hooks]: ../reference/extensions/hooks.md
[MCP Plugin]: ../../plugins/ox-plugin-mcp/README.md
[message-rs]: ../../crates/ox-core/src/message.rs
[Official Plugins]: ../reference/plugins/index.md
[ox-plugin-memory]: https://github.com/hakulab/agent-memory
[ox-protocol]: ../../crates/ox-protocol/Cargo.toml
[Plugin Methods]: ../reference/plugins/methods.md#taskdetach
[Plugin Protocol]: ../reference/plugins/protocol.md
[Plugin UI]: ../reference/plugins/ui.md
[protocol-commands]: ../../crates/ox-protocol/src/plugin/commands.rs
[schema-tests]: ../../crates/ox-protocol/src/schema_tests.rs
[Sessions]: ../reference/core/sessions.md
[Skills]: ../reference/extensions/skills.md
[Subagents]: ../reference/extensions/subagents.md
[System Prompt]: ../reference/core/system-prompt.md
[Testing]: ../testing.md#wire-schema-compatibility
[tokens-rs]: ../../crates/ox-tui/src/input/tokens.rs
[Tools Plugin]: ../../plugins/ox-plugin-tools/README.md
[tools-tasks]: ../../plugins/ox-plugin-tools/src/tasks.rs
[tui-attachments]: ../reference/tui/tui.md#inline-attachments-and-large-pastes
[wire-schema]: ../../crates/ox-protocol/schemas/v1/wire-schema.json
