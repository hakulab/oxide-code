---
title: Permissions
description: Session modes, tool permission evaluation, classifier setup, interactive approval, and sandbox boundaries.
sidebar:
  order: 6
---

Every tool call in `oxide-code`, whether issued by the main agent, a spawned subagent, or a plugin, passes through the same unified permission gate before executing.

## Session Modes

Execution and approval posture is controlled by a single session mode, switched only by direct human input (`Shift+Tab` or `/mode [auto|plan|manual|yolo]`):

| Mode     | Tool access                           | Approval behavior                                                                                                                                      |
| -------- | ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Manual` | All registered tools                  | Safe default without a classifier. Allows read-only tools and prompts before mutating tools unless a hook explicitly allows or denies                  |
| `Auto`   | All registered tools                  | Unlocked (and default) when any permission classifier is active. Delegates mutating approvals to `PermissionRequest` hooks and falls back to prompting |
| `Plan`   | Read-only tools plus `exit_plan_mode` | Injects planning guidance and requires interactive confirmation to leave Plan mode                                                                     |
| `YOLO`   | All registered tools                  | Bypasses `PermissionRequest` checks while still running `PreToolUse` safety hooks, with a high-contrast warning badge and TUI notice                   |

`ox` is mechanism-agnostic about how a permission classifier decides. Any active permission classifier plugin (such as `ox-plugin-guard` with `[file_edits]` or `[auto_classifier]`, or deterministic rule-based plugins) or custom `PermissionRequest` command hook unlocks `Auto` mode.

When no permission classifier plugin or `PermissionRequest` hook is active, `ox` defaults to `Manual`, hides `Auto` from `/mode` and `Shift+Tab` (cycling `Manual → Plan → YOLO → Manual`), and shows a setup hint if you run `/mode auto`.

Mode transitions are human-only: no tool can change the session mode directly. In `Plan` mode, the model can only call `exit_plan_mode`, which bypasses `PermissionRequest` hooks and requires interactive confirmation (failing closed in headless runs) to leave `Plan` for `Auto` (when a classifier is active) or `Manual`.

## Evaluation Precedence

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
  Start(["Tool call"]) --> Yolo("YOLO mode?")
  Yolo -->|Yes| Allow(["Allow"])
  Yolo -->|No| Hooks("PermissionRequest hooks")
  Hooks -->|Allow| Allow
  Hooks -->|Deny| Deny(["Deny"])
  Hooks -->|"None + read-only"| Allow
  Hooks -->|"Ask / mutating"| Interactive("Interactive?")
  Interactive -->|No| FailClosed(["Deny (headless)"])
  Interactive -->|Yes| Cache("Session rule?")
  Cache -->|Allow| Allow
  Cache -->|Deny| Deny
  Cache -->|None| Ask["Prompt user"]
  Ask -->|Allow| Allow
  Ask -->|Deny| Deny
```

1. **`YOLO` bypass**: In `YOLO` mode, the gate allows the call immediately without running `PermissionRequest` hooks or prompting. `PreToolUse` safety hooks still run beforehand.
2. **`PermissionRequest` hooks**: Command and plugin hooks run in order with the current session mode and read-only status. Returning `allow` permits execution immediately, `deny` blocks it immediately, and `ask` falls back to prompting. When a plugin invokes a tool or requests permission, that plugin is excluded from handling its own request to prevent self-deadlock.
3. **Read-only pass-through**: When no hook decides and no custom handler opts into inspecting every call, tools declared read-only are allowed without prompting. Mutating tools in both `Manual` and `Auto` modes (including when a classifier returns no opinion, times out, or errors) and explicit permission requests skip pass-through and fall back to prompting.
4. **Interactive prompt or fail closed**: In an interactive session, `ox` checks the in-memory session rule cache first and prompts the user when no rule matches. In headless runs without an interactive prompt, unresolved requests fail closed and are denied.

## Auto-Mode Classifier Setup

To approve routine workspace file edits (`edit` / `write`) deterministically with zero LLM latency, enable `[file_edits]` in `$XDG_CONFIG_HOME/ox/guard.toml` or a trusted `<workdir>/.ox/guard.toml` (or inline under `[guard.file_edits]` in `config.toml`):

```toml title="guard.toml"
[file_edits]
enabled = true
# Built-in defaults (from ox-plugin-guard default.toml):
# session_modes = ["manual", "auto"]
# allow_paths = ["$WORKSPACE"]
# ask_paths = [
#   "**/.git/hooks/**",
#   "**/.ox/**",
#   "~/.ssh/**",
# ]
# deny_paths = []
# Extend defaults without replacing them:
# allow_paths_append = ["~/shared-docs/**"]
# ask_paths_append = ["$WORKSPACE/deploy/**"]
# deny_paths_append = ["**/secrets/**"]
```

