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

Mode transitions are enforced as human-only: no tool can directly set `SessionMode`. The model can only call `exit_plan_mode` while in `Plan` mode, which consults the interactive `PermissionHandler` directly (bypassing `PermissionRequest` hooks and failing closed when no interactive handler is attached) to confirm transitioning from `Plan` to `Auto`.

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

1. **`YOLO` bypass**: When `SessionMode::Yolo` is active, the permission gate immediately returns `Allow` without invoking `PermissionRequest` hooks or fallback handlers.
2. **`PermissionRequest` hooks**: Command hooks and plugin-subscribed hooks run in order. An explicit `allow` permits execution immediately, an explicit `deny` blocks execution immediately, and `ask` delegates to the fallback handler. For plugin callbacks (`host/invoke_tool` and `host/ask_permission`), the calling plugin is excluded from the hook runner to prevent self-deadlock.
3. **Unspecified pass-through**: When no hook rendered a decision and no handler opts into unspecified checks (`handles_unspecified() == false`, as in the interactive TUI), `Auto` and `Plan` allow the tool call without prompting. In `Manual` mode, non-`read_only` tools skip pass-through and fall through to the fallback handler. Explicit `host/ask_permission` requests also skip this step so they always consult any attached handler.
4. **Fallback `PermissionHandler`**: If an interactive handler is attached, it prompts the user. If no handler is attached (for example, headless `ox run` when a hook returns `ask` or `Manual` mode requires approval), the gate returns `Ask` and callers fail closed.

## Post-`PreToolUse` Ordering

In the agent loop, `PreToolUse` hooks run before `extract_display_summary`, `AgentEvent::ToolCallStart`, and the permission gate:

- If a `PreToolUse` hook rewrites tool input via `updatedInput`, both the transcript summary and the TUI approval prompt operate on the rewritten arguments.
- If a `PreToolUse` hook blocks the call, `ox` still emits a 1:1 `ToolCallStart` followed by an error `ToolResult` without invoking the permission gate or tool.

## Interactive Approval

When the interactive TUI prompts for permission, it opens a binary confirmation overlay defaulting to **Deny** (`Esc` also denies):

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
[Plugin Methods]: ../extensions/plugin-methods.md
