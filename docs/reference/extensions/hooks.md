---
title: Command Hooks
description: Out-of-process lifecycle hooks for observing, guarding, rewriting, and injecting context.
sidebar:
  order: 1
---

Out-of-process command hooks let external scripts observe, guard, rewrite, and inject context into the `oxide-code` agent loop without compiling Rust code. For declarative LLM-evaluated prompt hooks and multi-turn agent hooks, see the official [`ox-plugin-guard`][ox-plugin-guard] plugin.

## Configuration

Declare hooks in `config.toml` as `[[hooks]]` entries:

```toml title="config.toml"
[[hooks]]
event = "PreToolUse"
matchers = ["write", "edit", "github__*"]
command = ["/usr/local/bin/guard-mcp.sh"]
timeout_ms = 5000
on_error = "block"
```

[MCP tools][MCP Plugin] use the qualified name `<server>__<tool>`, so `github__*` matches all tools from the `github` server.

| Field        | Type                  | Default   | Description                                                                                                     |
| ------------ | --------------------- | --------- | --------------------------------------------------------------------------------------------------------------- |
| `event`      | `string`              | Required  | Lifecycle event name (see [Lifecycle Events])                                                                   |
| `command`    | `string` / `string[]` | Required  | Executable path (string) or argv array invoked when the hook fires                                              |
| `matchers`   | `string[]`            | `[]`      | Optional filters using exact names or `globset` globs (`tool_name` on tool events, `wait_kind` on `PromptWait`) |
| `on_error`   | `string`              | `"allow"` | Error policy (`"allow"` or `"block"`) honored on blocking-capable events                                        |
| `timeout_ms` | `integer`             | `30000`   | Maximum execution time in milliseconds before the process is killed                                             |

## Lifecycle Events

| Event                      | When It Fires                                                                                                    | Blocking | Context Injection                                               |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------- | -------- | --------------------------------------------------------------- |
| `SessionStart`             | Before each prompt until the session accepts its first prompt                                                    | No       | Appended to system instruction                                  |
| `UserPromptSubmit`         | Before an initial user prompt or user-originated [mid-turn steering][Steering] message is sent to the model      | Yes      | Appended to that user message                                   |
| `PreToolUse`               | Before a tool call executes                                                                                      | Yes      | Appended to tool result                                         |
| `PermissionRequest`        | Before a tool call executes, to decide allow, deny, or ask                                                       | Yes      | Ignored                                                         |
| `PostToolUse`              | After a tool call finishes executing                                                                             | No       | Appended to tool result                                         |
| `PreCompact`               | Before [conversation compaction][Compaction] runs                                                                | No       | Returned as compaction guidance                                 |
| `SubagentStop`             | When a spawned [subagent][Subagents] finishes executing                                                          | No       | Ignored                                                         |
| `TurnEnd`                  | After each model turn finishes (normal or error)                                                                 | No       | Ignored                                                         |
| `Stop`                     | When the agent loop prepares to finish                                                                           | Yes      | Block reason injected as user message (up to `max_stop_blocks`) |
| `PromptWait`[^prompt-wait] | When the interactive TUI transitions to idle (`idle_prompt`) or opens a permission dialog (`permission_confirm`) | No       | Ignored                                                         |
| `SessionEnd`               | When a session run exits (normal or error)                                                                       | No       | Ignored                                                         |

```mermaid
---
config:
  flowchart:
    nodeSpacing: 18
    rankSpacing: 18
    padding: 6
    wrappingWidth: 190
---
flowchart TD
  Start(["Run Start"]) --> Cached("Session already started?")
  Cached -->|No| StartHook["SessionStart"] --> UPS("UserPromptSubmit")
  Cached -->|Yes| UPS
  UPS -->|Block| SE(["SessionEnd → Run Done"])
  UPS -->|Allow| TurnCheck("Turns remaining?")

  TurnCheck -->|"No / limit"| StopObs["Observational Stop"] --> SE
  TurnCheck -->|Yes| Turn["PreCompact (if auto)<br/>→ Model Turn → TurnEnd"] --> HasTools("Tool calls?")

  HasTools -->|Yes| PreTool("PreToolUse → PermissionRequest")
  PreTool -->|"Block / Deny"| ToolErr[Tool error] --> TurnCheck
  PreTool -->|"Allow / rewrite"| Exec["Execute Tool (SubagentStop)<br/>→ PostToolUse"] --> TurnCheck

  HasTools -->|No: steering| TurnCheck
  HasTools -->|No: idle| StopHook("Stop")
  StopHook -->|"Block & under limit"| Inject[Inject block reason] --> TurnCheck
  StopHook -->|"Allow / limit"| SE
```

