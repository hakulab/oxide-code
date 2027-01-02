---
title: Building Plugins
description: Guide to writing out-of-process oxide-code plugins over stdio JSON-RPC 2.0.
---

`oxide-code` (`ox`) exposes every major agent surface to out-of-process plugins over stdio newline-delimited JSON-RPC 2.0 (NDJSON), so you can write plugins in any language that reads stdin and writes stdout.

See [Plugin Protocol] for the full wire specification and JSON schemas, and [Plugin UI] for ANSI statusline rendering, fullscreen views, and structured tool display blocks.

## Why Build on `ox`

- **Zero language lock-in**: Each plugin is a standalone executable spawned by the host over stdio NDJSON, with no Rust crate dependency on host internals.
- **Language-agnostic ANSI UI**: Any language that can emit ANSI SGR lines over JSON-RPC can build custom statuslines and fullscreen interactive views using the host-supplied `context.render` viewport dimensions, glyph settings, and pre-rendered `ansi` palette.
- **One protocol for every surface**: A single plugin process can provide tools, slash commands, lifecycle hooks, system prompt sections, attachment converters, compaction, and contextual hints.
- **Declarative configuration**: Users configure plugins under `[[plugins]]` in `config.toml`, passing custom `env` variables and an arbitrary `config` object that `ox` forwards in `initialize`.
- **Safe defaults and graceful lifecycle**: The host pipes plugin stderr and forwards lines to diagnostic logs, enforces per-request timeouts (`timeout_ms`), sends `shutdown`, and terminates the child process on exit.

## Configuring a Plugin

Register a plugin executable in [`config.toml`][Configuration] under `[[plugins]]`:

```toml title="config.toml"
[[plugins]]
name = "my-plugin"
command = ["/path/to/my-plugin", "--stdio"]
timeout_ms = 30000
env = { MY_PLUGIN_MODE = "strict" }
config = { retries = 3 }
```

After spawning the process, `ox` sends [`initialize`][proto-initialize] with `protocol_version`, `supported_protocol_versions`, `capabilities`, and `config`. Your plugin responds with a JSON manifest declaring the capabilities it provides.

## Extension Points

### Custom Tools

Declare tools with JSON Schema `input_schema` entries in the manifest's `tools` array. When the model invokes a plugin tool, the host sends [`tool/call`][proto-tool-call] with `name` and `arguments` and returns `{ content, is_error }` to the model.

### Slash Commands

Declare slash commands in the manifest's `commands` array (with optional `default_keybinding`) or serve them dynamically via [`command/list`][proto-command-list].

- Use [`command/invoke`][proto-command-invoke] to receive the raw argument string alongside runtime `context` and return `{ content, description, mode, view? }` (see [`command/invoke`][proto-command-invoke] for supported `mode` values).
- Return an optional `view` payload of ANSI SGR lines (multi-tab `tabs` or single-tab `{ title?, lines }`) to open the fullscreen interactive shell with tabs, filters, scrolling, and debounced resize refreshes. Headless hosts ignore `view` and fall back to `content` and `mode`. See [Plugin UI][plugin-ui-views].
- Plugins that persist telemetry or local state subscribe to lifecycle hooks (`TurnEnd`, `PostToolUse`) and manage their own storage under `$XDG_STATE_HOME/ox/` or a path configured in `[[plugins]].config`.

### Custom Compaction

Set `"compaction": true` in the plugin manifest to handle automatic and `/compact` [conversation compaction][compaction] via [`compaction/compact`][proto-compaction-compact], receiving older `messages`, compaction context, and prompt overrides. See [Compaction][compaction] for fallback behavior when no compaction plugin is active.

### Lifecycle Hooks

Subscribe to [lifecycle events] in the manifest's `hooks` array with optional `matchers` and `on_error` fields. The host delivers [`hook/invoke`][proto-hook-invoke] with the same JSON hook payload used by command hooks, letting your plugin inspect, block, or rewrite tool inputs.

### System Prompt Sections

Inject domain-specific instructions into the [system prompt][System Prompt] by returning static `prompt_sections` in the manifest or implementing [`prompt/sections`][proto-prompt-sections] to compute sections dynamically for the current working directory (`cwd`).

### Attachment Converters

Advertise supported MIME types or wildcard patterns in the manifest's `attachment_converters` array. When a model does not accept an attachment's media type or size natively, the host calls [`attachment/convert`][proto-attachment-convert] with inline `data_base64` or a local file `path`, and your plugin returns wire-neutral content block objects.

