---
title: Plugin Methods
description: Host-to-plugin capability request and response JSON-RPC 2.0 schemas.
sidebar:
  order: 3
---

This page documents the host-to-plugin capability requests dispatched after `initialize`. See [Plugin Protocol] for transport framing, `[[plugins]]` configuration, `initialize` / `shutdown` lifecycle, and `$/cancelRequest`, and [Plugin Callbacks] for plugin-to-host `host/*` callbacks.

| Method                                     | Purpose                                                                   |
| ------------------------------------------ | ------------------------------------------------------------------------- |
| [`tool/call`][tool-call]                   | Invoke a declared tool with JSON arguments and optional workspace context |
| [`command/list`][command-list]             | Dynamically refresh the plugin's slash commands                           |
| [`command/invoke`][command-invoke]         | Execute a slash command with runtime `context` and optional `view`        |
| [`hook/invoke`][hook-invoke]               | Run a subscribed lifecycle hook with the event hook payload               |
| [`prompt/sections`][prompt-sections]       | Return dynamic system prompt sections for `cwd`                           |
| [`prompt/suggest`][prompt-suggest]         | Return an optional inline composer ghost-text suggestion for the draft    |
| [`attachment/convert`][attachment-convert] | Convert an unsupported attachment into wire-neutral content blocks        |
| [`compaction/compact`][compaction-compact] | Summarize older messages during automatic or manual compaction            |
| [`task/cancel`][task-cancel]               | Request cancellation of an active plugin-managed background task          |
| [`task/detach`][task-detach]               | Promote an in-flight foreground `tool/call` to a background task          |
| [`service/restart`][service-restart]       | Restart a single managed sub-service without reloading the owning plugin  |
| [`stats/summary`][stats-summary]           | Query aggregated usage and spend totals over a time window                |
| [`auth/resolve`][auth-resolve]             | Resolve dynamic provider credentials, headers, base URL, and wire hints   |
| [`auth/login`][auth-login]                 | Start interactive provider authentication (cancellable)                   |
| [`auth/status`][auth-status]               | Inspect stored provider authentication status                             |
| [`auth/logout`][auth-logout]               | Clear stored provider credentials                                         |

## `tool/call`

Invokes a tool declared in the plugin manifest. Optional context fields are omitted when unset:

- `cwd`: Active session working directory.
- `trusted`: Whether the host trusts `cwd` to load project-local state or configuration (omitted or `false` means untrusted, see [Project Trust]).
- `session_id`: Active session identifier (for persisted sessions, ACP sessions, and subagents inheriting a parent session).
- `agent_id`: Calling agent identifier (`"root"` for the top-level agent, `"subagent-<N>"` or `"subagent:<name>"` for spawned subagents, or `"teammate:<name>"` for team peers).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "tool/call",
  "params": {
    "name": "example_tool",
    "arguments": {
      "key": "value"
    },
    // Optional (omitted when unset)
    "cwd": "/workspace",
    "trusted": true, // omitted or false means untrusted workspace
    "session_id": "session-1",
    "agent_id": "root"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "content": "output text",
    // Optional
    "is_error": false, // defaults to false, omitted when false
    "display": {
      "summary": "src/lib.rs",
      "preview": "1 line",
      "blocks": [
        {
          "type": "code",
          "content": "pub fn greet() {}\n",
          // Optional
          "lang": "rs",
          "start_line": 1
        }
      ]
    },
    "file_changes": [
      {
        "path": "/abs/path/to/src/lib.rs",
        "existed": true,
        "post_sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        // Optional
        "staged_pre_path": "/tmp/ox-snap-abc123",
        "pre_size_bytes": 42,
        "pre_mode": 420,
        "oversized": false // defaults to false, omitted when false
      }
    ],
    "context_tags": ["skill:rust"] // omitted when empty
  }
}
```

`display` carries structured presentation metadata for UI hosts without altering the model-facing `content` string. See [Plugin UI][plugin-ui-tooldisplay] for the `display` block schema and clamping rules.

`file_changes` is an optional array of `FileChangeSnapshot` entries returned by mutating tools such as `edit` and `write`. When `staged_pre_path` is set, the host validates that it is a non-symlink regular file directly inside the system temporary directory with the `ox-snap-` prefix, ingests up to 10 MiB into content-addressed [session storage][Sessions], and unlinks the temporary file.

## `command/list`

Optional request that queries the plugin's current slash commands for dynamic refresh. If a plugin returns `-32601` (`method not found`), the host falls back to the static `commands` array from `initialize`.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "command/list",
  "params": {}
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "commands": [
      {
        "name": "example:review",
        "description": "Review a pull request",
        // Optional
        "default_keybinding": "ctrl+r",
        "arguments": [
          {
            "name": "pr",
            // Optional
            "description": "PR number",
            "required": true // defaults to false
          }
        ],
        "inline_trigger": "$" // optional inline trigger prefix, omitted when unset
      }
    ]
  }
}
```

