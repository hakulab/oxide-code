---
title: Subagents
description: Delegating self-contained tasks via Agent, SpawnSpec, cross-provider model resolution, and unified AgentProfile definitions.
sidebar:
  order: 3
---

`ox-core` delegates self-contained tasks through the unified `Agent` and `SpawnSpec` abstraction in `ox_core::subagent`. A spawned subagent is a regular `Agent` instance with its own `ToolContext`, optional model or profile target, tool allowlist, pinned skills, and depth limit.

## `SpawnSpec`

`SpawnSpec` configures how `AgentSpawner::spawn` runs a child `Agent`:

| Field              | Type                      | Default                       | Description                                                                            |
| ------------------ | ------------------------- | ----------------------------- | -------------------------------------------------------------------------------------- |
| `prompt`           | `String`                  | Required                      | Initial user prompt sent to the spawned agent                                          |
| `context`          | `SpawnContext`            | `SpawnContext::Fresh`         | `Fresh` for a clean history, or `Fork(Vec<Message>)` to continue                       |
| `lifecycle`        | `SpawnLifecycle`          | `SpawnLifecycle::OneShot`     | `OneShot` drops history on return, `Persistent` returns `messages`                     |
| `persistence`      | `SpawnPersistence`        | `SpawnPersistence::Ephemeral` | Session persistence policy (`Ephemeral`, `PersistNew`, or `AttachSession`)             |
| `cwd`              | `PathBuf`                 | Required                      | Working directory for the child `ToolContext`                                          |
| `profile`          | `Option<String>`          | `None`                        | Named `AgentProfile` from configuration or `profiles/`                                 |
| `model`            | `Option<String>`          | Spawner default               | Model key in `[models]` or raw wire model identifier                                   |
| `reasoning_effort` | `Option<ReasoningEffort>` | Model or spawner default      | Optional reasoning effort override, clamped to the target model's catalog              |
| `system_prompt`    | `Option<String>`          | `None`                        | Optional system instruction override                                                   |
| `pinned_skills`    | `Vec<String>`             | `[]`                          | Skill names pinned at session start from the spawner's skill registry                  |
| `allowed_tools`    | `Option<Vec<String>>`     | All registered tools          | Optional allowlist of tool names exposed to the child agent                            |
| `read_only`        | `bool`                    | `false`                       | Keep only tools declaring `read_only: true` before applying allowlists                 |
| `fire_hooks`       | `bool`                    | `true`                        | Whether lifecycle and subagent hooks fire for this run                                 |
| `max_turns`        | `Option<usize>`           | Spawner default (`32`)        | Maximum model turns before the child loop stops                                        |
| `max_stop_blocks`  | `Option<usize>`           | Spawner default (`3`)         | Maximum `Stop` hook blocks before completion proceeds                                  |
| `max_depth`        | `Option<usize>`           | Spawner default (`3`)         | Maximum nesting depth for recursive delegation                                         |
| `trusted`          | `Option<bool>`            | Inherited from spawner        | Optional workspace trust state propagated to the child `ToolContext`                   |
| `session_id`       | `Option<String>`          | Inherited from spawner        | Optional session identifier forwarded when no persisted session is created or attached |
| `agent_id`         | `Option<String>`          | Generated `subagent-<N>`      | Optional calling agent identifier assigned to the child `ToolContext`                  |

## Cross-Provider Model and Profile Resolution

`AgentSpawner` accepts a `ModelResolver` (implemented by `ConfigModelResolver`) so subagents can target models on a different provider wire than the parent session. Resolution follows these rules:

```mermaid
flowchart TD
  Start(["SpawnSpec"]) -->|neither| Inherit("Inherit parent wire,<br/>model & effort")
  Start -->|"profile only"| LookupProfile["Resolve profile"]
  Start -->|"model set"| CheckModels["Look up in [models]"]
  LookupProfile -->|Missing| ErrProfile(["SpawnError::UnknownProfile"])
  LookupProfile -->|Sets model| CheckModels
  LookupProfile -->|No model| InheritProfile["Parent model +<br/>profile defaults"]
  CheckModels -->|"Found (ok)"| CrossWire["Get or cache<br/>provider client"]
  CheckModels -->|"Found (missing provider)"| ErrProvider(["SpawnError::UnknownProvider"])
  CheckModels -->|Not found| RawModel["Raw wire ID on<br/>parent wire"]
  CrossWire --> Clamp("Apply catalog limits &<br/>clamp reasoning_effort")
  RawModel --> Clamp
  InheritProfile --> Clamp
```

