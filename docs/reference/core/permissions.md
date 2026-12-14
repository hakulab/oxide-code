---
title: Permissions
description: Unified tool permission gate, post-PreToolUse display ordering, SQLite allowlists, and sandbox control-surface invariants.
---

Every tool invocation in `oxide-code` — whether issued by the root agent, a spawned subagent, or a plugin via `host/invoke_tool` — passes through the same unified permission gate before executing.

## Evaluation Precedence

```mermaid
flowchart TD
  Start([Tool Call]) --> Hooks{PermissionRequest hooks}
  Hooks -->|Allow| Allow([Allow])
  Hooks -->|Deny| Deny([Deny])
  Hooks -->|None & no unspecified handler| Allow
  Hooks -->|Ask or unspecified handler| Allowlist{state.db or ephemeral allowlist match?}
  Allowlist -->|Yes| Allow
  Allowlist -->|No| Handler{Fallback PermissionHandler?}
  Handler -->|None| FailClosed([Ask -> Fail Closed])
  Handler -->|Some| Prompt[Prompt user / handler]
  Prompt -->|Allow| Allow
  Prompt -->|Deny / Ask| Deny
```

1. **`PermissionRequest` hooks**: Command hooks and plugin-subscribed hooks run in order. An explicit `allow` permits execution immediately, and an explicit `deny` blocks execution immediately — **hook `deny` always overrides any persisted allowlist entry**. For plugin callbacks (`host/invoke_tool` and `host/ask_permission`), the calling plugin is excluded from the hook runner to prevent self-deadlock.
2. **Unspecified pass-through**: When no hook rendered a decision and no handler opts into unspecified checks (`handles_unspecified() == false`, as in the interactive TUI), the tool call proceeds without prompting. Explicit `host/ask_permission` requests skip this step so they always consult allowlists and any attached handler.
3. **Granular allowlist check**: Arguments are canonicalized into compact JSON with recursively sorted object keys. Both the active session scope (or ephemeral in-memory session set when `--no-session` is active) and the canonicalized project directory scope are checked for either an exact canonicalized argument match or a tool-wide `""` rule.
4. **Fallback `PermissionHandler`**: If an interactive handler is attached, it prompts the user. If no handler is attached (for example, headless `ox run` when a hook returns `ask`), the gate returns `Ask` and callers fail closed.

## Post-`PreToolUse` Ordering

In the agent loop, `PreToolUse` hooks run before `extract_display_summary`, `AgentEvent::ToolCallStart`, and the permission gate:

- If a `PreToolUse` hook rewrites tool input via `updatedInput`, the transcript summary, the TUI approval prompt, and the allowlist canonicalization all operate on the rewritten arguments.
- If a `PreToolUse` hook blocks the call, `ox` still emits a 1:1 `ToolCallStart` followed by an error `ToolResult` without invoking the permission gate or tool.

## Interactive Approval and Allowlists

When the interactive TUI prompts for permission, it opens a four-choice overlay defaulting to **Deny** (`Esc` also denies):

| Key | Choice             | Effect                                                                             |
| --- | ------------------ | ---------------------------------------------------------------------------------- |
| `y` | **Allow once**     | Allows this single invocation without saving a rule                                |
| `s` | **Allow session**  | Saves an exact canonicalized rule for the active session in `state.db`             |
| `p` | **Allow project**  | Saves an exact canonicalized rule for the canonicalized project root in `state.db` |
| `n` | **Deny** (default) | Denies the invocation                                                              |

Persisted allowlist rules are stored in the `permission_allowlist` table of `$XDG_STATE_HOME/ox/state.db`. `ox` never modifies `config.toml` when saving interactive approvals.

### Managing Allowlists

- **TUI slash command**: `/permissions [list | clear [session|project|all]]` (see [Commands]).
- **CLI subcommand**: `ox permissions list [--session <id> | --project <path>] [--tool <name>] [--json]` and `ox permissions clear <--session <id> | --project <path> | --all> [--tool <name>]` (see [CLI]).

## Sandbox Control-Surface Invariants

When running `ox` alongside OS-level or container sandboxes, treat the host policy and persistence files as control surfaces outside the sandboxed write boundary:

- **Read-only / outside writable workspace**: `config.toml`, hook scripts, plugin binaries, `$XDG_STATE_HOME/ox/trusted.toml`, and `$XDG_STATE_HOME/ox/state.db` must not be writable by untrusted tools executed inside the sandbox.
- **Deny precedence**: Because `PermissionRequest` `deny` outcomes are evaluated before `state.db` allowlists, a policy hook can revoke access even if a prior session or project approval exists.
- **No self-escalation via plugins**: Plugin `host/invoke_tool` calls pass through the same unified gate and propagate the parent's `PermissionHandler` and `StateStore` into spawned subagents.

[CLI]: cli.md#ox-permissions
[Commands]: ../tui/commands.md