## `command/invoke`

Invokes a plugin slash command with a raw argument string and runtime `context`. See [Plugin UI][plugin-ui-render-context] for the interactive `render` field.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "command/invoke",
  "params": {
    "name": "stats",
    "args": "week",
    "context": {
      // Optional (omitted when unset).
      // Interactive hosts also pass `render`.
      "cwd": "/workspace",
      "session_id": "session-1",
      "provider": "anthropic",
      "model": "claude-sonnet-5-5",
      "session_context": {
        "model": "claude-sonnet-5-5",
        "latest_context_tokens": 42000,
        "system_tokens": 1200,
        "instructions_tokens": 700,
        "skills_tokens": 300,
        "mcp_index_tokens": 200,
        "tool_schema_tokens": 2400,
        "compaction_summary_tokens": 0,
        "user_tokens": 800,
        "assistant_tokens": 1500,
        "tool_output_tokens": 3000,
        "reasoning_tokens": 500,
        "attachment_tokens": 256,
        "user_turns": 3,
        "assistant_messages": 4,
        "tool_count": 10,
        "deferred_tools_loaded": 2,
        "tool_result_count": 5,
        "session_input_tokens": 18000,
        "session_cache_read_tokens": 24000,
        "session_cache_write_tokens": 3600,
        // Optional (omitted when unset)
        "model_display_name": "Claude Sonnet 5.5",
        "provider": "anthropic",
        "session_id": "session-1",
        "context_window": 1000000,
        "auto_compact_threshold_pct": 80,
        "compaction_threshold_tokens": 800000,
        "largest_tool_output": ["bash", 1400]
      }
    },
    // Optional (omitted when unset)
    "trusted": true // omitted or false means untrusted workspace
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 4,
  "result": {
    "content": "## Weekly Usage\n...",
    // Optional
    "description": "Weekly usage summary", // omitted when unset
    "mode": "markdown", // "markdown" (default), "system", "prompt", "command", "action", or "none"
    "manifest": { /* full updated PluginManifest when services or tools changed */ },
    "context_tags": ["skill:review"] // omitted when empty
  }
}
```

`mode` controls how the host handles `content`:

- `"markdown"` (default): Presents Markdown output in the host (a scrollable inline info overlay without modifying the transcript in the interactive TUI, or Markdown output in headless hosts).
- `"system"`: Appends a plain system notice.
- `"prompt"`: Submits `content` as a user prompt to the agent.
- `"command"`: Dispatches `content` as a slash command in interactive hosts (must start with `/`, capped at a recursion depth of `1` to prevent infinite loops).
- `"action"`: Executes an allowlisted host keymap action by canonical identifier (for example `"toggle-expand"`).
- `"none"`: Completes silently without modifying the transcript or opening an overlay (useful when the user cancels a `host/select` picker).

The result may also include an optional `view` object with an ANSI-rendered payload for interactive UI hosts. Headless hosts ignore `view` and fall back to `content` and `mode`. See [Plugin UI][plugin-ui-views] for `view` schemas, shell controls, resize refresh, and safety caps.

When a command modifies managed sub-services, tools, commands, or prompt sections (such as `/mcp reconnect`), the plugin may include an optional `manifest` object carrying the updated [`PluginManifest`][plugin-manifest]. Hosts replace their cached manifest snapshot and refresh exposed tools, slash commands, dynamic prompt sections, and service status from it.

## `hook/invoke`

Invokes a lifecycle hook subscribed in the manifest's `hooks` array. Parameters match the JSON hook payload delivered on stdin to command hooks (see [Hooks]). On `Stop` events, the host populates `prompt` with the latest user text prompt and `recent_messages` with a bounded window of recent `{ role, content }` conversation messages (omitting inline attachment payloads and truncating large tool outputs).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "hook/invoke",
  "params": {
    "event": "PreToolUse",
    "cwd": "/workspace",
    // Optional (omitted when unset)
    "trusted": true, // omitted or false means untrusted workspace
    "session_id": "session-1",
    // Event-specific (omitted when absent)
    "tool_name": "bash",
    "tool_input": {
      "command": "ls"
    }
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 6,
  "result": {
    // Optional (omitted when unset or false)
    "block": false, // true blocks the operation with `reason`
    "systemMessage": "checked",
    "hookSpecificOutput": {
      "updatedInput": {
        "command": "ls -la"
      },
      "contextTags": ["skill:rust"], // optional, omitted when empty
      "preservedContext": "<active-skills>...</active-skills>", // PreCompact only
      "preservedContextTags": ["skill:rust"] // PreCompact only, omitted when empty
    }
  }
}
```

