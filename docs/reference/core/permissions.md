---
title: Permissions
description: Session modes, tool permission evaluation, classifier setup, interactive approval, and sandbox boundaries.
sidebar:
  order: 6
---

Every tool call in `oxide-code`, whether issued by the main agent, a spawned [subagent][Subagents], or a [plugin][Official Plugins], passes through the same unified permission gate before executing.

## Session Modes

The session mode controls tool access and approval. Set the initial mode with `--mode <auto|plan|manual|yolo>` on the CLI or `session_mode` in `config.toml` (CLI overrides config), and switch it interactively with [`Shift+Tab`][Keybindings] or [`/mode`][Commands] `[auto|plan|manual|yolo]`. Only you can change it.

| Mode     | Tool access                            | Approval behavior                                                                                                                    |
| -------- | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `Manual` | All registered tools                   | Allows read-only calls and prompts before mutating calls unless a hook decides otherwise                                             |
| `Auto`   | All registered tools                   | Delegates approval to `PermissionRequest` hooks and prompts for unresolved mutating calls (default with an active classifier)        |
| `Plan`   | Read-only tools and teammate messaging | Injects planning guidance and requires confirmation when the root agent calls `exit_plan_mode`                                       |
| `YOLO`   | All registered tools                   | Bypasses `PermissionRequest` checks while still running `PreToolUse` safety hooks, with a high-contrast warning badge and TUI notice |

An active plugin declaring `capabilities.permission_classifier = true` (such as `ox-plugin-guard` with `[auto_classifier]` enabled by default or a global `PermissionRequest` rule covering `Auto`) or a `PermissionRequest` command hook unlocks `Auto` mode. Subscribing to `PermissionRequest` from a plugin without `permission_classifier = true`, or enabling Stage 1 deterministic policies (`[file_edits]`, `[commands]`, `[mcp]`) alone without `[auto_classifier]`, does not unlock `Auto` mode.

When `ox-plugin-guard` is installed with its built-in defaults, `ox` starts in `Auto` mode. Without a classifier (for example when `guard` is disabled or `[auto_classifier]` is disabled), `ox` defaults to `Manual`, hides `Auto` from the mode picker and `Shift+Tab`, and shows a setup hint on `/mode auto`.

- `--mode auto` fails immediately if startup can determine that no classifier is available.
- `session_mode = "auto"` falls back to `Manual` with a warning.
- While the TUI loads plugins, either request can start in `Manual` and switch to `Auto` once a classifier loads. If none loads, the TUI warns and stays in `Manual`. A mode you select during startup takes precedence.

In `Plan` mode, agents can use read-only tools and teammates can still send messages. Only the root agent can call `exit_plan_mode` to request a mode change. The request bypasses `PermissionRequest` hooks and requires interactive confirmation (failing closed in headless runs). Approval switches the session to `Auto` (when a classifier is active) or `Manual` otherwise.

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
  Yolo -->|No| Policy("Stage 1: Policy hooks")
  Policy -->|Allow| Allow
  Policy -->|Deny| Deny(["Deny"])
  Policy -->|Ask| ForcedInteractive("Interactive?")
  ForcedInteractive -->|No| FailClosed(["Fail closed"])
  ForcedInteractive -->|Yes| ForcedPrompt["Prompt user, uncached"]
  Policy -->|None| Cache("Session permission cache")
  Cache -->|Allow| Allow
  Cache -->|Deny| Deny
  Cache -->|Miss| Classifier("Stage 2: Classifier hooks")
  Classifier -->|Allow| Allow
  Classifier -->|Deny| Deny
  Classifier -->|"None + read-only"| Allow
  Classifier -->|"Ask / mutating"| Interactive("Interactive?")
  Interactive -->|No| FailClosed
  Interactive -->|Yes| Ask["Prompt user"]
  ForcedPrompt -->|Allow| Allow
  ForcedPrompt -->|Deny| Deny
  Ask -->|Allow| Allow
  Ask -->|Deny| Deny
