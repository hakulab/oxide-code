---
title: Permissions
description: Unified tool permission gate, post-PreToolUse display ordering, interactive approval, and sandbox control-surface invariants.
sidebar:
  order: 6
---

Every tool invocation in `oxide-code`, whether issued by the root agent, a spawned subagent, or a plugin via `host/invoke_tool`, passes through the same unified permission gate before executing.

## Session Modes

Execution and approval posture is unified into a single `SessionMode` (defaulting to `Auto`), switched only by direct human input (`Shift+Tab` to cycle `Auto → Plan → Manual → YOLO → Auto`, or `/mode [auto|plan|manual|yolo]`):

| Mode     | Tool access                             | Approval behavior                                                                                       |
| -------- | --------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| `Auto`   | All registered tools                    | Delegates to `PermissionRequest` hooks and classifiers (prompting only when a hook returns `ask`)       |
| `Plan`   | `read_only` tools plus `exit_plan_mode` | Injects planning guidance and requires interactive `Overlay::Confirm` approval to leave Plan mode       |
| `Manual` | All registered tools                    | Prompts for confirmation before running non-`read_only` tools unless a hook explicitly allows or denies |
| `YOLO`   | All registered tools                    | Bypasses all permission checks and displays a high-contrast warning badge and queued TUI notice         |

Mode transitions are human-only: no tool can set `SessionMode` directly. In `Plan` mode, the model can only call `exit_plan_mode`, which bypasses `PermissionRequest` hooks and consults the interactive `PermissionHandler` directly (failing closed when none is attached) to confirm leaving `Plan` for `Auto`.

## Evaluation Precedence

```mermaid
flowchart TD
  Start([Tool Call]) --> Yolo{SessionMode::Yolo?}
  Yolo -->|Yes| Allow([Allow])
  Yolo -->|No| Hooks{PermissionRequest hooks}
  Hooks -->|Allow| Allow
  Hooks -->|Deny| Deny([Deny])
  Hooks -->|None & Auto / Plan or read_only| Allow
  Hooks -->|Ask, Manual non-read_only, or unspecified handler| Handler{Fallback PermissionHandler?}
  Handler -->|None| FailClosed([Ask → Fail Closed])
  Handler -->|Some| Prompt[Prompt user / handler]
  Prompt -->|Allow| Allow
  Prompt -->|Deny / Ask| Deny
```

1. **`YOLO` bypass**: When `SessionMode::Yolo` is active, the gate immediately returns `Allow` without invoking `PermissionRequest` hooks or fallback handlers.
2. **`PermissionRequest` hooks**: Command and plugin hooks run in order. `allow` permits execution immediately, `deny` blocks it immediately, and `ask` delegates to the fallback handler. For plugin callbacks (`host/invoke_tool`, `host/ask_permission`), the calling plugin is excluded to prevent self-deadlock.
3. **Unspecified pass-through**: When no hook decides and no handler opts into unspecified checks (`handles_unspecified() == false`, as in the TUI), `Auto` and `Plan` allow the call without prompting. `Manual` mode non-`read_only` tools and explicit `host/ask_permission` calls skip pass-through to consult the fallback handler.
4. **Fallback `PermissionHandler`**: An attached handler prompts the user. Without a handler, the gate returns `Ask` and callers fail closed.

## Post-`PreToolUse` Ordering

In the agent loop, `PreToolUse` hooks run before `extract_display_summary`, `AgentEvent::ToolCallStart`, and the permission gate:

- If a `PreToolUse` hook rewrites tool input via `updatedInput`, both the transcript summary and the TUI approval prompt operate on the rewritten arguments.
- If a `PreToolUse` hook blocks the call, `ox` still emits a 1:1 `ToolCallStart` followed by an error `ToolResult` without invoking the permission gate or tool.

## Interactive Approval

When the interactive TUI prompts for permission, it opens a binary confirmation overlay defaulting to **Deny** (`Esc` also denies):

![Interactive permission confirmation overlay defaulting to Deny](../../assets/tui/permission-confirm.webp)

| Key | Choice             | Effect                 |
| --- | ------------------ | ---------------------- |
| `y` | **Allow**          | Allows this invocation |
| `n` | **Deny** (default) | Denies this invocation |

## Stateful Policy via External Plugins

`ox-core` keeps its built-in permission gate stateless. Teams or workflows that need persistent allowlists, pattern-based rules, or custom policy caches can implement them in external `PermissionRequest` hooks or out-of-process plugins (see [Hooks] and [Plugin Methods]).

## Sandbox Control-Surface Invariants

When running `ox` alongside OS-level or container sandboxes, treat the host policy and persistence files as control surfaces outside the sandboxed write boundary:

- **Read-only / outside writable workspace**: `config.toml`, hook scripts, plugin binaries, `$XDG_STATE_HOME/ox/trusted.toml`, and `$XDG_STATE_HOME/ox/stats.db` must not be writable by untrusted tools executed inside the sandbox.
- **No self-escalation via plugins**: Plugin `host/invoke_tool` calls pass through the same unified gate and propagate the parent's `PermissionHandler` into spawned subagents.

[Hooks]: ../extensions/hooks.md
[Plugin Methods]: ../plugins/methods.md
