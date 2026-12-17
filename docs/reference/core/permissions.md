---
title: Permissions
description: Unified tool permission gate, post-PreToolUse display ordering, interactive approval, and sandbox control-surface invariants.
sidebar:
  order: 6
---

Every tool invocation in `oxide-code`, whether issued by the root agent, a spawned subagent, or a plugin via `host/invoke_tool`, passes through the same unified permission gate before executing.

## Session Modes

Execution and approval posture is unified into a single `SessionMode`, switched only by direct human input (`Shift+Tab` or `/mode [auto|plan|manual|yolo]`):

| Mode     | Tool access                             | Approval behavior                                                                                                                                |
| -------- | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Manual` | All registered tools                    | Safe default without a classifier. Allows `read_only` tools and prompts before non-`read_only` tools unless a hook explicitly allows or denies   |
| `Auto`   | All registered tools                    | Unlocked (and default) when any permission classifier is active. Delegates mutating approvals to `PermissionRequest` hooks and degrades to `Ask` |
| `Plan`   | `read_only` tools plus `exit_plan_mode` | Injects planning guidance and requires interactive `Overlay::Confirm` approval to leave Plan mode                                                |
| `YOLO`   | All registered tools                    | Bypasses `PermissionRequest` checks while still running `PreToolUse` safety hooks, with a high-contrast warning badge and queued TUI notice      |

`ox-core` is mechanism-agnostic about how a permission classifier decides. Any active plugin advertising `PluginCapabilities.permission_classifier = true` or any registered `PermissionRequest` hook (LLM classifiers such as `ox-plugin-guard` `[auto_classifier]`, deterministic rule-based allow / deny list plugins, hybrid plugins, or custom command hooks) unlocks `Auto` mode.

When no permission classifier plugin or `PermissionRequest` hook is active, `ox` defaults to `Manual`, hides `Auto` from `/mode` and `Shift+Tab` (cycling `Manual → Plan → YOLO → Manual`), and shows an actionable setup hint if you run `/mode auto`.

Mode transitions are human-only: no tool can set `SessionMode` directly. In `Plan` mode, the model can only call `exit_plan_mode`, which bypasses `PermissionRequest` hooks and consults the interactive `PermissionHandler` directly (failing closed when none is attached) to confirm leaving `Plan` for `Auto` (when a classifier is active) or `Manual`.

## Evaluation Precedence

```mermaid
flowchart LR
  Start(["Tool Call"]) --> Yolo("YOLO mode?")
  Yolo -->|Yes| Allow(["Allow"])
  Yolo -->|No| Hooks("PermissionRequest hooks")
  Hooks -->|Allow| Allow
  Hooks -->|Deny| Deny(["Deny"])
  Hooks -->|"None + read_only"| Allow
  Hooks -->|"Ask / non-read_only"| Handler("PermissionHandler?")
  Handler -->|None| FailClosed(["Ask → Fail Closed"])
  Handler -->|Some| Prompt["Prompt user"]
  Prompt -->|Allow| Allow
  Prompt -->|Deny / Ask| Deny