## Stdin Payload

Each hook process receives a single JSON object on stdin with `cwd` set to the agent working directory:

```jsonc
{
  "event": "PreToolUse",
  "cwd": "/workspace",
  // Optional (omitted when unset)
  "trusted": true, // omitted or false means untrusted workspace
  "session_id": "session-1",
  "session_mode": "manual",
  // Event-specific (omitted when absent)
  "tool_name": "bash",
  "tool_input": { "command": "ls -la" },
  "tool_read_only": false,
}
```

Optional and event-specific fields are omitted when absent:

| Field                            | Events                                                                                  | Description                                                                                                                                                                                                                                                                     |
| -------------------------------- | --------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `trusted`                        | All events                                                                              | Whether the host trusts `cwd` to load project-local state or configuration (omitted or `false` means untrusted, see [Project Trust])                                                                                                                                            |
| `session_id`                     | All events (when available)                                                             | Active session identifier (ephemeral subagents use a distinct ID on `TurnEnd` so token usage stays separate, while tool hooks and `SubagentStop` retain the parent session ID)                                                                                                  |
| `session_mode`                   | All events (when set)                                                                   | Active session permission posture (`"auto"`, `"plan"`, `"manual"`, or `"yolo"`)                                                                                                                                                                                                 |
| `prompt`                         | `UserPromptSubmit`, `PermissionRequest`, `Stop`                                         | User prompt text on `UserPromptSubmit`, latest user text prompt on `Stop`, and latest user-authored prompt text on `PermissionRequest` (capped at 2 KiB with `[truncated]`, captured before `UserPromptSubmit` hook injection, omitted when unavailable such as peer-mail runs) |
| `tool_name`, `tool_input`        | `PreToolUse`, `PermissionRequest`, `PostToolUse`, `PromptWait` (`"permission_confirm"`) | Tool name and JSON arguments                                                                                                                                                                                                                                                    |
| `tool_read_only`                 | `PreToolUse`, `PermissionRequest`, `PostToolUse`                                        | Whether the invoked tool is declared read-only (`true` or `false`)                                                                                                                                                                                                              |
| `tool_output`, `tool_is_error`   | `PostToolUse`                                                                           | Tool output string and error flag                                                                                                                                                                                                                                               |
| `reason`                         | `PermissionRequest`, `PromptWait` (`"permission_confirm"`), `SessionEnd`                | Optional reason string (`"close"` on explicit session closure)                                                                                                                                                                                                                  |
| `permission_stage`               | `PermissionRequest`                                                                     | Active evaluation stage (`"policy"` or `"classifier"`)                                                                                                                                                                                                                          |
| `trigger`, `custom_instructions` | `PreCompact`                                                                            | Compaction trigger (`"manual"` or `"auto"`) and optional focus instructions                                                                                                                                                                                                     |
| `turn`                           | `TurnEnd`                                                                               | 1-based turn counter                                                                                                                                                                                                                                                            |
| `model`, `provider`              | `TurnEnd`                                                                               | Active wire model identifier and optional provider name                                                                                                                                                                                                                         |
| `usage`                          | `TurnEnd`                                                                               | Token counts and optional estimated cost for completed turns with provider-reported usage (see the [hook payload schema])                                                                                                                                                       |
| `duration_ms`                    | `TurnEnd`, `PostToolUse`                                                                | Elapsed wall-clock duration in milliseconds                                                                                                                                                                                                                                     |
| `ttft_ms`                        | `TurnEnd`                                                                               | Elapsed time to first streamed text or reasoning token in milliseconds                                                                                                                                                                                                          |
| `is_error`                       | `TurnEnd`                                                                               | Whether the model turn ended in an error                                                                                                                                                                                                                                        |
| `is_subagent`                    | `TurnEnd`, `Stop`, `SessionEnd`                                                         | Whether the event fired inside a spawned subagent or teammate                                                                                                                                                                                                                   |
| `agent_profile`                  | `TurnEnd`                                                                               | Optional active agent profile name (omitted when unset)                                                                                                                                                                                                                         |
| `last_assistant_message`         | `PostToolUse`, `Stop`, `SubagentStop`                                                   | Latest assistant text blocks joined with `"\n"` (omitted when empty)                                                                                                                                                                                                            |
| `recent_messages`                | `Stop`                                                                                  | Bounded window of up to 6 recent conversation messages (attachments mapped to omitted metadata placeholders, replay signatures stripped, large tool outputs or tool arguments truncated within an 8 KiB budget)                                                                 |
| `stop_block_count`               | `Stop`                                                                                  | Number of prior `Stop` hook blocks in the current run (starting at `0`)                                                                                                                                                                                                         |
| `wait_kind`                      | `PromptWait`                                                                            | Interactive wait kind (`"idle_prompt"` or `"permission_confirm"`)                                                                                                                                                                                                               |