## `prompt/sections`

Optional request that queries dynamic [system prompt sections][System Prompt] for the current working directory. If a plugin returns `-32601` (`method not found`), the host falls back to the static `prompt_sections` array from `initialize`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "prompt/sections",
  "params": {
    // Optional (omitted when unset)
    "cwd": "/workspace",
    "trusted": true, // omitted or false means untrusted workspace
    "pinned_context": ["review"] // omitted when empty
  }
}
```

`trusted` indicates whether the host trusts `cwd` to load workspace-local instructions or configuration. Plugins that read workspace-local files should treat an omitted or `false` value as untrusted.

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 7,
  "result": {
    "sections": [
      {
        "name": "example_guidelines",
        "content": "Dynamic guidance."
      }
    ],
    // Optional (omitted when empty)
    "context_tags": ["skill:always-policy"]
  }
}
```

## `prompt/suggest`

Optional request that returns an inline single-line ghost-text suggestion for the interactive TUI composer. Plugins advertise support by setting `"prompt_suggest": true` in their manifest `capabilities`. When no loaded plugin advertises `prompt_suggest`, the host issues no `prompt/suggest` requests.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 8,
  "method": "prompt/suggest",
  "params": {
    "draft": "cargo ",
    // UTF-8 byte offset within `draft`
    "cursor": 6,
    // Optional (omitted when unset)
    "cwd": "/workspace",
    "session_id": "session-1"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 8,
  "result": {
    // Optional suffix or full draft completion (omitted or null for no suggestion)
    "suggestion": "test --workspace"
  }
}
```

If a plugin returns a full draft starting with `draft`, the TUI strips the `draft` prefix before rendering. Suggestions are truncated before the first newline, stripped of control characters, and discarded when the composer draft or cursor changes before the response arrives. Returning `-32601` (`method not found`) is treated as no suggestion.

## `attachment/convert`

Converts a multimodal attachment into one or more wire-neutral content block objects for models that do not accept the original media type or size natively (see [`[attachments]`][Configuration]). Plugins advertise supported MIME types or wildcard patterns in the manifest's `attachment_converters` array.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 8,
  "method": "attachment/convert",
  "params": {
    "media_type": "application/pdf",
    // Optional (omitted when unset)
    "filename": "report.pdf",
    // Mutually exclusive with `path` for local files
    "data_base64": "<base64>",
    "target_modalities": ["text", "image"] // omitted when empty
  }
}
```

The host supplies either `"data_base64"` for inline payloads or `"path"` for large local files. Response `blocks` are tagged content block objects (`text`, `attachment`, `reasoning`, `redacted_reasoning`, `tool_call`, or `tool_result`), where returned `attachment` blocks must include a concrete `base64` or `blob_ref` `source`.

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "result": {
    "blocks": [
      {
        "type": "text",
        "text": "Extracted document summary..."
      }
    ]
  }
}
```

## `compaction/compact`

Summarizes older conversation messages during automatic or manual (`/compact`) compaction. Plugins opt in by setting `"compaction": true` in their plugin manifest. See [Compaction] for trigger rules and host behavior when no compaction plugin is active.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 9,
  "method": "compaction/compact",
  "params": {
    "messages": [
      {
        "role": "user",
        "content": [
          {
            "type": "text",
            "text": "Fix the failing parser test."
          }
        ]
      }
    ],
    "trigger": "manual", // "manual" or "auto"
    "model": "claude-sonnet-5-5",
    // Optional (omitted when unset)
    "cwd": "/workspace",
    "trusted": true, // omitted or false means untrusted workspace
    "previous_summary": "## Goal\nInvestigate parser regressions.",
    "previous_modified_files": ["src/parser.rs"],
    "previous_read_files": ["Cargo.toml"],
    "focus": "Preserve file paths and error messages",
    "hook_guidance": "Keep open test failures and file paths.",
    "prompt_file": "/workspace/prompts/compact.md",
    "prompt_override": "Summarize key decisions and remaining tasks.",
    "prompt_append": "List modified files at the end.",
    "session_id": "session-1" // forwarded so plugins echo it on host/complete in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 9,
  "result": {
    "summary": "## Goal\nFix the failing parser test...",
    // Optional (omitted when empty)
    "modified_files": ["src/parser.rs"],
    "read_files": ["Cargo.toml"]
  }
}
```