1. When `model` is set, it takes precedence over `profile`. The resolver checks `[models.<name>]` and otherwise treats the value as a raw wire model identifier on the parent wire.

2. When only `profile` is set, the resolver performs a strict lookup in the unified `profiles` map and returns `SpawnError::UnknownProfile` if the profile is missing:

   - If the profile sets `model`, that value resolves against `[models.<name>]` or as a raw wire model identifier on the parent wire.
   - If the profile omits `model`, the subagent inherits the parent's wire and model while still applying the profile's `reasoning_effort`, prompt, skills, and tool constraints.

3. When neither `profile` nor `model` is set, the subagent inherits the parent's wire, model, `max_output_tokens`, `context_window`, and `reasoning_effort`.

4. When a configured `[models.<name>]` entry references a provider other than the parent's active provider, `ConfigModelResolver` constructs the provider wire client on demand and caches it by provider name for subsequent spawns. Missing provider keys return `SpawnError::UnknownProvider`.

5. `max_output_tokens`, `context_window`, and clamped `reasoning_effort` are computed from the target model's configuration and the merged [Models] catalog.

## Unified Agent Profiles

Profiles are shared across `--profile` on the CLI, `invoke_subagent`, and `host/complete`. A profile can be declared inline in `config.toml` (`[profiles]` string shorthand or `[profiles.<name>]` table), as `profiles/<name>.toml`, or as a Markdown file with YAML frontmatter under `profiles/<name>.md`:

```markdown
---
name: explorer
description: Fast read-only codebase explorer
model: fast
reasoning_effort: low
tools: ['read', 'load_skill']
max_turns: 12
read_only: true
skills: ['rust']
---

Inspect files carefully and summarize findings with exact file paths.
```

Markdown frontmatter accepts the same `AgentProfile` fields documented in [Configuration][profiles-config], plus an optional `name` key (defaulting to the filename stem when omitted). Unknown frontmatter keys (including nested YAML mappings or sequences from other tools) are ignored, while invalid values on known keys fail parsing, and the trimmed Markdown body populates `system_prompt`.

### Profile Discovery and Trust Gating

Profiles merge by whole-key replacement from lowest to highest precedence:

1. Declared `package_roots` (`config.toml`, `config.d/*.toml`, `profiles/*.toml`, then `profiles/*.md`)
2. Active user configuration root (`config.toml`, `config.d/*.toml`, `profiles/*.toml`, then `profiles/*.md`)
3. `<workdir>/.ox/profiles/` (`*.toml`, then `*.md`, only when the workspace is trusted)

Project-local profiles under `<workdir>/.ox/profiles/` are gated behind [Workspace Trust] so untrusted repositories cannot inject prompts, pinned skills, tool policies, or model routing overrides. Malformed or unreadable project-local profile files are logged and skipped without aborting discovery.

## Depth Enforcement and Tool Filtering

`AgentSpawner` tracks `current_depth` (starting at `0`) and rejects any spawn where `current_depth >= max_depth` with `SpawnError::MaxDepthExceeded` before resolving models or initializing wires.

Tool filtering enforces these invariants across parent and child agents:

- **Read-only filtering**: When `read_only` is `true`, `filter_tool_registry` fails closed and keeps only tools whose `ToolSpec` sets `read_only: true` before applying `allowed_tools`. Tools that omit `read_only` or set it to `false` are excluded, and `ox-plugin-mcp` populates this flag from each MCP tool's `annotations.readOnlyHint`.
- **No privilege widening**: Top-level `--profile` applies `read_only` and `tools` filtering before constructing `AgentSpawner` (applying the same `read_only` and `tools` checks to root-level built-in tools), so subagents can never widen tool access beyond the parent session.
- **Recursive propagation**: When `invoke_subagent` is included in a child registry, `AgentSpawner` automatically re-registers it with `current_depth + 1` and the same model resolver, profiles, and skill registry.

