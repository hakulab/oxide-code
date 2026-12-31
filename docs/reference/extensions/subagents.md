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
- **Session persistence**: Foreground subagents run ephemerally unless promoted to the background, while background subagents and persistent teammates persist a linked child [session][Sessions] when session storage is active. If a persisted background subagent is cancelled before completion, completed progress is flushed to its child session so [`/resume`][Commands] retains it.
- **Working directory and trust**: Child agents inherit the parent's working directory and workspace trust state.
- **Model, prompt, and skills**: Subagents can target a named profile, a `[models.<name>]` key, or a raw wire model identifier, with optional `reasoning_effort`, `system_prompt`, and pinned [skills][Skills].
- **Tool and safety bounds**: In addition to [tool filtering], subagents respect `max_turns` (default: unlimited), `max_stop_blocks` (default: `3`), and `max_depth` (default: `3`).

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
  Start(["Subagent request"]) -->|Profile set| LookupProfile["Resolve profile"]
  Start -->|No profile| SelectModel("Explicit model?")
  LookupProfile -->|Missing| ErrProfile(["Error: unknown profile"])
  LookupProfile -->|Found| ApplyProfile["Apply profile defaults & constraints"]
  ApplyProfile --> SelectModel
  SelectModel -->|Yes| CheckModels["Look up in [models]"]
  SelectModel -->|No| ProfileModel("Profile sets a model?")
  ProfileModel -->|Yes| CheckModels
  ProfileModel -->|No| Inherit["Inherit session wire, model & limits"]
  CheckModels -->|Found| CrossWire["Get or cache provider client"]
  CheckModels -->|"Missing provider"| ErrProvider(["Error: unknown provider"])
  CheckModels -->|Not found| RawModel["Raw wire ID on session wire"]
  CrossWire --> Limits["Resolve model limits"]
  RawModel --> Limits
  Limits --> Clamp("Clamp reasoning_effort")
  Inherit --> Clamp