The host owns the `<compaction-summary>` XML envelope and renders `<modified-files>`, `<read-files>`, optional `PreCompact` `preservedContext` blocks (such as `<active-skills>`), `<subagent-outputs>`, and `<archived-transcript>` blocks one-way from structured compaction metadata.

Request `messages` are `{ role, content }` objects containing tagged content blocks (`text`, `attachment`, `reasoning`, `redacted_reasoning`, `tool_call`, or `tool_result`). Before serializing `compaction/compact`, the host replaces inline `base64` attachment sources with metadata-only `{ "kind": "omitted", "size_bytes": ... }` placeholders so large binary attachments do not bloat or exceed the JSON-RPC frame cap.

Plugins receive plain prior summary prose in `previous_summary` together with structured `previous_modified_files` and `previous_read_files` arrays (omitting the leading prior summary message from `messages`), and return plain Markdown prose in `summary` with structured `modified_files` and `read_files` arrays.

## `task/cancel`

Requests cancellation of an active background task started by the plugin. Plugins advertise support by setting `"background_tasks": true` in their manifest `capabilities`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 10,
  "method": "task/cancel",
  "params": {
    "task_id": "task-1",
    // Optional (omitted when unset)
    "session_id": "session-1" // scopes cancellation to a specific session in multi-session hosts
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 10,
  "result": {
    "cancelled": true // false when no active task matches `task_id` (or `session_id`, when provided)
  }
}
```

## `task/detach`

Requests promoting an in-flight foreground `tool/call` to a background task. Plugins advertise support by setting `"task_detach": true` in their manifest `capabilities` and `"backgroundable": true` on detachable tools. The host sends `task/detach` with the original `tool/call` JSON-RPC `request_id` while continuing to await the original `tool/call` response so completion races return the real output cleanly.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 11,
  "method": "task/detach",
  "params": {
    "request_id": 7
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 11,
  "result": {
    "detached": true // false when no detachable in-flight `tool/call` matches `request_id`
  }
}
```

## `service/restart`

Requests restarting a single managed sub-service (for example one upstream MCP server) without restarting the plugin process or healthy sibling services. Plugins advertise support by setting `"service_restart": true` in their manifest `capabilities`. When unsupported or returning `-32601`, the host falls back to reloading the owning plugin.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 11,
  "method": "service/restart",
  "params": {
    "name": "github"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 11,
  "result": {
    "service": {
      "name": "github",
      "state": "ready", // "ready", "auth_required", "degraded", "failed", or "unknown"
      "summary": "4 tools"
    },
    // Optional refreshed manifest when restarting the service changes
    // tools, commands, prompt sections, or the full services list
    "manifest": {
      "name": "ox-plugin-mcp",
      "version": "0.1.0",
      "protocol_version": 1,
      "tools": [],
      "commands": [],
      "services": [
        {
          "name": "github",
          "state": "ready",
          "summary": "4 tools"
        }
      ]
    }
  }
}
```

## `stats/summary`

Queries aggregated usage and spend totals over a time window with optional filters. Plugins advertise support by setting `"stats_summary": true` in their manifest `capabilities`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 12,
  "method": "stats/summary",
  "params": {
    // Optional ("today", "7d", "30d", or "all", defaults to "today")
    "window": "today",
    // Optional filters (omitted when unset)
    "session_id": "session-1",
    "project_root": "/path/to/repo"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 12,
  "result": {
    "window": "today",
    // Present when `window` is `"today"` (`YYYY-MM-DD` in local time)
    "date": "2026-04-12",
    "turns": 12,
    // Optional (omitted when matching turns have no pricing data)
    "cost_usd": 1.28,
    "input_tokens": 15000,
    "output_tokens": 3200,
    // Optional next local midnight rollover in Unix epoch ms (when known and `window` is `"today"`)
    "resets_at_ms": 1776038400000
  }
}
```

## `auth/resolve`