## Exit Codes and Stdout

### Exit 0 (Allow)

Execution proceeds. If stdout is a valid JSON object, `ox` reads `systemMessage` and `hookSpecificOutput`:

```jsonc
{
  // Optional
  "systemMessage": "Remind the model to run tests.",
  "hookSpecificOutput": {
    // Optional (event-specific)
    "updatedInput": { "command": "echo safe" }, // PreToolUse only
    "additionalContext": "Repository policy requires clean diffs.",
    // PermissionRequest only: "allow", "deny", or "ask"
    "permissionDecision": "allow",
    // PermissionRequest only
    "permissionDecisionReason": "Approved by local policy.",
  },
}
```

- `updatedInput` replaces the tool input JSON on `PreToolUse` and chains into subsequent matching hooks.
- `permissionDecision` (`"allow"`, `"deny"`, or `"ask"`) and optional `permissionDecisionReason` are honored on `PermissionRequest`. When a hook returns no `permissionDecision`, the request falls through to the next matching hook and then to the unified permission gate (see [Permissions]).
- `systemMessage` and `additionalContext` are combined and injected into the model context according to the event table above.
- Plain text or empty stdout on exit `0` is ignored.

### Exit 2 (Block)

Short-circuits the hook chain and blocks the operation on `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, and `Stop`:

- Trimmed stderr (falling back to stdout) is returned as the block reason.
- On `UserPromptSubmit`, blocking an initial prompt emits a prompt-rejected event and ends the run without retaining or persisting the prompt. Blocking a user-originated mid-turn steering message emits a non-terminal steering-rejected event without injecting or persisting that steering message. Peer-mail turns (mid-turn steering and idle wake-ups) and background-notification wake-ups bypass `UserPromptSubmit`.
- On `Stop`, when `stop_block_count < max_stop_blocks` (configured in [Configuration]) and turns remain under `max_turns` when set, `ox` injects `"Stop blocked by hook: <reason>"` as a user message and continues the agent loop without firing `SessionEnd`.

### Other Exit Codes, Spawn Failures, and Timeouts

Controlled by `on_error`. With `"allow"` (default), the hook fails open and execution continues. With `"block"` on `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, or `Stop`, the error is converted into a block so guard hooks fail closed.

## Matcher Globs

- **Match all**: When `matchers` is omitted, empty, or contains `"*"`, the hook matches every invocation of its event.
- **Glob matching**: Otherwise, the hook matches when any entry in `matchers` matches the event target using `globset` glob syntax (`*`, `**`, `?`, `{a,b}`): `tool_name` on tool events, or `wait_kind` (`"idle_prompt"` or `"permission_confirm"`) on `PromptWait`.

```toml title="config.toml"
[[hooks]]
event = "PromptWait"
matchers = ["permission_confirm"]
# Single-string command runs the executable with no extra arguments.
command = "/usr/local/bin/notify-permission.sh"
```

## Diagnostic Logging

`ox` writes a structured event to `$XDG_STATE_HOME/ox/logs/ox.log` for each matching command and [plugin hook][Plugin Methods] invocation, following [Logging]. Failures are logged at `warn`, interventions (blocks, denials, and rewritten inputs) at `info`, and normal pass-through outcomes at `debug`. Set `OX_LOG=ox_core::hooks=debug` when troubleshooting pass-through invocations.

[^prompt-wait]: `PromptWait` fires only in the interactive TUI and executes asynchronously without blocking input or delaying exit, so it sits outside the core `ox` agent loop diagram below.

[Compaction]: ../core/compaction.md
[Configuration]: ../core/configuration.md#top-level-fields
[hook payload schema]: ../../../crates/ox-protocol/src/plugin/hooks.rs
[Lifecycle Events]: #lifecycle-events
[Logging]: ../core/cli.md#logging
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[ox-plugin-guard]: ../../../plugins/ox-plugin-guard/README.md
[Permissions]: ../core/permissions.md
[Plugin Methods]: ../plugins/methods.md#hookinvoke
[Project Trust]: ../core/trust.md
[Steering]: ../core/steering.md
[Subagents]: subagents.md
