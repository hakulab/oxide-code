---
title: Plugin Methods
description: Host-to-plugin capability requests and plugin-to-host callback JSON-RPC 2.0 schemas.
---

This page documents the host-to-plugin capability requests dispatched after `initialize` and the standardized `host/*` callbacks plugins can send back to the host. See [Plugin Protocol] for transport framing, `[[plugins]]` configuration, `initialize` / `shutdown` lifecycle, and `$/cancelRequest`.

## `tool/call`

Invokes a tool declared in the plugin manifest. Optional context fields are omitted when unset:

- `cwd`: Active session working directory.
- `trusted`: Whether the host trusts `cwd` to load project-local state or configuration (omitted or `false` means untrusted).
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
    }
  }
}
```

`display` carries structured presentation metadata for UI hosts without altering the model-facing `content` string. See [Plugin UI][plugin-ui-tooldisplay] for the `ToolDisplay` block schema and clamping rules.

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
        ]
      }
    ]
  }
}
```

## `command/invoke`

Invokes a plugin slash command with a raw argument string and runtime `context` (see [Plugin UI][plugin-ui-render-context] for optional `session_context` and frontend `render` fields). The host also injects `OX_STATE_DB` into the plugin process environment (unless already configured in `env`) and forwards `state_db_path` in `initialize` so plugins can read `$XDG_STATE_HOME/ox/state.db` directly.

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
      // Optional (omitted when unset). Interactive hosts also pass `render`.
      "cwd": "/workspace",
      "session_id": "session-1",
      "state_db_path": "/home/user/.local/state/ox/state.db",
      "provider": "anthropic",
      "model": "claude-sonnet-5-5",
      "session_context": {
        "model": "claude-sonnet-5-5",
        "latest_context_tokens": 42000,
        "system_tokens": 1200,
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
        // Optional (omitted when unset)
        "provider": "anthropic",
        "session_id": "session-1",
        "context_window": 1000000,
        "auto_compact_threshold_pct": 85,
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
    "mode": "markdown" // "markdown" (default), "system", or "prompt"
  }
}
```

`mode` controls how the host handles `content`:

- `"markdown"` (default): Renders a Markdown transcript entry.
- `"system"`: Appends a plain system notice.
- `"prompt"`: Submits `content` as a user prompt to the agent.

The result may also include an optional `view` object carrying an opaque ANSI-rendered view payload for interactive UI hosts (headless hosts ignore `view` and fall back to `content` and `mode`). See [Plugin UI][plugin-ui-views] for the multi-tab and single-tab shorthand schemas, examples, shell keybindings, resize refresh, and safety caps.

## `hook/invoke`

Invokes a lifecycle hook subscribed in `PluginManifest.hooks`. Parameters match the `HookInput` JSON payload delivered to command hooks (see [Hooks]).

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
      }
    }
  }
}
```

## `prompt/sections`

Optional request that queries dynamic system prompt sections for the current working directory. If a plugin returns `-32601` (`method not found`), the host falls back to the static `prompt_sections` array from `initialize`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "prompt/sections",
  "params": {
    // Optional (omitted when unset)
    "cwd": "/workspace",
    "trusted": true // omitted or false means untrusted workspace
  }
}
```

`trusted` indicates whether the host trusts `cwd` to load workspace-local instructions or configuration. Plugins that read workspace-local files should treat an omitted or `false` value as untrusted.

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "result": {
    "sections": [
      {
        "name": "example_guidelines",
        "content": "Dynamic guidance."
      }
    ]
  }
}
```

## `attachment/convert`

Converts a multimodal attachment into one or more wire-neutral `ContentBlock` items for models that do not accept the original media type or size natively. Plugins advertise supported MIME types or wildcard patterns in `PluginManifest.attachment_converters`.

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
    "data_base64": "<base64>", // mutually exclusive with `path` for local files
    "target_modalities": ["text", "image"] // omitted when empty
  }
}
```

The host supplies either `"data_base64"` for inline payloads or `"path"` for large local files.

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

Summarizes older conversation messages during automatic or manual (`/compact`) compaction. Plugins opt in by setting `"compaction": true` in `PluginManifest`. See [Compaction] for trigger rules and host behavior when no compaction plugin is active.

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
    "focus": "Preserve file paths and error messages",
    "hook_guidance": "Keep open test failures and file paths.",
    "prompt_file": "/workspace/prompts/compact.md",
    "prompt_override": "Summarize key decisions and remaining tasks.",
    "prompt_append": "List modified files at the end.",
    "active_skills": "<active-skills>\n<skill name=\"rust\">\n...\n</skill>\n</active-skills>",
    "subagent_outputs": "<subagent-outputs>\n<subagent profile=\"reviewer\" task=\"Audit parser\">\n...\n</subagent>\n</subagent-outputs>"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "result": {
    "summary": "<compaction-summary>\n## Goal\nFix the failing parser test...\n</compaction-summary>"
  }
}
```

If a plugin returns an unwrapped summary body, the host wraps it in `<compaction-summary>...</compaction-summary>` before inserting or persisting it, leaving preservation or summarization of `active_skills` and `subagent_outputs` to the plugin.

## Host Callbacks