Resolves provider credentials, optional HTTP headers, dynamic `base_url` override, and optional wire-shaping hints (`wire_hints`) for a configured `[providers.<name>]` entry. Plugins advertise support by setting `"provider_auth": true` in their manifest `capabilities`.

When interactive login is required before credentials can be resolved, the plugin returns JSON-RPC error code `-32010` (`AUTH_REQUIRED`). Requests with `force_refresh: true` are never replayed after a crash to avoid double-spending rotating refresh tokens.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 13,
  "method": "auth/resolve",
  "params": {
    "provider": "openai-sub",
    "wire": "openai",
    // Optional (defaults to false / omitted)
    "force_refresh": false,
    "account": "work"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 13,
  "result": {
    // All fields are optional (omitted when unset)
    "token": "<bearer-token>",
    "headers": {
      "X-Account-Id": "acct_123"
    },
    "base_url": "https://api.example.com/v1",
    "expires_at": 1776038400,
    "wire_hints": {
      "omit_max_output_tokens": true,
      "require_instructions": true
    }
  }
}
```

`wire_hints` carries optional boolean wire-shaping flags (`omit_max_output_tokens`, `require_instructions`) that merge with static `[providers.<name>.wire_hints]` configuration.

## `auth/login`

Starts interactive authentication for a provider (for example browser OAuth PKCE or headless device-code login). Hosts disable the default short RPC timeout for `auth/login`, forbid crash replay, and forward user cancellation via `$/cancelRequest`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 14,
  "method": "auth/login",
  "params": {
    // All fields are optional
    "provider": "openai-sub",
    "account": "work",
    "method": "device",
    "no_browser": false
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 14,
  "result": {
    "authenticated": true,
    // Optional metadata (never secrets)
    "account_id": "acct_123",
    "account_label": "user@example.com",
    "expires_at": 1776038400,
    "message": "Authenticated with OpenAI."
  }
}
```

### `auth/challenge` Notification

While `auth/login` is in flight, the plugin may emit `auth/challenge` notifications to surface verification URLs and one-time device codes to the host (falling back to `host/notice` on older hosts):

```jsonc
{
  "jsonrpc": "2.0",
  "method": "auth/challenge",
  "params": {
    "message": "Open https://auth.example.com/device and enter code ABCD-1234.",
    // Optional
    "verification_url": "https://auth.example.com/device",
    "user_code": "ABCD-1234",
    "expires_in_secs": 900
  }
}
```

## `auth/status`

Queries stored authentication status for a provider and optional account without triggering interactive login.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 15,
  "method": "auth/status",
  "params": {
    // Optional (omitted when unset)
    "provider": "openai-sub",
    "account": "work"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 15,
  "result": {
    "authenticated": true,
    // Optional metadata (never secrets)
    "account_id": "acct_123",
    "account_label": "user@example.com",
    "expires_at": 1776038400,
    "detail": "active"
  }
}
```

## `auth/logout`

Clears stored credentials for a provider and optional account. Crash replay is forbidden.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 16,
  "method": "auth/logout",
  "params": {
    // Optional (omitted when unset)
    "provider": "openai-sub",
    "account": "work"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 16,
  "result": {
    "logged_out": true,
    // Optional
    "message": "Cleared stored credentials."
  }
}
```

[attachment-convert]: #attachmentconvert
[auth-login]: #authlogin
[auth-logout]: #authlogout
[auth-resolve]: #authresolve
[auth-status]: #authstatus
[command-invoke]: #commandinvoke
[command-list]: #commandlist
[Compaction]: ../core/compaction.md
[compaction-compact]: #compactioncompact
[Configuration]: ../core/configuration.md#attachments
[hook-invoke]: #hookinvoke
[Hooks]: ../extensions/hooks.md#stdin-payload
[Plugin Callbacks]: callbacks.md
[Plugin Protocol]: protocol.md
[plugin-manifest]: protocol.md#initialize
[plugin-ui-render-context]: ui.md#shared-render-context
[plugin-ui-tooldisplay]: ui.md#semantic-tool-display-blocks
[plugin-ui-views]: ui.md#fullscreen-plugin-view-shell
[Project Trust]: ../core/trust.md
[prompt-sections]: #promptsections
[prompt-suggest]: #promptsuggest
[service-restart]: #servicerestart
[Sessions]: ../core/sessions.md#storage-and-session-lifecycle
[stats-summary]: #statssummary
[System Prompt]: ../core/system-prompt.md
[task-cancel]: #taskcancel
[task-detach]: #taskdetach
[tool-call]: #toolcall