`[file_edits]` applies tri-state precedence: `deny_paths` (hard `deny`, skipping `ask_paths`, `allow_paths`, and `[auto_classifier]`) → `ask_paths` (always `ask`, requiring explicit confirmation and failing closed in headless runs) → `allow_paths` (auto-`allow`) → fallback to custom `[[rules]]` and `[auto_classifier]`. Target paths are canonicalized across `..` segments and symlinks so escapes outside allowed roots cannot bypass checks, and `$WORKSPACE` / `$WORKSPACE/...` expand to the canonicalized session working directory in `allow_paths`, `ask_paths`, and `deny_paths`.

Configuration composes across three layers: built-in `default.toml` (Layer 0) ← global `$XDG_CONFIG_HOME/ox/guard.toml` or `[guard]` in `config.toml` (Layer 1, which can replace or extend Layer 0 lists) ← trusted `<workdir>/.ox/guard.toml` (Layer 2, non-weakening on both `ask_paths` and `deny_paths`, so a project config can only extend and never weaken global protections). See [ox-plugin-guard README](../../../plugins/ox-plugin-guard/README.md#workspace-file-edit-policy-file_edits) for the full `[file_edits]` schema.

To pair deterministic file edits with an LLM classifier for other mutating tools (such as `bash`), enable `[auto_classifier]` in `guard.toml` (or `[guard.auto_classifier]` in `config.toml`) and point it at a fast profile or small model:

```toml title="guard.toml"
[auto_classifier]
enabled = true
profile = "fast" # or model = "<fast-model-id>"
```

Define the matching `fast` profile in `config.toml`:

```toml title="config.toml"
[profiles.fast]
model = "haiku"
reasoning_effort = "low"
```

Deterministic rule-based plugins and custom `PermissionRequest` command hooks also unlock `Auto` mode without an LLM classifier. See [ox-plugin-guard README](../../../plugins/ox-plugin-guard/README.md) for all `[file_edits]`, `[auto_classifier]`, and custom `PermissionRequest` options.

## Post-`PreToolUse` Ordering

In the agent loop, `PreToolUse` hooks run before the transcript summary is built, before the tool call is displayed, and before the permission gate:

- If a `PreToolUse` hook rewrites tool arguments via `updatedInput`, both the transcript summary and the TUI approval prompt display the rewritten arguments.
- If a `PreToolUse` hook blocks the call, `ox` records the blocked tool call and an error result without invoking the permission gate or executing the tool.

## Interactive Approval

When the interactive TUI prompts for permission, it opens a confirmation overlay defaulting to **Allow once** (`Esc` denies):

![Interactive permission confirmation overlay defaulting to Allow once](../../assets/tui/permission-confirm.webp)

| Key | Choice                    | Effect                                                          |
| --- | ------------------------- | --------------------------------------------------------------- |
| `y` | **Allow once** (default)  | Allows this invocation                                          |
| `a` | **Allow in this session** | Allows matching invocations for the rest of the current session |
| `n` | **Deny**                  | Denies this invocation                                          |
| `d` | **Deny in this session**  | Denies matching invocations for the rest of the current session |

When a request is cacheable, the prompt shows the session rule it will record (the tool name for non-shell tools, or the command prefix for plain `bash` commands). Complex shell syntax (redirections, subshells, variable expansions, wrappers like `sudo` or `sh`) and `exit_plan_mode` cannot be cached and show only `y` and `n`. Session decisions stay in memory only and clear when you switch sessions or exit.

## Persistent Policy via External Plugins

Interactive session choices are ephemeral and never written to disk. Teams or workflows that need persistent allowlists, pattern-based rules, or custom policy caches can implement them in external `PermissionRequest` hooks or out-of-process plugins (see [Hooks] and [Plugin Methods]).

## Sandbox Control-Surface Invariants

When running `ox` alongside OS-level or container sandboxes, treat the host policy and persistence files as control surfaces outside the sandboxed write boundary:

- **Read-only / outside writable workspace**: `config.toml`, hook scripts, plugin binaries, `$XDG_STATE_HOME/ox/trusted.toml`, and `$XDG_STATE_HOME/ox/stats.db` must not be writable by untrusted tools executed inside the sandbox.
- **No self-escalation via plugins**: Tool calls initiated by plugins pass through the same unified gate, and spawned subagents inherit the parent session's interactive approval channel.

[Hooks]: ../extensions/hooks.md
[Plugin Methods]: ../plugins/methods.md
