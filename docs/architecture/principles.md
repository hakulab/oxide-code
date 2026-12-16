---
title: Architectural Principles
description: Minimal orthogonal primitives inside ox-core, familiar ergonomics outside, and the external plugin boundary.
sidebar:
  order: 2
---

`oxide-code` (`ox`) separates user-facing ergonomics from core runtime mechanics. Dedicated subsystems with separate discovery rules, state stores, and execution paths compound complexity across a harness.

`ox` keeps `ox-core` small by projecting familiar configuration surfaces onto orthogonal primitives and pushing domain capabilities across an out-of-process plugin boundary.

## Core Primitives

- **Context Unit**

  - Assembles ordered named prompt sections through `SystemPromptBuilder` and a shared template renderer.
  - Feeds `AGENTS.md`, `SKILL.md`, `.ox/prompts/*.md` overrides, plugin sections, and CLI `--system` text through one pipeline. See [System Prompt] and [Skills].

- **Tool**

  - Registers typed `ToolDefinition` entries in `ToolRegistry` with JSON Schema inputs, optional deferred loading, and `ToolDisplay` metadata.
  - Exposes core tools from `ox-plugin-tools` and bridged MCP tools from `ox-plugin-mcp` through one interface. See [Official Plugins].

- **Lifecycle Hook**

  - Gates agent-loop events including `PreToolUse` and `PermissionRequest` to inspect payloads, block operations, rewrite inputs, or inject context.
  - Runs shell commands via `[[hooks]]` and out-of-process LLM prompt or agent checks via [`ox-plugin-guard`][Guard Plugin]. See [Hooks].

- **Execution Profile**

  - Bundles model, reasoning effort, tool allowlist, `read_only` flag, turn cap, system prompt, and pinned skills into `AgentProfile`.
  - Shares one schema, trust-gated discovery, and lookup path between `ox --profile` and `invoke_subagent`. See [Configuration] and [Subagents].

- **Session and Agent Lifecycle**

  - Stores SQLite transcripts supporting append, rewind, non-destructive fork, and compaction epochs.
  - Delegates subagents recursively via `AgentSpawner` with depth limits and monotonically narrowing tool allowlists. See [Sessions], [Compaction], and [Subagents].

- **External Plugin Protocol**

  - Runs standalone JSON-RPC executables over [`ox-protocol`][Plugin Protocol] with no Rust crate dependency on `ox-core`.
  - Supplies tools, slash commands, guardrails, compaction, statistics, and custom TUI views. See [Plugin Protocol] and [Plugin UI].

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

## Plugin Boundary

`ox-core` owns the agent loop, provider wire adapters, SQLite persistence, tool registry, and extension hosts. Official plugins under `plugins/` are standalone executables that depend only on shared leaf crates with no Rust crate dependency on `ox-core` internals. See [Architecture Overview].

Before adding a feature to `ox-core`, check these questions:

1. Can an out-of-process plugin implement it over [`ox-protocol`][Plugin Protocol] using existing host callbacks?
2. Can it be expressed as a configuration parameter, profile field, or override on an existing primitive?
3. Does it require direct access to core loop state or the SQLite transcript that no existing hook or callback exposes?

If the first or second answer is yes, keep it outside `ox-core`.

[Architecture Overview]: overview.md
[Compaction]: ../reference/core/compaction.md
[Configuration]: ../reference/core/configuration.md
[Guard Plugin]: ../../plugins/ox-plugin-guard/README.md
[Hooks]: ../reference/extensions/hooks.md
[Official Plugins]: ../reference/plugins/index.md
[ox-plugin-memory]: https://github.com/hakulab/agent-memory
[Plugin Protocol]: ../reference/plugins/protocol.md
[Plugin UI]: ../reference/plugins/ui.md
[Sessions]: ../reference/core/sessions.md
[Skills]: ../reference/extensions/skills.md
[Subagents]: ../reference/extensions/subagents.md
[System Prompt]: ../reference/core/system-prompt.md
