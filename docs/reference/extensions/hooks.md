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
  Start(["Run Start"]) --> Cached(["Session already started?"])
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

- **`trusted`**: Whether the host trusts `cwd` to load project-local state or configuration (omitted or `false` means untrusted, see [Project Trust]).
- **`session_id`**: Active session identifier when available. Ephemeral subagents use a distinct ID for `TurnEnd` so their token usage stays separate. Tool hooks and `SubagentStop` retain the parent session ID.
- **`session_mode`**: Active session permission posture (`"auto"`, `"plan"`, `"manual"`, or `"yolo"`) when set.
- **`prompt`**: User prompt text on `UserPromptSubmit`, the latest user text prompt on `Stop`, and the latest user-authored prompt text on `PermissionRequest` (capped at 2 KiB with a `[truncated]` suffix, captured before `UserPromptSubmit` hook injection, and omitted when unavailable such as peer-mail runs).
- **`tool_name`** and **`tool_input`**: Tool name and JSON arguments on `PreToolUse`, `PermissionRequest`, `PostToolUse`, and `PromptWait` (`"permission_confirm"`).
- **`tool_read_only`**: Whether the invoked tool is declared read-only (`true` or `false`) on `PreToolUse`, `PermissionRequest`, and `PostToolUse`.
- **`tool_output`** and **`tool_is_error`**: Tool output string and error flag on `PostToolUse`.
- **`reason`**: Optional reason string on `PermissionRequest`, `PromptWait` (`"permission_confirm"`), and `SessionEnd` (`"close"` on explicit session closure).
- **`permission_stage`**: Active evaluation stage (`"policy"` or `"classifier"`) on `PermissionRequest`.
- **`trigger`** and **`custom_instructions`**: Compaction trigger (`"manual"` or `"auto"`) and optional focus instructions on `PreCompact`.
- **`turn`**: 1-based turn counter on `TurnEnd`.
- **`model`** and **`provider`**: Active wire model identifier and optional provider name on `TurnEnd`.
- **`usage`**: Token counts and optional estimated cost on `TurnEnd` for completed turns with provider-reported usage (see the [hook payload schema]).
- **`duration_ms`**: Elapsed wall-clock duration in milliseconds on `TurnEnd` and `PostToolUse`.
- **`ttft_ms`**: Elapsed time to first streamed text or reasoning token in milliseconds on `TurnEnd`.
- **`is_error`**: Whether the model turn ended in an error on `TurnEnd`.
- **`is_subagent`**: Whether the event fired inside a spawned subagent or teammate on `TurnEnd` and `SessionEnd`.
- **`agent_profile`**: Optional active agent profile name on `TurnEnd` (omitted when unset).
- **`last_assistant_message`**: Latest assistant text blocks joined with `"\n"` on `PostToolUse`, `Stop`, and `SubagentStop` (omitted when empty).
- **`recent_messages`**: Bounded window of up to 6 recent conversation messages on `Stop` (attachments mapped to omitted metadata placeholders, replay signatures stripped, and large tool outputs or tool arguments truncated within an 8 KiB budget).
- **`stop_block_count`**: Number of prior `Stop` hook blocks in the current run (starting at `0`) on `Stop`.
- **`wait_kind`**: Interactive wait kind on `PromptWait` (`"idle_prompt"` or `"permission_confirm"`).

## Exit Codes and Stdout

- **Exit `0` (allow)**: Execution proceeds. If stdout is a valid JSON object, `ox` reads `systemMessage` and `hookSpecificOutput`:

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

- **Exit `2` (block)**: Short-circuits the hook chain and blocks the operation on `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, and `Stop`:

  - Trimmed stderr (falling back to stdout) is returned as the block reason.
  - On `UserPromptSubmit`, blocking an initial prompt emits `PromptRejected` and ends the run without retaining or persisting the prompt. Blocking a user-originated mid-turn steering message emits a non-terminal `SteeringRejected` event without injecting or persisting that steering message. Peer-mail turns (mid-turn steering and idle wake-ups) and background-notification wake-ups bypass `UserPromptSubmit`.
  - On `Stop`, when `stop_block_count < max_stop_blocks` (configured in [Configuration]) and turns remain under `max_turns` when set, `ox` injects `"Stop blocked by hook: <reason>"` as a user message and continues the agent loop without firing `SessionEnd`.

- **Any other exit code, spawn failure, or timeout**: Controlled by `on_error`. With `"allow"` (default), the hook fails open and execution continues. With `"block"` on `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, or `Stop`, the error is converted into a block so guard hooks fail closed.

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
