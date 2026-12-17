---
title: Subagents
description: Delegating self-contained tasks with invoke_subagent, cross-provider model resolution, and unified agent profiles.
sidebar:
  order: 3
---

`ox` delegates self-contained tasks to child agents through the `invoke_subagent` tool and unified `[profiles]` definitions. Each spawned subagent runs with its own working context, optional model or profile target, tool allowlist, pinned skills, and nesting depth limit.

## Spawn Options

Each subagent run is configured from the calling session's defaults, an optional profile, and per-call `invoke_subagent` overrides:

- **Context and lifecycle**: Foreground and one-shot background runs start with a fresh history and return their final output when done. Persistent background teammates stay alive to receive follow-up mailbox messages.
- **Session persistence**: Foreground subagents run ephemerally, while background subagents and persistent teammates persist a linked child session when session storage is active.
- **Working directory and trust**: Child agents inherit the parent's working directory and workspace trust state.
- **Model, prompt, and skills**: Subagents can target a named profile, a `[models.<name>]` key, or a raw wire model identifier, with optional `reasoning_effort`, `system_prompt`, and pinned `skills`.
- **Tool and safety bounds**: Subagents respect `read_only`, `allowed_tools`, `max_turns` (default: unlimited), `max_stop_blocks` (default: `3`), and `max_depth` (default: `3`).

## Cross-Provider Model and Profile Resolution

Subagents can target models on a different provider wire than the parent session. Resolution follows these rules:

```mermaid
---
config:
  flowchart:
    nodeSpacing: 18
    rankSpacing: 18
    padding: 6
    wrappingWidth: 200
---
flowchart TD
  Start(["Subagent request"]) -->|neither| Inherit("Inherit parent wire, model & effort")
  Start -->|"profile only"| LookupProfile["Resolve profile"]
  Start -->|"model set"| CheckModels["Look up in [models]"]
  LookupProfile -->|Missing| ErrProfile(["Error: unknown profile"])
  LookupProfile -->|Sets model| CheckModels
  LookupProfile -->|No model| InheritProfile["Parent model + profile defaults"]
  CheckModels -->|"Found (ok)"| CrossWire["Get or cache provider client"]
  CheckModels -->|"Found (missing provider)"| ErrProvider(["Error: unknown provider"])
  CheckModels -->|Not found| RawModel["Raw wire ID on parent wire"]
  CrossWire --> Clamp("Apply catalog limits & clamp reasoning_effort")
  RawModel --> Clamp
  InheritProfile --> Clamp
```

1. When `model` is set, it takes precedence over `profile`. `ox` checks `[models.<name>]` and otherwise treats the value as a raw wire model identifier on the parent wire.

2. When only `profile` is set, `ox` performs a strict lookup in the unified `profiles` map and returns an unknown-profile error if the profile is missing:

   - If the profile sets `model`, that value resolves against `[models.<name>]` or as a raw wire model identifier on the parent wire.
   - If the profile omits `model`, the subagent inherits the parent's wire and model while still applying the profile's `reasoning_effort`, prompt, skills, and tool constraints.

3. When neither `profile` nor `model` is set, the subagent inherits the parent's wire, model, `max_output_tokens`, `context_window`, and `reasoning_effort`.

4. When a configured `[models.<name>]` entry references a provider other than the parent's active provider, `ox` constructs the provider client on demand and caches it by provider name for subsequent spawns. Missing provider keys return an unknown-provider error.

5. `max_output_tokens`, `context_window`, and clamped `reasoning_effort` are computed from the target model's configuration and the merged [Models] catalog.

## Unified Agent Profiles

Profiles are shared across `--profile` on the CLI, `invoke_subagent`, and `host/complete`. A profile can be declared inline in `config.toml` (`[profiles]` string shorthand or `[profiles.<name>]` table), as `profiles/<name>.toml`, or as a Markdown file with YAML frontmatter under `profiles/<name>.md`:

```markdown title="profiles/explorer.md"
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

Inspect files carefully and summarize findings with exact paths.
```

Markdown frontmatter accepts the same profile fields documented in [Configuration][profiles-config], plus an optional `name` key (defaulting to the filename stem when omitted). Unknown frontmatter keys (including nested YAML mappings or sequences from other tools) are ignored, while invalid values on known keys fail parsing. The trimmed Markdown body populates `system_prompt`.

### Profile Discovery and Trust Gating

Profiles merge by whole-key replacement from lowest to highest precedence:

1. Declared `package_roots` (`config.toml`, `config.d/*.toml`, `profiles/*.toml`, then `profiles/*.md`)
2. Active user configuration root (`config.toml`, `config.d/*.toml`, `profiles/*.toml`, then `profiles/*.md`)
3. `<workdir>/.ox/profiles/` (`*.toml`, then `*.md`, only when the workspace is trusted)

Project-local profiles under `<workdir>/.ox/profiles/` are gated behind [Workspace Trust] so untrusted repositories cannot inject prompts, pinned skills, tool policies, or model routing overrides. Malformed or unreadable project-local profile files are logged and skipped without aborting discovery.

## Depth Enforcement and Tool Filtering

`ox` tracks the current nesting depth (starting at `0`) and rejects any spawn that reaches `max_depth` (default `3`) before resolving models or initializing provider connections.

Tool filtering enforces these invariants across parent and child agents:

- **Read-only filtering**: When `read_only` is `true`, `ox` fails closed and keeps only tools that explicitly declare `read_only: true` before applying `allowed_tools`. Tools that omit `read_only` or set it to `false` are excluded, and `ox-plugin-mcp` populates this flag from each MCP tool's `annotations.readOnlyHint`.
- **No privilege widening**: Top-level `--profile` applies `read_only` and `tools` filtering to root-level built-in tools before spawning any children, so subagents can never widen tool access beyond the parent session.
- **Recursive propagation**: When `invoke_subagent` is included in a child's toolset, `ox` re-registers it at `current_depth + 1` with the same model resolver, profiles, and skill registry.

## `invoke_subagent` Tool

The built-in `invoke_subagent` tool lets any agent delegate tasks through the same model, profile, and tool-filtering pipeline. When profiles with a `description` are configured, `invoke_subagent` appends an `Available profiles:` summary to its tool description.

| Argument             | Type              | Default                        | Description                                                                                                   |
| -------------------- | ----------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| `prompt`             | `string`          | Required                       | Non-empty task instructions for the subagent                                                                  |
| `description`        | `string`          | None                           | Short human-readable task description for status surfaces                                                     |
| `profile`            | `string`          | None                           | Named profile providing default model, prompt, skills, and tool constraints                                   |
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
- **Errors**: Schema or argument validation failures fail as invalid tool arguments. Unknown profiles, missing providers, wire errors, runtime failures, and depth-limit errors return recoverable tool error output so the parent model can adjust.

## Background Execution and Live Preview

### Runtime Behavior

- **Shared coordination**: Background subagents (`background: true`) and persistent teammates (`persistent: true`) coordinate over the session's shared agent mailbox.
- **Linked session persistence**: When session persistence is enabled, background agents persist a child session linked to the parent so their full history stays inspectable in `/resume`.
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