### Contextual TUI Hints

Surface lightweight, contextual tips in the TUI status row (or optional `"hints"` slot) either statically through the manifest's `hints` array or dynamically during a request with the `host/emit_hint` callback. To keep the interface uncluttered, `ox` enforces anti-abuse guardrails on plugin hints:

- **Namespacing**: Hint IDs are namespaced as `<plugin_name>:<id>` so plugins cannot collide with built-in or third-party hints.
- **Sanitization**: Hint text is sanitized before display.
- **Priority clamping**: Plugin hint priorities are clamped to the allowed plugin range.
- **Rate-limiting**: Per-hint show caps, cooldowns, and minimum intervals from [`[tui.hints]`][tui-hints] apply automatically.

## Host Callbacks

While handling an in-flight request or asynchronously after `initialize`, a plugin can send JSON-RPC requests or notifications back to the host on stdout. See [Plugin Callbacks] for full parameter and result schemas, and [Plugin-to-Host Callbacks] for concurrency and error rules:

| Method                | Purpose                                                                                              |
| --------------------- | ---------------------------------------------------------------------------------------------------- |
| `host/log`            | Emit structured diagnostic logs to the host log stream                                               |
| `host/ask_permission` | Prompt the user through the [host permission gate][Permissions] before sensitive work                |
| `host/invoke_tool`    | Call another registered tool through the host                                                        |
| `host/complete`       | Request a one-shot LLM completion from the configured provider                                       |
| `host/emit_hint`      | Emit a dynamic contextual hint to the TUI status row (or optional `"hints"` slot)                    |
| `host/send_message`   | Deliver a direct or broadcast message through the active [agent mailbox][Subagents]                  |
| `host/list_peers`     | List registered peer identifiers and live cross-process `ox` sessions                                |
| `host/standing_state` | Report active standing hook count to keep daemons and workspaces alive                               |
| `host/notice`         | Update or clear a keyed plugin status notice                                                         |
| `host/enqueue_prompt` | Enqueue a prompt into a live or persisted session (waking idle, hydrating stopped, or steering busy) |
| `host/select`         | Present an interactive single-choice picker overlay in TUI hosts                                     |
| `host/list_commands`  | Query the live catalog of registered slash commands and keymap actions                               |

## Next Steps

- [Plugin Protocol]: Transport, lifecycle, configuration, callbacks, and cancellation.
- [Plugin Methods]: Host-to-plugin request and response schemas for tools, commands, hooks, prompts, attachments, and compaction.
- [Plugin Callbacks]: Plugin-to-host `host/*` callback schemas for logging, permissions, tools, completions, hints, and messaging.
- [Plugin UI]: Shared render context, ANSI statuslines, fullscreen view shell, and structured tool display blocks.
- [Official Plugins]: Full catalog of shipped plugins under `plugins/`, installation, configuration, and reference implementations.
- [Configuration]: Layering `[[plugins]]` and distributing plugins via `package_roots`.

[compaction]: ../reference/core/compaction.md
[Configuration]: ../reference/core/configuration.md
[lifecycle events]: ../reference/extensions/hooks.md#lifecycle-events
[Official Plugins]: ../reference/plugins/index.md
[Permissions]: ../reference/core/permissions.md
[Plugin Callbacks]: ../reference/plugins/callbacks.md
[Plugin Methods]: ../reference/plugins/methods.md
[Plugin Protocol]: ../reference/plugins/protocol.md
[Plugin UI]: ../reference/plugins/ui.md
[Plugin-to-Host Callbacks]: ../reference/plugins/protocol.md#plugin-to-host-callbacks
[plugin-ui-views]: ../reference/plugins/ui.md#fullscreen-plugin-view-shell
[proto-attachment-convert]: ../reference/plugins/methods.md#attachmentconvert
[proto-command-invoke]: ../reference/plugins/methods.md#commandinvoke
[proto-command-list]: ../reference/plugins/methods.md#commandlist
[proto-compaction-compact]: ../reference/plugins/methods.md#compactioncompact
[proto-hook-invoke]: ../reference/plugins/methods.md#hookinvoke
[proto-initialize]: ../reference/plugins/protocol.md#initialize
[proto-prompt-sections]: ../reference/plugins/methods.md#promptsections
[proto-tool-call]: ../reference/plugins/methods.md#toolcall
[Subagents]: ../reference/extensions/subagents.md
[System Prompt]: ../reference/core/system-prompt.md
[tui-hints]: ../reference/tui/tui.md#tuihints
