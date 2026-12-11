---
title: Plugin Methods
description: Host-to-plugin JSON-RPC 2.0 capability request and response schemas for tools, commands, hooks, prompts, attachments, and compaction.
---

This page documents the host-to-plugin capability requests dispatched after `initialize`. See [Plugin Protocol] for transport framing, `[[plugins]]` configuration, `initialize` / `shutdown` lifecycle, `host/*` callbacks, and `$/cancelRequest`.

## `tool/call`

Invokes a tool declared in the plugin manifest. `cwd` is optional (omitted when unset) and carries the active session working directory when the tool is executed through the host tool registry.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "tool/call",
  "params": {
    "name": "example_tool",
    "arguments": { "key": "value" },
    "cwd": "/workspace"
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "content": "output text",
    "is_error": false,
    "display": {
      "summary": "src/lib.rs",
      "preview": "1 line",
      "blocks": [
        {
          "type": "code",
          "lang": "rs",
          "start_line": 1,
          "content": "pub fn greet() {}\n"
        }
      ]
    }
  }
}
```

`display` is optional and carries structured presentation metadata (`summary`, `preview`, and tagged `DisplayBlock` items) for UI hosts without altering the model-facing `content` string. See [Plugin UI][plugin-ui-tooldisplay] for the `ToolDisplay` block schema and clamping rules.

## `command/list`

Optional request that queries the plugin's current slash commands (for dynamic refresh). If a plugin returns `-32601` (`method not found`), the host falls back to the static `commands` array from `initialize`.

Request:

```json
{"jsonrpc":"2.0","id":3,"method":"command/list","params":{}}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "commands": [
      {
        "name": "example:review",
        "description": "Review a pull request",
        "arguments": [
          { "name": "pr", "description": "PR number", "required": true }
        ]
      }
    ]
  }
}
```

## `command/invoke`

Invokes a plugin slash command with a raw argument string and runtime `context` (including optional `session_context` and frontend `render` objects, as documented in [Plugin UI][plugin-ui-render-context]). The host also injects `OX_STATE_DB` into the plugin process environment (unless already configured in `env`) and forwards `state_db_path` in `initialize` so plugins such as a custom `/stats` provider can read `$XDG_STATE_HOME/ox/state.db` directly.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "command/invoke",
  "params": {
    "name": "stats",
    "args": "week",
    "context": {
      "state_db_path": "/home/user/.local/state/ox/state.db",
      "session_id": "session-1",
      "cwd": "/workspace",
      "model": "claude-sonnet-5-5",
      "provider": "anthropic",
      "session_context": {
        "model": "claude-sonnet-5-5",
        "provider": "anthropic",
        "session_id": "session-1",
        "context_window": 200000,
        "latest_context_tokens": 42000,
        "auto_compact_threshold_pct": 85,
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
        "largest_tool_output": ["bash", 1400]
      }
    }
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "result": {
    "content": "## Weekly Usage\n...",
    "description": "Weekly usage summary",
    "mode": "markdown"
  }
}
```

`mode` is optional and controls how the host handles `content`:

- `"markdown"` (default): Renders a Markdown transcript entry.
- `"system"`: Appends a plain system notice.
- `"prompt"`: Submits `content` as a user prompt to the agent.

The result may also include an optional `view` object carrying an opaque ANSI-rendered view payload for interactive UI hosts (headless hosts ignore `view` and fall back to `content` and `mode`). See [Plugin UI][plugin-ui-views] for the multi-tab and single-tab shorthand schemas, examples, shell keybindings, resize refresh, and safety caps.

## `hook/invoke`

Invokes a lifecycle hook subscribed in `PluginManifest.hooks`. Parameters match the `HookInput` JSON payload delivered to command hooks (including optional `session_id`, `last_assistant_message`, and `stop_block_count`).

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "hook/invoke",
  "params": {
    "event": "PreToolUse",
    "cwd": "/workspace",
    "session_id": "session-1",
    "tool_name": "bash",
    "tool_input": { "command": "ls" }
  }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "result": {
    "block": false,
    "systemMessage": "checked",
    "hookSpecificOutput": {
      "updatedInput": { "command": "ls -la" }
    }
  }
}
```

## `prompt/sections`

Optional request that queries dynamic system prompt sections for the current working directory. If a plugin returns `-32601` (`method not found`), the host falls back to the static `prompt_sections` array from `initialize`.

Request:

```json
{"jsonrpc":"2.0","id":7,"method":"prompt/sections","params":{"cwd":"/workspace"}}
```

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

Converts a multimodal attachment into one or more wire-neutral `ContentBlock` items (such as extracted text or rendered images) for models that do not accept the original media type or size natively. Plugins advertise supported MIME types or wildcard patterns (for example `"application/pdf"`, `"video/*"`) in `PluginManifest.attachment_converters`.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "method": "attachment/convert",
  "params": {
    "media_type": "application/pdf",
    "filename": "report.pdf",
    "data_base64": "<base64>",
    "target_modalities": ["text", "image"]
  }
}
```

Large local files may supply `"path"` instead of `"data_base64"`.

Response:

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "result": {
    "blocks": [
      { "type": "text", "text": "Extracted document summary..." }
    ]
  }
}
```

## `compaction/compact`

Summarizes older conversation messages during automatic or manual (`/compact`) compaction. Plugins opt in by setting `"compaction": true` in `PluginManifest`. When no compaction plugin is available, manual `/compact` returns an unavailable error and automatic compaction logs a warning and continues without compacting.

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "method": "compaction/compact",
  "params": {
    "messages": [
      {
        "role": "user",
        "content": [
          { "type": "text", "text": "Fix the failing parser test." }
        ]
      }
    ],
    "previous_summary": "Optional prior summary for incremental compaction",
    "focus": "Preserve file paths and error messages",
    "hook_guidance": "Optional guidance from PreCompact hooks",
    "trigger": "manual",
    "model": "claude-sonnet-5-5",
    "cwd": "/workspace",
    "prompt_file": "/workspace/prompts/compact.md",
    "prompt_override": "Optional inline compaction prompt override",
    "active_skills": "<active-skills>\n<skill name=\"rust\">\n...\n</skill>\n</active-skills>"
  }
}
```

`previous_summary`, `focus`, `hook_guidance`, `cwd`, `prompt_file`, `prompt_override`, and `active_skills` are optional and omitted when unset.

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

If a plugin returns an unwrapped summary body, the host wraps it in `<compaction-summary>...</compaction-summary>` before inserting or persisting it.

[Plugin Protocol]: plugin-protocol.md
[plugin-ui-render-context]: plugin-ui.md#shared-rendercontext
[plugin-ui-tooldisplay]: plugin-ui.md#tooldisplay-semantic-presentation-blocks
[plugin-ui-views]: plugin-ui.md#fullscreen-plugin-view-shell