```

1. **`YOLO` bypass**: In `YOLO` mode, the gate allows the call immediately without running `PermissionRequest` hooks, checking the session cache, or prompting. `PreToolUse` safety hooks still run beforehand.

2. **Stage 1 (`Policy`) `PermissionRequest` hooks**: Command hooks and plugin subscriptions in the `policy` stage, such as `ox-plugin-guard`'s deterministic `[file_edits]`, `[commands]`, and `[mcp]` policies, run first:

   - `deny` blocks immediately.
   - `allow` permits execution immediately except for unsandboxed `bash` calls (`sandbox: false`), which continue down the gate.
   - `ask` skips the session cache and Stage 2 and jumps directly to an uncacheable interactive confirmation prompt (or fails closed in headless runs) so a broad session rule cannot bypass protected Stage 1 `ask` rules (`[file_edits]`, `[commands]`, `[mcp]`).

3. **Session permission cache**: When the fallback handler maintains an in-memory session cache (such as the interactive TUI or ACP host), a cached `allow` or `deny` from an earlier session choice short-circuits before invoking Stage 2 classifiers.

4. **Stage 2 (`Classifier`) `PermissionRequest` hooks**: Plugin subscriptions in the `classifier` stage, such as `ox-plugin-guard`'s `PermissionRequest` `[[rules]]` and `[auto_classifier]`, run on a cache miss:

   - `deny` blocks immediately.
   - `allow` permits execution immediately, including unsandboxed `bash` calls in `Auto` mode when the classifier approves the command and its `reason`. Outside `Auto` mode, unsandboxed `bash` still escalates past `allow`.
   - `ask` or no opinion falls through.
   - When a plugin invokes a tool or requests permission, that plugin is excluded from handling its own request in both stages to prevent self-deadlock.

5. **Read-only pass-through, interactive prompt, or fail closed**:

   - When no hook decides and no custom handler opts into inspecting every call, tools declared read-only (other than unsandboxed `bash`) are allowed without prompting.
   - Mutating tools in both `Manual` and `Auto` modes (including when a classifier returns no opinion, times out, or errors) and explicit permission requests prompt the user in interactive sessions or fail closed in headless runs.

## Auto-Mode Classifier Setup

`ox-plugin-guard` is auto-enabled by default with both `[file_edits]` and `[auto_classifier]` enabled in its built-in Layer 0 defaults (`default.toml`). Out of the box, `ox` starts in `Auto` mode and approves routine workspace file edits (`edit` / `write`) deterministically with zero LLM latency in both `Auto` and `Manual` modes.

`[file_edits]` evaluates `edit` and `write` with `deny_paths` → `ask_paths` → `allow_paths` precedence across built-in defaults, global config, and non-weakening project overlays, canonicalizing target paths across `..` and symlinks. Optional `[commands]` and `[mcp]` sections provide the same `deny` → `ask` → `allow` Stage 1 evaluation for `bash` commands and qualified MCP tools (`<server>__<tool>`). See [ox-plugin-guard][ox-plugin-guard-file-edits] for defaults, `*_append` fields, and layering rules.

To customize `[auto_classifier]`, such as routing classification to a faster profile or configured `[models.<key>]` alias or extending the declarative policy, add an `[auto_classifier]` section in global `$XDG_CONFIG_HOME/ox/guard.toml` or `[guard.auto_classifier]` in `config.toml`. Omitting `enabled` preserves the Layer 0 default (`enabled = true`):

```toml title="guard.toml"
[auto_classifier]
profile = "fast" # or model = "<models-key>" (a [models.<key>] alias)
# Optional declarative policy composition (`"$defaults"` expands built-in rules in place):
# environment = ["Local development workstation."]
# allow = ["$defaults", "Running local docker compose commands."]
# soft_deny = ["$defaults", "Any command targeting production clusters."]
```

To return to `Manual` mode while keeping deterministic workspace file edits active, disable `[auto_classifier]` in global `guard.toml` or `config.toml`. To prompt on workspace file edits as well, disable `[file_edits]`:

```toml title="config.toml"
[guard.auto_classifier]
enabled = false

# Optional: also prompt on workspace edit / write calls.
# [guard.file_edits]
# enabled = false
```

Project overlays (`<workdir>/.ox/guard.toml`) always ignore `[auto_classifier]` so global classifier policy remains authoritative. `ox` forwards the latest user-authored prompt (capped at 2 KiB, captured before `UserPromptSubmit` hook injection and updated only on user turns or user steering) to `PermissionRequest` hooks in `prompt`, which `[auto_classifier]` renders inside `<user_intent>` ahead of `<tool_call>`.

In `Auto` mode, `[auto_classifier]` evaluates mutating tool calls against `<user_intent>` and returns a decisive `allow` or `deny` verdict, passing denial reasons back to the agent without a blocking modal. Interactive `ask` confirmation is reserved for Stage 1 deterministic `ask` rules (`[file_edits]`, `[commands]`, `[mcp]`), custom `PermissionRequest` rules, and classifier errors or timeouts (`on_error = "ask"`). Declarative `soft_deny` entries configure the `## Deny` policy bullets.