## `invoke_subagent` Tool

`InvokeSubagentTool` implements `Tool` under the name `invoke_subagent` so any `Agent` can delegate tasks through the same `AgentSpawner` pipeline. When profiles with a `description` are configured, `invoke_subagent` appends an `Available profiles:` summary to its tool description.

| Argument             | Type              | Default                        | Description                                                                                                   |
| -------------------- | ----------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| `prompt`             | `string`          | Required                       | Non-empty task instructions for the subagent                                                                  |
| `description`        | `string`          | None                           | Short human-readable task description for status surfaces                                                     |
| `profile`            | `string`          | None                           | Named `AgentProfile` providing default model, prompt, skills, and tool constraints                            |
| `model`              | `string`          | None                           | Model key or raw wire model override (takes precedence over `profile`)                                        |
| `reasoning_effort`   | `string`          | None                           | Reasoning effort override (same values as [Configuration])                                                    |
| `system_prompt`      | `string`          | None                           | System prompt override replacing the profile body when both are set                                           |
| `allowed_tools`      | `string[]`        | None                           | Tool allowlist intersected with the profile's `tools` list so callers can only narrow                         |
| `max_turns`          | `integer` (`≥ 1`) | None                           | Maximum number of model turns overriding the profile's `max_turns`                                            |
| `background`         | `boolean`         | `false` (`true` if persistent) | Run asynchronously in the background and return immediately with the assigned agent name                      |
| `persistent`         | `boolean`         | `false`                        | Keep the background agent alive as a teammate that receives follow-up mailbox messages (implies `background`) |
| `name`               | `string`          | Auto-generated                 | Unique name for a background agent (supported only when `background` is `true`)                               |
| `notify_on_complete` | `boolean`         | `true`                         | Send a mailbox notification to the caller when a one-shot background subagent completes                       |

Precedence when combining a `profile` with per-call overrides:

- **Model selection**: `model` overrides the profile's `model`.
- **Tool access**: `allowed_tools` is intersected with the profile's `tools` list so callers can narrow a profile's tools without widening them. `read_only` from the profile always remains enforced.
- **Prompt, skills, and limits**: `system_prompt`, `reasoning_effort`, and `max_turns` override the corresponding profile defaults when supplied. The profile's `skills` are pinned at session start, and missing skills are logged and skipped.

Return values and error handling:

- **Foreground success**: Returns the child's final assistant text.
- **Background success**: Returns immediately with the assigned agent name.
- **Errors**: Schema or argument validation failures return `ToolError::InvalidArgs`. Unknown profiles, missing providers, wire errors, runtime failures, and depth-limit errors return recoverable tool error output so the parent model can adjust.

## Background Execution and Live Preview

### Runtime Behavior

- **Shared coordination**: Background subagents (`background: true`) and persistent teammates (`persistent: true`) run on the shared `TeamHandle` and `AgentMailbox`.
- **Linked session persistence**: When a `SessionStore` is attached, background agents persist a child session linked to the parent so their full history stays inspectable in `/resume`.
- **Completion notifications and draining**: One-shot background subagents deliver completion status back to the caller through the mailbox by default (`notify_on_complete: false` suppresses delivery), and `ox run` drains active one-shot background subagents before exiting.

### Interactive TUI

![Background task strip below the composer showing active and finished subagents](../../assets/tui/task-strip.webp)

- **Background task strip**: Active and recently finished background agents appear below the composer alongside their resolved model display name.
- **Opening live preview**: Press `Down` from the last line of the composer to focus the strip, or click any row to open its fullscreen live preview.
- **Preview controls**: Switch between agents, scroll live output, expand tool calls, cancel active runs, and send follow-up mailbox messages directly (see [Keybindings] for shortcuts).

[Configuration]: ../core/configuration.md#modelsname
[Keybindings]: ../tui/keybindings.md#task-preview
[Models]: ../core/models.md
[profiles-config]: ../core/configuration.md#profiles
[Workspace Trust]: ../core/trust.md