```

1. When `profile` is set, `ox` looks it up even if the call also specifies a `model`. An unknown profile returns an error.
2. An explicit `model` overrides the profile's model while preserving its other defaults and constraints. If neither the call nor the profile specifies a model, the subagent inherits the session's wire, model, and token limits. It also inherits the session's reasoning effort unless the call or profile overrides it.
3. For a model specified by the call or profile, `ox` looks up `[models.<name>]` first. A configured alias selects both its wire model identifier and its configured provider, while an unrecognized value is treated as a raw wire model identifier on the current session's provider wire. If a raw fallback fails with a provider or wire error on the first turn, `ox` appends a redacted diagnostic note naming the active session provider and any matching or available configured model keys.
4. When a configured `[models.<name>]` entry references a different provider, `ox` constructs the provider client on demand and caches it by provider name for subsequent spawns. Missing provider keys return an unknown-provider error.
5. For an explicitly selected model, `ox` resolves `max_output_tokens` and `context_window` from the model configuration and the merged [Models] catalog. The catalog also limits the requested `reasoning_effort` for inherited and explicitly selected models.

## Unified Agent Profiles

Profiles are shared across `--profile` on the [CLI], `invoke_subagent`, and [`host/complete`][Plugin Callbacks]. A profile can be declared inline in `config.toml` (`[profiles]` string shorthand or `[profiles.<name>]` table), as `profiles/<name>.toml`, or as a Markdown file with YAML frontmatter under `profiles/<name>.md`:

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

Markdown frontmatter accepts the [profile fields][profiles-config] except `system_prompt`, which comes only from the trimmed Markdown body. The optional `name` defaults to the filename stem. `ox` ignores unknown frontmatter keys and rejects invalid values for known keys.

### Profile Discovery and Trust Gating

Profiles with the same name replace one another in full. Within each package or configuration root, profiles follow the [configuration loading order]. From lowest to highest precedence, the sources are:

1. Auto-discovered [bundled packages][Bundled Resource Packages] (`packages/*`)
2. Declared [`package_roots`][Package Roots] (in list order)
3. Active user configuration root
4. `<workdir>/.ox/profiles/` (`*.toml`, then `*.md`, only when the workspace is trusted)

Project-local profiles under `<workdir>/.ox/profiles/` are gated behind [Workspace Trust] so untrusted repositories cannot inject prompts, pinned skills, tool policies, or model routing overrides. Malformed or unreadable project-local profile files are logged and skipped without aborting discovery.

## Depth Enforcement and Tool Filtering

The root agent starts at depth `0`. An agent at `max_depth` (default `3`) can run but cannot spawn another child. `ox` checks the caller's depth before resolving the child's model or connecting to a provider.

- **Inherited tools**: The top-level `--profile` limits the tools available to the session. The child's `tools` and the call's `allowed_tools` can each restrict this set further. If both lists are set, only tools on both lists are inherited.
- **Subagent-only tools**: Tools declaring `subagent_only: true` (such as MCP servers configured with `subagent_only = true`) are hidden from the root agent and its `mcp_tools` prompt section, while remaining available to spawned subagents subject to `read_only` and `allowed_tools` filtering.
- **Read-only filtering**: A `read_only` profile restricts inherited tools to those that explicitly declare `read_only: true`. For MCP tools, [`ox-plugin-mcp`][MCP Plugin] uses `annotations.readOnlyHint`.
- **One-shot messaging**: Foreground subagents cannot use `send_message`. One-shot background agents get their own `send_message` even if the parent lacks it, subject to the child's allowlists and read-only restrictions.
- **Mailbox exception**: Persistent teammates retain `send_message` and `list_peers` even when either allowlist omits them. The mutating `send_message` tool remains available even in read-only profiles.

## `invoke_subagent` Tool

Use `invoke_subagent` to delegate a task to a child agent.

- **Registration**: `invoke_subagent` is registered only when at least one agent profile is configured.
- **Dynamic descriptions**: Configured profiles with a `description` append an `Available profiles:` summary to the tool description, and configured `[models.<name>]` entries append a bounded `Available model keys:` summary showing each key and its provider alias.
- **Concurrency**: Contiguous foreground read-only `invoke_subagent` calls run concurrently in the same assistant turn, while mutating, background, and persistent calls run serially.

| Argument             | Type              | Default                                                                           | Description                                                                                                                                                                       |
| -------------------- | ----------------- | --------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `prompt`             | `string`          | Required                                                                          | Non-empty task instructions for the subagent                                                                                                                                      |
| `description`        | `string`          | None                                                                              | Short human-readable task description for status surfaces                                                                                                                         |
| `profile`            | `string`          | None                                                                              | Named profile providing default model, prompt, skills, and tool constraints                                                                                                       |
| `model`              | `string`          | None                                                                              | `[models.<name>]` alias (model + provider) or raw wire ID (current session wire), preserving profile constraints                                                                  |
| `reasoning_effort`   | `string`          | None                                                                              | Reasoning effort override (same values as [Configuration])                                                                                                                        |
| `system_prompt`      | `string`          | None                                                                              | System prompt override replacing the profile body when both are set                                                                                                               |
| `allowed_tools`      | `string[]`        | None                                                                              | Per-call allowlist for inherited tools (see [Tool filtering])                                                                                                                     |
| `max_turns`          | `integer` (`≥ 1`) | None                                                                              | Maximum number of model turns overriding the profile's `max_turns`                                                                                                                |
| `background`         | `boolean`         | Required with team support (runtime fallback: `false`, or `true` if `persistent`) | Run asynchronously in the background and return immediately with the assigned agent name (prefer `true` for non-blocking delegation, reserve `false` for strictly blocking steps) |
| `persistent`         | `boolean`         | `false`                                                                           | Keep the background agent alive as a teammate that receives follow-up mailbox messages (implies `background`)                                                                     |
| `name`               | `string`          | Auto-generated                                                                    | Unique name for a background agent (supported only when `background` is `true`)                                                                                                   |
| `notify_on_complete` | `boolean`         | `true`                                                                            | Send a mailbox notification to the caller when a one-shot background subagent completes                                                                                           |

Precedence when combining a `profile` with per-call overrides:

- **Model selection**: `model` overrides the profile's `model`.
- **Tool access**: `allowed_tools` narrows the profile's `tools` list, subject to the [mailbox exception][Tool filtering] for persistent teammates.
- **Prompt, skills, and limits**: `system_prompt`, `reasoning_effort`, and `max_turns` override the corresponding profile defaults when supplied. The profile's `skills` are pinned at session start, and missing skills are logged and skipped.

Return values and error handling:

- **Foreground success**: Returns the child's final assistant text.
- **Background success**: Returns immediately with the assigned agent name.
- **Errors**: Schema or argument validation failures fail as invalid tool arguments. Unknown profiles, missing providers, wire errors, runtime failures, and depth-limit errors return recoverable tool error output so the parent model can adjust.

### Foreground Progress

Foreground `invoke_subagent` runs emit throttled single-line progress updates reporting the child's current turn and activity: thinking, responding, compacting, or the active tool name. In the interactive TUI, these updates appear inline on the `invoke_subagent` header row while it runs without adding extra lines. In [ACP], they stream as `in_progress` `tool_call_update` notifications.

## Background Execution and Live Preview

### Runtime Behavior

- **Shared coordination**: Background subagents (`background: true`) and persistent teammates (`persistent: true`) coordinate over the session's shared agent mailbox.
- **Linked session persistence**: When session persistence is enabled, background agents persist a child session linked to the parent so their full history stays inspectable in `/resume`.
- **Completion notifications and draining**: One-shot background subagents deliver completion status back to the caller through the mailbox by default (`notify_on_complete: false` suppresses delivery), and `ox run` drains active one-shot background subagents before exiting.

### Interactive TUI

![Background task strip below the composer showing active and finished subagents](../../assets/tui/task-strip.webp)

- **Background task strip**: Active and recently finished background agents appear below the composer alongside their resolved model display name (configured under [`[tui.tasks]`][TUI Tasks]). Rows with a pending permission prompt display `[! perm]`, and the focused subagent row is marked while viewing it in place.
- **In-place subagent focus**: Press `Down` from the last line of the composer to focus the strip and press `Enter`, or click a subagent row, to focus that subagent in place inside the main viewport (clicking the finished-tasks summary row toggles it). Plugin tasks still open in the fullscreen task preview.
- **Breadcrumb and messaging**: While focused on a subagent, a breadcrumb bar above the transcript shows the return link to `Root`, the subagent state, an `Esc back` hint, and any unfocused permission badge. For active standalone subagents, type into the main composer to send follow-up mailbox messages (`Enter`) or steer a running subagent (`Ctrl+Enter` / `Alt+Enter`), while daemon-hosted and finished subagents are read-only. Press `Esc` with an empty composer to return to `Root`, and press `Ctrl+C` with an empty composer to cancel an active subagent (see [Keybindings] for shortcuts).
- **Background promotion**: In the interactive TUI, press `Ctrl+B Ctrl+B` (or your configured `detach-task` binding) while a foreground `invoke_subagent` or `bash` call is running to move it to the background without losing progress. Foreground `bash` commands without an explicit `timeout_secs` also move to the background automatically after 120 seconds when a background task slot is available.
- **Exit guard**: When active background tasks exist, `/quit` and `quit` prompt before cancelling them, idle `Ctrl+C` / `Ctrl+D` double-press warns about the running count, and confirmed exit appends a cancellation summary to the persisted parent session.

[ACP]: acp.md#streaming-updates
[Bundled Resource Packages]: packages.md#bundled-resource-packages
[CLI]: ../core/cli.md#provider-flags
[Commands]: ../tui/commands.md#session-picker
[Configuration]: ../core/configuration.md#modelsname
[configuration loading order]: ../core/configuration.md#directory-layout-and-layering
[Keybindings]: ../tui/keybindings.md#task-preview
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: ../core/models.md
[Package Roots]: packages.md#package-roots
[Plugin Callbacks]: ../plugins/callbacks.md#hostcomplete
[profiles-config]: ../core/configuration.md#profiles
[Sessions]: ../core/sessions.md
[Skills]: skills.md
[Tool filtering]: #depth-enforcement-and-tool-filtering
[TUI Tasks]: ../tui/tui.md#tuitasks
[Workspace Trust]: ../core/trust.md
