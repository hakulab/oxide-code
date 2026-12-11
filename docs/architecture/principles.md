---
title: Architectural Principles
description: Minimal orthogonal primitives inside ox-core, familiar ergonomics outside, and the external plugin boundary.
sidebar:
  order: 2
---

`oxide-code` (`ox`) separates user-facing ergonomics from core runtime mechanics. Coding-agent harnesses accumulate complexity when each workflow feature introduces a dedicated subsystem with its own discovery rules, state store, and execution path. `ox` keeps `ox-core` small by projecting familiar configuration surfaces onto orthogonal primitives and pushing domain capabilities across a single out-of-process plugin boundary.

## Minimal Primitives Inside, Familiar Ergonomics Outside

Users expect recognizable entry points: `AGENTS.md` for repository instructions, `SKILL.md` for reusable procedures, `profiles/*.md` for specialized agent personas, `[[hooks]]` for guardrails, `mcp.toml` for MCP servers, and `/fork` or `/rewind` for branching sessions. Inside `ox-core`, these surfaces compile down to a small set of composable primitives while external binaries supply tools, compaction, guard evaluation, MCP bridging, usage statistics, and TUI statuslines over `ox-protocol`.

```mermaid
---
config:
  flowchart:
    wrappingWidth: 360
---
flowchart LR
  subgraph surfaces["Familiar External Surfaces"]
    direction TB
    s_ctx["AGENTS.md / SKILL.md / prompts/*.md / MEMORY.md"]
    s_tools["mcp.toml / Core Tools / Custom Tools"]
    s_hooks["[[hooks]] / guard.toml"]
    s_prof["[profiles] / profiles/*.md / --profile"]
    s_session["/fork / /rewind / /compact / invoke_subagent"]
  end

  subgraph primitives["Orthogonal Core Primitives (ox-core)"]
    direction TB
    p_ctx["Context Unit (SystemPromptBuilder)"]
    p_tool["Tool (ToolRegistry + Deferred Loading)"]
    p_hook["Lifecycle Interceptor (Hook Pipeline)"]
    p_prof["Execution Profile (AgentProfile)"]
    p_session["Session & Agent Lifecycle (SQLite + AgentSpawner)"]
  end

  subgraph plugins["Out-of-Process Plugin Boundary (ox-protocol)"]
    direction TB
    pl_tools["ox-plugin-tools / ox-plugin-mcp"]
    pl_guard["ox-plugin-guard"]
    pl_other["ox-plugin-compaction / ox-plugin-stats / ox-plugin-statusline"]
  end

  s_ctx --> p_ctx
  s_tools --> p_tool
  s_hooks --> p_hook
  s_prof --> p_prof
  s_session --> p_session

  p_tool -. "stdio JSON-RPC" .-> pl_tools
  p_hook -. "stdio JSON-RPC" .-> pl_guard
  p_session -. "stdio / socket JSON-RPC" .-> pl_other
```

## Orthogonal Primitives

- **Context Unit**: Ordered named prompt sections assembled by `SystemPromptBuilder` from `AGENTS.md`, `SKILL.md`, declarative `prompts/*.md` overrides, `MEMORY.md`, plugin prompt sections, and CLI `--system` text. Every source flows through the same section registry and template renderer. See [System Prompt], [Skills], and [Memory].
- **Tool**: Typed `ToolDefinition` entries in `ToolRegistry` with JSON Schema inputs, optional deferred loading, and structured `ToolDisplay` presentation metadata. Core filesystem and shell tools (`ox-plugin-tools`) and bridged MCP tools (`ox-plugin-mcp`) register through the same tool interface. See [Official Plugins].
- **Lifecycle Interceptor (Hook)**: Deterministic event gates across the agent loop that inspect payloads, block operations, rewrite tool inputs, or inject context. Command hooks run directly via `[[hooks]]`, while LLM-evaluated prompt and multi-turn agent hooks run out of process through [`ox-plugin-guard`][ox-plugin-guard]. `PreToolUse` handles validation and input rewriting, `PermissionRequest` handles allow / deny / ask authorization, and OS sandboxing remains orthogonal at the tool-execution boundary. See [Hooks].
- **Execution Profile (`AgentProfile`)**: Declarative bundles of model target, reasoning effort, tool allowlist, `read_only` flag, turn cap, system prompt, and pinned skills defined under `[profiles]` or `profiles/*.md`. Top-level `ox --profile` and `invoke_subagent(profile=...)` share the exact same schema, trust-gated discovery, and strict lookup. See [Configuration] and [Subagents].
- **Session and Agent Lifecycle**: Non-destructive SQLite transcript storage supporting append, rewind, fork, and compaction epochs alongside recursive `AgentSpawner` delegation with depth limits and monotonically narrowing tool allowlists. See [Sessions], [Compaction], and [Subagents].