```

1. **`YOLO` bypass**: When `SessionMode::Yolo` is active, the gate immediately returns `Allow` without invoking `PermissionRequest` hooks or fallback handlers. `PreToolUse` safety hooks still run beforehand.
2. **`PermissionRequest` hooks**: Command and plugin hooks run in order with `session_mode` and `tool_read_only` attached on `HookInput`. `allow` permits execution immediately, `deny` blocks it immediately, and `ask` delegates to the fallback handler. For plugin callbacks (`host/invoke_tool`, `host/ask_permission`), the calling plugin is excluded to prevent self-deadlock.
3. **Read-only pass-through**: When no hook decides and no handler opts into unspecified checks (`handles_unspecified() == false`, as in the TUI), tools declared `read_only: true` are allowed without prompting. Non-`read_only` tools in both `Manual` and `Auto` modes (including when a classifier returns no opinion, times out, or errors) and explicit `host/ask_permission` calls skip pass-through and degrade to `Ask`.
4. **Fallback `PermissionHandler`**: An attached handler prompts the user. Without a handler (such as headless runs), the gate returns `Ask` and callers fail closed.

## Auto-Mode Classifier Setup

To approve routine workspace file edits (`edit` / `write`) deterministically with zero LLM latency, enable `[file_edits]` in `$XDG_CONFIG_HOME/ox/guard.toml` (or trusted `<workdir>/.ox/guard.toml`):

```toml
[file_edits]
enabled = true
```

By default, `[file_edits]` allows canonicalized paths inside `$WORKSPACE` in manual and auto modes while requiring confirmation (`ask`) for sensitive paths and blocking `..` or symlink escapes outside allowed roots. Extend defaults with `allow_paths_append` / `deny_paths_append` (or allow all non-denied paths with `allow_paths = ["*"]`). When both `$XDG_CONFIG_HOME/ox/guard.toml` and a trusted `<workdir>/.ox/guard.toml` exist, `ox` layers the project file onto the global baseline while preserving all global `deny_paths`. See [ox-plugin-guard README](../../../plugins/ox-plugin-guard/README.md#workspace-file-edit-policy-file_edits) for the full `[file_edits]` schema and default path lists.

To pair deterministic file edits with an LLM-based classifier for other mutating tools (such as `bash`), enable `[auto_classifier]` in `guard.toml` and point it at a fast profile or small model:

```toml
[auto_classifier]
enabled = true
profile = "fast"
```

Define the matching `fast` profile in `config.toml` (or set `model = "<fast-model-id>"` directly in `[auto_classifier]`):

```toml
[profiles.fast]
model = "haiku"
reasoning_effort = "low"
```

Deterministic rule-based allow / deny list plugins, hybrid plugins, and custom `PermissionRequest` command hooks also unlock `Auto` mode without requiring an LLM classifier. See [ox-plugin-guard README](../../../plugins/ox-plugin-guard/README.md) for full `[file_edits]`, `[auto_classifier]`, and custom `PermissionRequest` options.

## Post-`PreToolUse` Ordering

In the agent loop, `PreToolUse` hooks run before `extract_display_summary`, `AgentEvent::ToolCallStart`, and the permission gate:

- If a `PreToolUse` hook rewrites tool input via `updatedInput`, both the transcript summary and the TUI approval prompt operate on the rewritten arguments.
- If a `PreToolUse` hook blocks the call, `ox` still emits a 1:1 `ToolCallStart` followed by an error `ToolResult` without invoking the permission gate or tool.

## Interactive Approval

When the interactive TUI prompts for permission, it opens a confirmation overlay defaulting to **Deny** (`Esc` also denies):

![Interactive permission confirmation overlay defaulting to Deny](../../assets/tui/permission-confirm.webp)

| Key | Choice                    | Effect                                                          |
| --- | ------------------------- | --------------------------------------------------------------- |
| `y` | **Allow once**            | Allows this invocation                                          |
| `a` | **Allow in this session** | Allows matching invocations for the rest of the current session |
| `n` | **Deny** (default)        | Denies this invocation                                          |
| `d` | **Deny in this session**  | Denies matching invocations for the rest of the current session |

When a request is cacheable, the prompt shows the session rule it will record (the tool name for non-shell tools, or the command prefix for plain `bash` commands). Complex shell syntax such as redirections, subshells, variable expansions, wrappers like `sudo` or `sh`, and `exit_plan_mode` fail closed and show only `y` and `n`. Session decisions stay in memory only and clear when you switch sessions or exit.

## Persistent Policy via External Plugins

Interactive session choices are ephemeral and never written to disk. Teams or workflows that need persistent allowlists, pattern-based rules, or custom policy caches can implement them in external `PermissionRequest` hooks or out-of-process plugins (see [Hooks] and [Plugin Methods]).

## Sandbox Control-Surface Invariants

When running `ox` alongside OS-level or container sandboxes, treat the host policy and persistence files as control surfaces outside the sandboxed write boundary:

- **Read-only / outside writable workspace**: `config.toml`, hook scripts, plugin binaries, `$XDG_STATE_HOME/ox/trusted.toml`, and `$XDG_STATE_HOME/ox/stats.db` must not be writable by untrusted tools executed inside the sandbox.
- **No self-escalation via plugins**: Plugin `host/invoke_tool` calls pass through the same unified gate and propagate the parent's `PermissionHandler` into spawned subagents.

[Hooks]: ../extensions/hooks.md
[Plugin Methods]: ../plugins/methods.md