Plugins can send standardized `host/*` JSON-RPC requests or notifications back to the host while handling an in-flight request. See [Plugin-to-Host Callbacks] for concurrency and error rules.

### `host/log`

Emits a structured diagnostic log entry to the host log stream. May be sent as either a request (replying `{}`) or a notification without `id`.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 101,
  "method": "host/log",
  "params": {
    "level": "info",
    "message": "connected to upstream server",
    // Optional (omitted when unset)
    "target": "mcp"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 101,
  "result": {}
}
```

### `host/ask_permission`

Prompts the unified host permission gate (`PermissionRequest` hooks and any attached interactive handler) before executing a sensitive operation (see [Permissions]).

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 102,
  "method": "host/ask_permission",
  "params": {
    "tool_name": "deploy",
    "arguments": {
      "environment": "staging"
    },
    // Optional (omitted when unset)
    "reason": "Deploys build artifacts to staging"
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 102,
  "result": {
    "decision": "allow",
    // Optional (omitted when unset)
    "reason": "Approved by user"
  }
}
```

### `host/invoke_tool`

Invokes another tool registered in the host tool registry after passing through the unified permission gate (see [Permissions]):

- `is_error` defaults to `false` when omitted, and denied or unapproved calls return `is_error: true`.
- To prevent re-entrant deadlocks and recursive `Stop` loops, the host excludes the calling plugin from the permission hook runner and from spawned child hook runners on `invoke_subagent` (with `max_stop_blocks = 0`).

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 103,
  "method": "host/invoke_tool",
  "params": {
    "name": "read",
    "arguments": {
      "path": "Cargo.toml"
    }
  }
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 103,
  "result": {
    "content": "[workspace]\n...",
    // Optional
    "is_error": false // defaults to false, omitted when false
  }
}
```

### `host/complete`

Requests a one-shot LLM completion through the host's configured `[profiles]`, `[models]`, and `[providers]` tables. `profile` and `model` are mutually exclusive.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 104,
  "method": "host/complete",
  "params": {
    "prompt": "Summarize the recent diff.",
    // Optional (omitted when unset)
    "system": "Be concise.",
    "profile": "fast", // mutually exclusive with `model`
    "reasoning_effort": "low",
    "max_tokens": 512
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 104,
  "result": {
    "content": "Updated parser error handling."
  }
}
```

### `host/emit_hint`

Queues a dynamic contextual hint for the TUI hint bar. Hints are normalized to a single line, capped at priority `20`, and subject to the host's TUI rate limits. Returns `accepted: true` when queued for TUI evaluation, or `accepted: false` with a `reason` for invalid hints and non-TUI hosts.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 105,
  "method": "host/emit_hint",
  "params": {
    "id": "review_tip",
    "text": "Run /review to inspect pending changes",
    // Optional
    "priority": 10 // defaults to 0, capped at 20
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 105,
  "result": {
    "accepted": true
  }
}
```

### `host/send_message`

Delivers a message through the active agent mailbox:

- **Direct delivery**: Sends to a registered in-process peer or another live `ox` session (`session:<id>`).
- **Broadcast (`"*"`)**: Sends to every registered in-process peer other than the sender (broadcasts never cross process boundaries).
- **Errors**: Returns `-32602` (`invalid params`) when `to`, `body`, or an explicit `from` is blank, when no agent mailbox is attached, or when `to` names an unknown peer. Returns `-32603` (`internal error`) when a cross-process session peer is unreachable.

Request:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 106,
  "method": "host/send_message",
  "params": {
    "to": "reviewer",
    "body": "Diff is ready for inspection.",
    // Optional (omitted when unset)
    "from": "worker" // defaults to the calling plugin's name
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 106,
  "result": {
    "delivered_to": ["reviewer"]
  }
}
```

### `host/list_peers`

Lists all peer identifiers currently registered in the active agent mailbox together with live cross-process `ox` sessions (`session:<id>`) in sorted order:

- **Parameters**: Accepts either `{}` or `null` for `params`, and returns an empty `peers` array when no agent mailbox is attached.
- **Session metadata (`sessions`)**: Present when other live `ox` sessions are discovered (omitted when empty).

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 107,
  "method": "host/list_peers",
  "params": {}
}
```

Response:

```jsonc
{
  "jsonrpc": "2.0",
  "id": 107,
  "result": {
    "peers": ["lead", "reviewer", "session:abc123"],
    // Optional (omitted when empty)
    "sessions": [
      {
        "peer_id": "session:abc123",
        "session_id": "abc123",
        "pid": 4242,
        "cwd": "/workspace/repo",
        // Optional (omitted when unset)
        "repo_root": "/workspace/repo",
        "title": "Backend"
      }
    ]
  }
}
```

[Compaction]: ../core/compaction.md
[Hooks]: hooks.md#stdin-payload
[Permissions]: ../core/permissions.md
[Plugin Protocol]: plugin-protocol.md
[Plugin-to-Host Callbacks]: plugin-protocol.md#plugin-to-host-callbacks
[plugin-ui-render-context]: plugin-ui.md#shared-rendercontext
[plugin-ui-tooldisplay]: plugin-ui.md#tooldisplay-semantic-presentation-blocks
[plugin-ui-views]: plugin-ui.md#fullscreen-plugin-view-shell