## External Plugin Boundary and Minimal Core Checklist

`ox-core` owns the agent loop, provider wire adapters, SQLite persistence, tool registry, and extension hosts. Official plugins under `plugins/` are standalone executables that depend only on leaf protocol crates with zero Rust crate dependency on `ox-core` internals (see [Architecture Overview]).

Before adding a feature to `ox-core`, check these questions:

1. Can an out-of-process plugin implement it over [`ox-protocol`][Plugin Protocol] using existing host callbacks?
2. Can it be expressed as a configuration parameter, profile field, or override on an existing primitive?
3. Does it require direct access to core loop state or the SQLite transcript that no existing hook or callback exposes?

If the first or second answer is yes, keep it outside `ox-core`.

## Industry Rosetta Stone

| Concept                | Claude Code / Cursor / Codex CLI / OpenCode / Pi         | `oxide-code` Primitive and Surface                                                            |
| ---------------------- | -------------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| Project instructions   | `CLAUDE.md`, `.cursor/rules`, `AGENTS.md`                | **Context Unit**: layered `AGENTS.md` and `prompts/*.md`                                      |
| Reusable workflows     | Skills (`SKILL.md`), Cursor Rules, slash prompt files    | **Context Unit**: `SKILL.md` (`always`, `on_demand`, `on_files`, `on_tools`)                  |
| Persistent memory      | Auto-memory, `MEMORY.md`                                 | **Context Unit**: `[memory]` directory and `MEMORY.md` index section                          |
| Built-in / MCP tools   | Built-in file / shell tools, `mcp.json`                  | **Tool**: `ox-plugin-tools`, `ox-plugin-mcp` (`mcp.toml` / `mcp.json`)                        |
| Guardrails & approvals | Pre / post hooks, permission rules, prompt / agent hooks | **Lifecycle Interceptor**: `[[hooks]]` (`PreToolUse`, `PermissionRequest`), `ox-plugin-guard` |
| Subagents & modes      | Custom agents, Cursor modes, subagent profiles           | **Execution Profile**: `[profiles]` / `profiles/*.md` + `invoke_subagent`                     |
| Branching & compaction | `/compact`, `/fork`, `/rewind`, transcript checkpoints   | **Session Lifecycle**: SQLite compaction epochs, `/compact`, `/fork`, `/rewind`               |
| Custom UI & extensions | Extensions, statusline scripts, custom slash commands    | **Plugin Boundary**: `[[plugins]]`, `Plugin UI` views, `ox-plugin-statusline`                 |

[Architecture Overview]: overview.md
[Compaction]: ../reference/core/compaction.md
[Configuration]: ../reference/core/configuration.md
[Hooks]: ../reference/extensions/hooks.md
[Memory]: ../reference/extensions/memory.md
[Official Plugins]: ../reference/plugins/index.md
[ox-plugin-guard]: ../../plugins/ox-plugin-guard/README.md
[Plugin Protocol]: ../reference/extensions/plugin-protocol.md
[Sessions]: ../reference/core/sessions.md
[Skills]: ../reference/extensions/skills.md
[Subagents]: ../reference/extensions/subagents.md
[System Prompt]: ../reference/core/system-prompt.md
