---
title: Subagents
description: Delegating self-contained tasks via Agent, SpawnSpec, cross-provider profiles, and named roles.
---

`ox-core` delegates self-contained tasks through the unified `Agent` and `SpawnSpec` abstraction in `ox_core::subagent`. A spawned subagent is a regular `Agent` instance with its own `ToolContext`, optional model or profile target, tool allowlist, and depth limit.

## `SpawnSpec`

`SpawnSpec` configures how `AgentSpawner::spawn` runs a child `Agent`:

| Field              | Type                      | Default                   | Description                                                               |
| ------------------ | ------------------------- | ------------------------- | ------------------------------------------------------------------------- |
| `prompt`           | `String`                  | Required                  | Initial user prompt sent to the spawned agent                             |
| `context`          | `SpawnContext`            | `SpawnContext::Fresh`     | `Fresh` for a clean history, or `Fork(Vec<Message>)` to continue          |
| `lifecycle`        | `SpawnLifecycle`          | `SpawnLifecycle::OneShot` | `OneShot` drops history on return, `Persistent` returns `messages`        |
| `cwd`              | `PathBuf`                 | Required                  | Working directory for the child `ToolContext`                             |
| `profile`          | `Option<String>`          | `None`                    | Named profile from `[profiles]` in configuration                          |
| `model`            | `Option<String>`          | Spawner default           | Model key in `[models]`, profile name, or raw wire model identifier       |
| `reasoning_effort` | `Option<ReasoningEffort>` | Model or spawner default  | Optional reasoning effort override, clamped to the target model's catalog |
| `system_prompt`    | `Option<String>`          | `None`                    | Optional system instruction override                                      |
| `allowed_tools`    | `Option<Vec<String>>`     | All registered tools      | Optional allowlist of tool names exposed to the child agent               |
| `max_turns`        | `Option<usize>`           | Spawner default (`32`)    | Maximum model turns before the child loop stops                           |
| `max_depth`        | `Option<usize>`           | Spawner default (`3`)     | Maximum nesting depth for recursive delegation                            |
| `read_only`        | `bool`                    | `false`                   | Strip mutating tools (`write`, `edit`, `bash`) before applying allowlists |

## Cross-Provider Model and Profile Resolution

`AgentSpawner` accepts a `ModelResolver` (implemented by `ConfigModelResolver`) so subagents can target models on a different provider wire than the parent session. Resolution follows these rules:

1. When `model` is set, it takes precedence over `profile`. The resolver checks `[models.<name>]`, then `[profiles]`, and otherwise treats the value as a raw wire model identifier on the parent wire.
2. When only `profile` is set, the resolver performs a strict lookup in `[profiles]` and returns `SpawnError::UnknownProfile` if the profile is missing. The mapped target is resolved against `[models.<name>]` or treated as a raw wire model identifier on the parent wire.
3. When neither `profile` nor `model` is set, the subagent inherits the parent's wire, model, `max_output_tokens`, `context_window`, and `reasoning_effort`.
4. When a configured `[models.<name>]` entry references a provider other than the parent's active provider, `ConfigModelResolver` constructs the provider wire client on demand and caches it by provider name for subsequent spawns. Missing provider keys return `SpawnError::UnknownProvider`.
5. `max_output_tokens`, `context_window`, and clamped `reasoning_effort` are computed from the target model's configuration and the merged [Models] catalog.

## Named Subagent Roles

Named subagent roles are Markdown files with YAML frontmatter stored under `agents/<name>.md`. Each file declares default parameters and an optional system prompt body for `invoke_subagent`.

```markdown
---
name: explorer
description: Fast read-only codebase explorer
profile: fast
reasoning_effort: low
tools:
  - read
  - grep
  - glob
max_turns: 12
read_only: true
---

Inspect files carefully and summarize findings with exact file paths.
```

Frontmatter fields:

| Field              | Type              | Required | Description                                                                                  |
| ------------------ | ----------------- | -------- | -------------------------------------------------------------------------------------------- |
| `name`             | `string`          | Yes      | Unique non-empty role name referenced by `invoke_subagent`                                   |
| `description`      | `string`          | Yes      | Short non-empty summary advertised in the `invoke_subagent` tool description                 |
| `profile`          | `string`          | No       | Default profile from `[profiles]` (mutually exclusive with `model`)                          |
| `model`            | `string`          | No       | Default model key or wire model identifier (mutually exclusive with `profile`)               |
| `reasoning_effort` | `string`          | No       | Default reasoning effort: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`       |
| `tools`            | `string[]` or CSV | No       | Optional tool allowlist (YAML sequence or comma-separated string)                            |
| `max_turns`        | `integer` (`≥ 1`) | No       | Default turn cap for this role                                                               |
| `read_only`        | `boolean`         | No       | When `true`, strips `write`, `edit`, and `bash` from the child tool registry (default false) |

Unknown frontmatter keys are ignored, and the trimmed Markdown body becomes the role's default `system_prompt`. Malformed or unreadable role files are logged and skipped without aborting discovery.

### Role Discovery and Trust Gating

`ox` discovers non-hidden `*.md` files (following symlinks to regular files, sorted deterministically by filename within each directory) across these roots from highest to lowest precedence, with the first seen role name winning:

1. `<workdir>/.ox/agents` (only when the workspace is trusted)
2. `<config-root>/agents` (when `--config` or `OX_CONFIG` points to a distinct configuration root)
3. `$XDG_CONFIG_HOME/ox/agents`
4. `~/.config/ox/agents` (when distinct from `$XDG_CONFIG_HOME/ox/agents`)
5. `agents/` directories inside declared `package_roots` (highest-precedence package root first)

Project-local roles under `<workdir>/.ox/agents` are gated behind [Workspace Trust] so untrusted repositories cannot inject subagent prompts or model routing overrides.

## Depth Enforcement and Tool Filtering

`AgentSpawner` tracks `current_depth` (starting at `0`) and rejects any spawn where `current_depth >= max_depth` with `SpawnError::MaxDepthExceeded` before resolving models or initializing wires.

When `read_only` is `true`, `write`, `edit`, and `bash` are stripped from the child `ToolRegistry` before `allowed_tools` is applied. When `allowed_tools` is set, only tools whose names appear in the allowlist are copied into the child `ToolRegistry`. If `invoke_subagent` is included in the child registry, `AgentSpawner` automatically re-registers it with `current_depth + 1` and the same model resolver and role registry so nested subagents inherit the remaining depth budget and cannot widen tool access.

## `invoke_subagent` Tool

`InvokeSubagentTool` implements `Tool` under the name `invoke_subagent` so any `Agent` can delegate tasks through the same `AgentSpawner` pipeline. When roles are discovered, `invoke_subagent` appends an `Available roles:` summary to its tool description.

| Argument           | Type              | Default  | Description                                                                           |
| ------------------ | ----------------- | -------- | ------------------------------------------------------------------------------------- |
| `prompt`           | `string`          | Required | Non-empty task instructions for the subagent                                          |
| `role`             | `string`          | None     | Named role from discovered `agents/<name>.md` files                                   |
| `profile`          | `string`          | None     | Named profile from `[profiles]` in configuration                                      |
| `model`            | `string`          | None     | Model key, profile name, or wire model override (takes precedence over `profile`)     |
| `reasoning_effort` | `string`          | None     | Reasoning effort override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `system_prompt`    | `string`          | None     | System prompt override replacing the role body when both are set                      |
| `allowed_tools`    | `string[]`        | None     | Tool allowlist intersected with the role's `tools` list so callers can only narrow    |
| `max_turns`        | `integer` (`≥ 1`) | None     | Maximum number of model turns overriding the role's `max_turns`                       |

Precedence when combining a `role` with per-call overrides:

- **Model selection**: `model` overrides `profile`, which overrides the role's `profile` or `model`.
- **Tool access**: `allowed_tools` is intersected with the role's `tools` list so callers can narrow a role's tools without widening them. `read_only` from the role always remains enforced.
- **Prompt and limits**: `system_prompt`, `reasoning_effort`, and `max_turns` override the corresponding role defaults when supplied.

On success, `invoke_subagent` returns the child's final assistant text. Schema or argument validation errors return `ToolError::InvalidArgs`, while unknown roles, missing profiles, missing providers, wire errors, runtime failures, or depth-limit errors return a recoverable tool error output so the parent model can adjust.

[Models]: ../core/models.md
[Workspace Trust]: ../core/trust.md
