---
title: Building Plugins
description: Guide to writing out-of-process oxide-code plugins over stdio JSON-RPC 2.0.
---

`oxide-code` (`ox`) keeps its Rust core (`ox-core`) minimal and exposes every major agent surface to out-of-process plugins. Plugins communicate with the host over stdio using newline-delimited JSON-RPC 2.0 (NDJSON), so you can write them in Rust, Python, TypeScript, Go, or any language that reads stdin and writes stdout.

See [Plugin Protocol][plugin-protocol] for the full wire specification and JSON schemas, and [Plugin UI][plugin-ui] for ANSI statusline rendering, fullscreen views, and `ToolDisplay` blocks.

## Why Build on `ox`

- **Zero language lock-in**: Each plugin is a standalone executable spawned by the host over stdio NDJSON, with no Rust crate dependency on `ox-core` internals.
- **Language-agnostic ANSI UI**: Any language that can emit ANSI SGR lines over JSON-RPC can build custom statuslines and fullscreen interactive views using the host-supplied `context.render` viewport dimensions, glyph settings, and pre-rendered `ansi` palette.
- **One protocol for every surface**: A single plugin process can provide tools, slash commands, lifecycle hooks, system prompt sections, attachment converters, compaction, and contextual hints.
- **Declarative configuration**: Users configure plugins under `[[plugins]]` in `config.toml`, passing custom `env` variables and an arbitrary `config` object that `ox` forwards in `initialize`.
- **Safe defaults and graceful lifecycle**: The host pipes plugin stderr and forwards lines to diagnostic logs, enforces per-request timeouts (`timeout_ms`), sends `shutdown`, and terminates the child process on exit.

## Configuring a Plugin

Register a plugin executable in `config.toml` under `[[plugins]]`:

```toml
[[plugins]]
name = "my-plugin"
command = ["/path/to/my-plugin", "--stdio"]
timeout_ms = 30000
env = { MY_PLUGIN_MODE = "strict" }
config = { retries = 3 }
```

After spawning the process, `ox` sends [`initialize`][proto-initialize] with `protocol_version`, `config`, and `state_db_path`. Your plugin responds with a `PluginManifest` declaring the capabilities it provides.

## Extension Points

### Custom Tools

Declare tools with JSON Schema `input_schema` entries in `PluginManifest.tools`. When the model invokes a plugin tool, the host sends [`tool/call`][proto-tool-call] with `name` and `arguments` and returns `{ content, is_error }` to the model.

### Slash Commands and Overriding `/stats`

Declare slash commands in `PluginManifest.commands` (with optional `default_keybinding`) or serve them dynamically via [`command/list`][proto-command-list].

- Use [`command/invoke`][proto-command-invoke] to receive the raw argument string alongside runtime `context` (including `context.render` in interactive TUI hosts) and return `{ content, description, mode, view? }`, where `mode` is `"markdown"`, `"system"`, or `"prompt"`.
- Return an optional `view` payload containing ANSI SGR lines (either multi-tab `tabs` or the single-tab `{ title?, lines }` shorthand) to open the host's fullscreen interactive shell with tab navigation, filters, scrolling, and debounced resize refreshes. Headless hosts ignore `view` and fall back to `content` and `mode`. See [Plugin UI][plugin-ui-views].
- Plugins can override the built-in `/stats` command by advertising a command named `stats`. The host injects `OX_STATE_DB` into the plugin environment and passes `state_db_path` in `initialize` and `command/invoke`, allowing a custom `/stats` plugin to query `$XDG_STATE_HOME/ox/state.db` directly.

### Custom Compaction

Set `"compaction": true` in `PluginManifest` to handle automatic and manual (`/compact`) [conversation compaction][compaction] via [`compaction/compact`][proto-compaction-compact]. The host sends the older `messages`, optional `previous_summary`, user `focus`, `hook_guidance` from `PreCompact` hooks, `trigger`, and active `model`. When no compaction plugin is available or compaction fails, manual `/compact` returns an error, while automatic compaction logs a warning and continues without compacting.

### Lifecycle Hooks

Subscribe to [lifecycle events][lifecycle-events] in `PluginManifest.hooks` with optional `matcher` and `on_error` fields. The host delivers [`hook/invoke`][proto-hook-invoke] with the same `HookInput` payload used by command hooks, letting your plugin inspect, block, or rewrite tool inputs.

### System Prompt Sections

Inject domain-specific instructions into the system prompt by returning static `prompt_sections` in `PluginManifest` or implementing [`prompt/sections`][proto-prompt-sections] to compute sections dynamically for the current working directory (`cwd`).

