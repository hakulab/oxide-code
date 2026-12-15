---
title: Permissions
description: Unified tool permission gate, post-PreToolUse display ordering, interactive approval, and sandbox control-surface invariants.
sidebar:
  order: 6
---

Every tool invocation in `oxide-code`, whether issued by the root agent, a spawned subagent, or a plugin via `host/invoke_tool`, passes through the same unified permission gate before executing.

## Evaluation Precedence

```mermaid
flowchart TD
  Start([Tool Call]) --> Hooks{PermissionRequest hooks}
  Hooks -->|Allow| Allow([Allow])
  Hooks -->|Deny| Deny([Deny])
  Hooks -->|None & no unspecified handler| Allow
  Hooks -->|Ask or unspecified handler| Handler{Fallback PermissionHandler?}
  Handler -->|None| FailClosed([Ask -> Fail Closed])
  Handler -->|Some| Prompt[Prompt user / handler]
  Prompt -->|Allow| Allow
  Prompt -->|Deny / Ask| Deny
```

1. **`PermissionRequest` hooks**: Command hooks and plugin-subscribed hooks run in order. An explicit `allow` permits execution immediately, an explicit `deny` blocks execution immediately, and `ask` delegates to the fallback handler. For plugin callbacks (`host/invoke_tool` and `host/ask_permission`), the calling plugin is excluded from the hook runner to prevent self-deadlock.
2. **Unspecified pass-through**: When no hook rendered a decision and no handler opts into unspecified checks (`handles_unspecified() == false`, as in the interactive TUI), the tool call proceeds without prompting. Explicit `host/ask_permission` requests skip this step so they always consult any attached handler.
3. **Fallback `PermissionHandler`**: If an interactive handler is attached, it prompts the user. If no handler is attached (for example, headless `ox run` when a hook returns `ask`), the gate returns `Ask` and callers fail closed.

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
