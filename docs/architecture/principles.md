---
title: Architectural Principles
description: Minimal orthogonal primitives inside ox-core, familiar ergonomics outside, and the external plugin boundary.
sidebar:
  order: 2
---

`oxide-code` (`ox`) separates user-facing ergonomics from core runtime mechanics. Coding-agent harnesses accumulate complexity when each workflow feature introduces a dedicated subsystem with its own discovery rules, state store, and execution path. `ox` keeps `ox-core` small by projecting familiar configuration surfaces onto orthogonal primitives and pushing domain capabilities across an out-of-process plugin boundary.

## Core Primitives

- **Context Unit**

  - Assembles ordered named prompt sections through `SystemPromptBuilder` and a shared template renderer.
  - Feeds `AGENTS.md`, `SKILL.md`, `.ox/prompts/*.md` overrides, `MEMORY.md`, plugin sections, and CLI `--system` text through one pipeline. See [System Prompt], [Skills], and [Memory].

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

  - Stores non-destructive SQLite transcripts supporting append, rewind, fork, and compaction epochs.
  - Delegates subagents recursively via `AgentSpawner` with depth limits and monotonically narrowing tool allowlists. See [Sessions], [Compaction], and [Subagents].

- **External Plugin Protocol**

  - Runs standalone JSON-RPC executables over [`ox-protocol`][Plugin Protocol] with no Rust crate dependency on `ox-core`.
  - Supplies tools, slash commands, guardrails, compaction, statistics, and custom TUI views. See [Plugin Protocol] and [Plugin UI].

## Mapping Familiar Concepts

Coding-agent harnesses often introduce separate subsystems for rules, skills, workflows, prompt templates, custom agents, packages, and extensions. In `oxide-code`, each of those concepts across Claude Code, Pi / OMP, and AGY maps to a composition of the core primitives above.

| Concept                    | Claude Code, Pi / OMP, AGY                                                 | `oxide-code` Mapping                                                                                       |
| -------------------------- | -------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| Instructions & rules       | `CLAUDE.md`, AGY rules, `AGENTS.md`                                        | **Context Unit**: layered `AGENTS.md` and `.ox/prompts/*.md` overrides                                     |
| Skills                     | Claude Code / AGY skills, `SKILL.md`                                       | **Context Unit**: `SKILL.md` with `always`, `on_demand`, `on_files`, and `on_tools`                        |
| Workflows & slash commands | Claude Code workflows & slash commands, Pi prompt templates, AGY workflows | **Context Unit + Plugin Protocol**: `user_invocable` `SKILL.md` via `/<name>` or `$name`, `command/invoke` |
| Profiles & subagents       | Claude Code custom agents, subagent modes                                  | **Execution Profile**: `[profiles]` / `profiles/*.md` with `--profile` and `invoke_subagent`               |
| Hooks & guardrails         | Claude Code hooks, permission rules, prompt / agent hooks                  | **Lifecycle Hook**: `[[hooks]]`, `PreToolUse` / `PermissionRequest`, `ox-plugin-guard`                     |
| MCP servers & tools        | Claude Code MCP, Pi custom tools                                           | **Tool + Plugin Protocol**: `ox-plugin-tools`, `ox-plugin-mcp`, `mcp.toml`                                 |
| Persistent memory          | Claude Code auto-memory, `MEMORY.md`                                       | **Context Unit**: `[memory]` directory and `MEMORY.md` index section                                       |
| Session branching          | Claude Code `/compact`, Pi session tree / `/fork`                          | **Session Lifecycle**: SQLite compaction epochs, `/compact`, `/fork`, `/rewind`                            |
| Statusline & custom UI     | Pi custom UI, statusline scripts                                           | **Plugin Protocol**: `ox-plugin-statusline` and interactive [Plugin UI] views                              |
| Extensions & packages      | Pi extensions & packages                                                   | **Plugin Protocol + Config**: `ox-protocol` v1 `[[plugins]]` and declarative `package_roots`               |

## Plugin Boundary

`ox-core` owns the agent loop, provider wire adapters, SQLite persistence, tool registry, and extension hosts. Official plugins under `plugins/` are standalone executables that depend only on leaf protocol crates with no Rust crate dependency on `ox-core` internals. See [Architecture Overview].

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
[Memory]: ../reference/extensions/memory.md
[Official Plugins]: ../reference/plugins/index.md
[Plugin Protocol]: ../reference/extensions/plugin-protocol.md
[Plugin UI]: ../reference/extensions/plugin-ui.md
[Sessions]: ../reference/core/sessions.md
[Skills]: ../reference/extensions/skills.md
[Subagents]: ../reference/extensions/subagents.md
[System Prompt]: ../reference/core/system-prompt.md