### Attachment Converters

Advertise supported MIME types or wildcard patterns (such as `"application/pdf"` or `"video/*"`) in `PluginManifest.attachment_converters`. When a model does not accept an attachment's media type or size natively, the host calls [`attachment/convert`][proto-attachment-convert] with either inline `data_base64` or a local file `path`, and your plugin returns wire-neutral `ContentBlock` items such as extracted text or rendered images.

### Contextual TUI Hints

Surface lightweight, contextual tips in the TUI hint bar either statically through `PluginManifest.hints` or dynamically during a request with the `host/emit_hint` callback. To keep the interface uncluttered, `ox` enforces anti-abuse guardrails on plugin hints:

- **Namespacing**: Hint IDs are namespaced as `<plugin_name>:<id>` so plugins cannot collide with built-in or third-party hints.
- **Sanitization**: Hint text is sanitized before display.
- **Priority clamping**: Plugin hint priorities are clamped to the allowed plugin range.
- **Rate-limiting**: Per-hint show caps, cooldowns, and minimum intervals from `[tui.hints]` apply automatically.

## Host Callbacks

While handling an in-flight request, a plugin can send JSON-RPC requests or notifications back to the host on stdout. See [Plugin-to-Host Callbacks][proto-callbacks] for parameter and result fields:

| Method                | Purpose                                                                |
| --------------------- | ---------------------------------------------------------------------- |
| `host/log`            | Emit structured diagnostics (`level`, `message`, optional `target`)    |
| `host/ask_permission` | Prompt the user through the host permission gate before sensitive work |
| `host/invoke_tool`    | Call another registered tool through the host                          |
| `host/complete`       | Request a one-shot LLM completion from the configured provider         |
| `host/emit_hint`      | Emit a dynamic contextual hint to the TUI hint bar                     |

## Official Plugins

The workspace ships official plugins under `plugins/` covering both the `ox-core` plugin protocol and `ox-tui` ANSI rendering:

- [`plugins/ox-plugin-stats/`][ox-plugin-stats]: Implements `/stats` with a standalone ANSI SGR renderer consuming `context.render` to produce a 4-tab fullscreen view (`Overview`, `Models`, `Tools`, `Context`) and timeframe filters.
- [`plugins/ox-plugin-statusline/`][ox-plugin-statusline]: Renders multi-style ANSI SGR statuslines over a shared Unix-socket daemon or stdio.

See [Official Plugins][official-plugins] for the full catalog, installation, configuration, and usage.

## Next Steps

- [Plugin Protocol][plugin-protocol]: Complete NDJSON-RPC 2.0 request, response, and callback schemas.
- [Plugin UI][plugin-ui]: Shared `RenderContext`, ANSI statuslines, fullscreen view shell, and `ToolDisplay` blocks.
- [Official Plugins][official-plugins]: Shipped plugins under `plugins/` as reference implementations.
- [Configuration][configuration]: Layering `[[plugins]]` and distributing plugins via `package_roots`.

[compaction]: ../reference/core/compaction.md
[configuration]: ../reference/core/configuration.md
[lifecycle-events]: ../reference/extensions/hooks.md#lifecycle-events
[official-plugins]: ../reference/plugins/index.md
[ox-plugin-stats]: https://github.com/hakulab/oxide-code/tree/main/plugins/ox-plugin-stats
[ox-plugin-statusline]: https://github.com/hakulab/oxide-code/tree/main/plugins/ox-plugin-statusline
[plugin-protocol]: ../reference/extensions/plugin-protocol.md
[plugin-ui]: ../reference/extensions/plugin-ui.md
[plugin-ui-views]: ../reference/extensions/plugin-ui.md#fullscreen-plugin-view-shell
[proto-attachment-convert]: ../reference/extensions/plugin-protocol.md#attachmentconvert
[proto-callbacks]: ../reference/extensions/plugin-protocol.md#plugin-to-host-callbacks
[proto-command-invoke]: ../reference/extensions/plugin-protocol.md#commandinvoke
[proto-command-list]: ../reference/extensions/plugin-protocol.md#commandlist
[proto-compaction-compact]: ../reference/extensions/plugin-protocol.md#compactioncompact
[proto-hook-invoke]: ../reference/extensions/plugin-protocol.md#hookinvoke
[proto-initialize]: ../reference/extensions/plugin-protocol.md#initialize
[proto-prompt-sections]: ../reference/extensions/plugin-protocol.md#promptsections
[proto-tool-call]: ../reference/extensions/plugin-protocol.md#toolcall
