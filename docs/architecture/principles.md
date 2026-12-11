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

Coding-agent harnesses often introduce separate subsystems for rules, skills, workflows, prompt templates, custom agents, packages, and extensions. In `oxide-code`, each concept across Claude Code, Cursor, Pi / OMP, and AGY maps to a specific primitive, trigger mechanism, or execution boundary.

| Concept                        | Elsewhere                                          | `oxide-code` Mapping                                                                                                                |
| ------------------------------ | -------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| Repository instructions        | `CLAUDE.md`, `AGENTS.md`                           | **Context Unit**: always-loaded `instructions` section from layered `AGENTS.md` and `.ox/prompts/*.md`                              |
| Scoped rules                   | `.claude/rules`, `.cursor/rules`, AGY rules        | **Context Unit**: path- or tool-triggered `SKILL.md` matched via `on_files` or `on_tools`                                           |
| Skills                         | Claude Code / AGY skills, `SKILL.md`               | **Context Unit**: model-selected `SKILL.md` with `activation: on_demand` loaded via `load_skill`                                    |
| Workflows and prompt templates | Claude Code / AGY workflows, Pi prompt templates   | **Context Unit**: user-invoked `SKILL.md` with `user_invocable: true` expanded via `/<name>` or `$name`                             |
| Slash commands                 | Interactive commands, Pi / Claude Code commands    | **Plugin Protocol**: deterministic built-in TUI commands or plugin `command/invoke` actions                                         |
| Execution profiles             | Cursor modes, agent presets                        | **Execution Profile**: reusable `AgentProfile` in `config.toml` or `profiles/*.md` used by `ox --profile` and child runs            |
| Subagents                      | Claude Code custom agents, delegated workers       | **Session and Agent Lifecycle**: isolated child run launched via `invoke_subagent` using an `AgentProfile`                          |
| Command hooks                  | Claude Code shell hooks                            | **Lifecycle Hook**: deterministic shell interceptor declared under `[[hooks]]` on agent-loop events                                 |
| Prompt and agent guardrails    | Claude Code prompt / agent hooks, permission rules | **Lifecycle Hook + Plugin Protocol**: LLM policy checks in `ox-plugin-guard` via `hook/invoke`, `host/complete`, `host/invoke_tool` |
| MCP servers                    | Claude Code MCP, `mcp.json`                        | **Tool + Plugin Protocol**: external tool and prompt bridge in `ox-plugin-mcp` via `tool/call` and `command/invoke`                 |
| Persistent memory              | Claude Code auto-memory, `MEMORY.md`               | **Context Unit**: cross-session project notes injected through the `memory` section from `[memory]`                                 |
| Session branching              | Pi session tree / `/fork`, transcript checkpoints  | **Session and Agent Lifecycle**: append-only SQLite session tree with `/fork`, `/rewind`, and `/compact`                            |
| Statusline and custom UI       | Pi custom UI, statusline scripts                   | **Plugin Protocol**: live footer via `ox-plugin-statusline` and interactive [Plugin UI] views                                       |
| Packages and extensions        | Pi extensions and packages                         | **Plugin Protocol + Config**: out-of-process `ox-protocol` v1 `[[plugins]]` and declarative `package_roots`                         |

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