Use a configured `[models.<key>]` alias for `model` so `ox` routes to that alias's provider even when the active session switches providers. An unrecognized `model` string is sent as a raw wire model ID to the active session's current provider. See [ox-plugin-guard] for all `[file_edits]`, `[commands]`, `[mcp]`, `[auto_classifier]`, and custom `PermissionRequest` options.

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

Session permission caching rules:

- **Cacheable keys**: Cacheable prompts display the session rule they will record (the tool name for non-shell tools, or the command prefix for plain `bash` commands).
- **Sandbox separation**: Sandboxed and unsandboxed `bash` commands use distinct session keys (`bash: <prefix>` vs `bash (unsandboxed): <prefix>`), so approving a sandboxed command never authorizes its unsandboxed equivalent.
- **Uncacheable requests**: Complex or indirect shell syntax (see [`cache.rs`][permissions-cache]), non-boolean `sandbox` values, `exit_plan_mode`, and prompts triggered by a Stage 1 `policy` `ask` verdict show only `y` and `n`.
- **In-memory lifetime**: Session decisions stay in memory only and clear when you switch sessions or exit.

When a prompt opens while you are actively typing, overlay keys are briefly guarded (`keys guarded`) until typing pauses, as described in [Confirmation][keybindings-confirmation].

## Persistent Policy via External Plugins

Interactive session choices are ephemeral and never written to disk. Teams or workflows that need persistent allowlists, pattern-based rules, or custom policy caches can implement them in external `PermissionRequest` hooks or out-of-process plugins (see [Hooks] and [Plugin Methods]).

## Sandbox Control-Surface Invariants

When OS-level sandboxing (`[sandbox]` in [Configuration][configuration-sandbox]) is enabled:

- **Execution and file enforcement**: `ox` runs `bash` commands inside the host OS sandbox (macOS Seatbelt or Linux `bwrap` + Landlock + seccomp) and enforces path boundaries in built-in file tools when `enforce_file_tools = true`.
- **Unsandboxed escalation**: Calling `bash` with `sandbox: false` requires a non-empty `reason` and always escalates past Stage 1 `policy` `allow` hooks. In `Auto` mode, a Stage 2 `classifier` hook can evaluate the unsandboxed command against its `reason`. Outside `Auto` mode (or when no classifier approves), unsandboxed `bash` escalates to interactive approval with its separate `bash (unsandboxed): <prefix>` key or fails closed in headless runs unless `YOLO` mode is active.
- **Permission-error hints**: When a sandboxed `bash` command exits non-zero with a permission or read-only filesystem error, `ox` reports the sandbox backend, writable roots (with your home directory redacted), and recovery options (`[sandbox].writable_paths` or one-off `sandbox: false`). For background tasks, `bash_output` retains the hint even after the error scrolls out of the output tail.

When running `ox` alongside OS-level or container sandboxes, treat the host policy and persistence files as control surfaces outside the sandboxed write boundary:

- **Read-only / outside writable workspace**: [`config.toml`][Configuration], hook scripts, plugin binaries, [`$XDG_STATE_HOME/ox/trusted.toml`][Project Trust], and [`$XDG_STATE_HOME/ox/stats.db`][Stats Plugin] must not be writable by untrusted tools executed inside the sandbox.
- **Narrow user-declared write paths or dedicated boundaries**: Keep `[sandbox].writable_paths` scoped to specific directories (such as `$XDG_DATA_HOME/agent-memory`) when a workflow needs direct filesystem writes outside `workdir`. Use dedicated external `[[plugins]]` or `[mcp]` servers when persistent host state should remain isolated behind a typed tool boundary.
- **No self-escalation via plugins or package roots**: Tool calls initiated by plugins pass through the same unified gate, spawned subagents inherit the parent session's interactive approval channel, and plugins or package roots cannot self-declare `[sandbox]` paths or settings.

[Commands]: ../tui/commands.md#session-modes
[Configuration]: configuration.md
[configuration-sandbox]: configuration.md#sandbox
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md#global-and-session
[keybindings-confirmation]: ../tui/keybindings.md#confirmation
[Official Plugins]: ../plugins/index.md
[ox-plugin-guard]: ../../../plugins/ox-plugin-guard/README.md
[ox-plugin-guard-file-edits]: ../../../plugins/ox-plugin-guard/README.md#workspace-file-edit-policy-file_edits
[permissions-cache]: ../../../crates/ox-core/src/permissions/cache.rs
[Plugin Methods]: ../plugins/methods.md
[Project Trust]: trust.md
[Stats Plugin]: ../../../plugins/ox-plugin-stats/README.md
[Subagents]: ../extensions/subagents.md
