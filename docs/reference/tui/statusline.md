---
title: Statusline
description: Bundled ox-plugin-statusline daemon, configurable segments and styles, and one-shot external command mode.
---

The `ox` TUI delegates statusline rendering out of process to the bundled [`ox-plugin-statusline`](../../../plugins/ox-plugin-statusline/README.md) plugin (the default) or a custom one-shot `statusline.command` (up to four rows). Setting `enabled = false` under `[statusline]` collapses the bar to zero height so the composer sits flush at the bottom of the terminal, and if `ox-plugin-statusline` is absent from `PATH` and next to `ox`, the bar collapses gracefully to zero height as well.

## Shared Daemon Architecture

`ox-tui` connects to a single shared `ox-plugin-statusline` daemon over a Unix domain socket across all terminals:

- **One process across sessions**: 100 concurrent `ox` TUIs share 1 `ox-plugin-statusline` process over NDJSON JSON-RPC 2.0, with a shared 2-second TTL cache (and 500-millisecond per-command timeout) for command segments such as `git branch`.
- **Automatic lifecycle**: The first TUI starts the detached daemon on demand (`--socket <path> --idle-timeout 30`), and the daemon exits automatically after 30 seconds with zero connected clients, unlinking the socket file on exit.
- **Socket path and permissions**: Uses `$OX_STATUSLINE_SOCK` when set, then `$XDG_RUNTIME_DIR/ox/statusline.sock`, falling back to `${TMPDIR:-/tmp}/ox-<uid>/statusline.sock`. Missing parent directories are created with `0o700` permissions and the socket is bound with `0o600`. If a live daemon already owns the socket, a newly launched daemon exits cleanly. Stale socket files are removed before binding, while non-socket paths fail with an error.
- **Automatic fallback**: If the Unix socket is unavailable, `ox-tui` falls back to a private stdio `ox-plugin-statusline` child process.

## Bundled Plugin Configuration

By default, `ox-plugin-statusline` renders pill badges split into left and right groups:

- **Left**: Active model display name (falling back to the wire model ID) and context usage formatted as `<pct>%` (or `Ctx: <pct>%` in `plain` and `powerline` styles) when the context window size is known, or `<used>k` otherwise. Context usage changes color across three configurable thresholds (`context_thresholds.warn_pct` and `context_thresholds.error_pct`, defaulting to `50` and `80`).
- **Right**: `expanded` when tool details are expanded (`Ctrl+O`).

All fields under `[statusline]` other than `enabled` and `command` are forwarded verbatim to `ox-plugin-statusline` inside `StatusLineInput.config`.

### Layout Styles (`statusline.style`)

See the [`ox-plugin-statusline` README](../../../plugins/ox-plugin-statusline/README.md) for visual previews of the `pill`, `plain`, and `powerline` styles.

| Style       | Description                                                                                                                                                           |
| ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pill`      | Default. Badge chips with theme-derived backgrounds and 1-cell Unicode icons (rounded caps with the `nerd` preset, padded chips on plain Unicode, `[` / `]` in ASCII) |
| `plain`     | Minimal flush-left segments with an accent model label, configured `status_separator`, and `Ctx: <pct>%` labels                                                       |
| `powerline` | Alternating pill backgrounds joined by chevron transitions with the `nerd` preset (falling back to `>` / `<` on plain Unicode and ASCII)                              |

### Segments

| Segment                                         | Description                                                |
| ----------------------------------------------- | ---------------------------------------------------------- |
| `model`                                         | Active model display name (or wire model identifier)       |
| `context`                                       | Context token usage with 3-tier color thresholds           |
| `expanded`                                      | Shown as `expanded` when tool call details are expanded    |
| `status`                                        | Active agent state (`thinking`, `streaming`, or tool name) |
| `{ command = ["..."] }`                         | First stdout line from an external command as one segment  |
| `{ segment = "...", fg = ..., priority = ... }` | Built-in segment with optional style or priority overrides |
| `{ command = [...], fg = ..., priority = ... }` | Command segment with optional style or priority overrides  |

```toml
[statusline]
enabled = true
style = "pill"
left = [
  { segment = "model", fg = "#1e1e2e", bg = "#cba6f7" },
  "context",
  { command = ["git", "branch", "--show-current"], bg = "#a6e3a1", priority = 80 },
]
right = ["expanded", "status"]

[statusline.context_thresholds]
warn_pct = 50
error_pct = 80
```

To show turn status only in the statusline, include `"status"` in `left` or `right` and set `activity_indicator = false` under [`[tui.chrome]`](tui.md#tuichrome). To hide the bar completely, set:

```toml
[statusline]
enabled = false
```

### Segment Colors and Styling

Segment styles resolve in three layers, from highest to lowest priority:

1. **Per-segment overrides**: inline `fg`, `bg`, `bold`, `dim`, `italic`, and `underlined` fields on `{ segment = "..." }` or `{ command = ["..."] }` entries, using the same `#RRGGBB` hex and ANSI color names as [Themes](themes.md#color-values).
2. **Theme `[statusline]` defaults**: optional `[statusline.model]`, `[statusline.expanded]`, and `[statusline.command]` slots in a custom theme file.
3. **Layout defaults**: derived from the active theme's `overlay.selected`, `chrome.border`, `chrome.muted`, `chrome.status_bar`, and `tool.*` slots.

In `pill` and `powerline` styles, setting `bg` without `fg` automatically picks a contrasting foreground color, and `powerline` updates adjacent chevron transitions to match the custom background. Command segments without an explicit `fg` or `bg` override parse ANSI SGR escape sequences from their first stdout line.

### Narrow-Terminal Priority

Each segment table accepts an optional signed integer `priority` field (`{ segment = "...", priority = ... }` or `{ command = [...], priority = ... }`) that controls which segments stay visible as the terminal narrows. Higher values stay visible longer. When `priority` is omitted, each segment kind uses a default priority:

| Segment    | Default priority |
| ---------- | ---------------- |
| `model`    | `100`            |
| `status`   | `60`             |
| `context`  | `50`             |
| `command`  | `40`             |
| `expanded` | `10`             |

Separators, the gap between `left` and `right`, and `pill` or `powerline` chrome are preserved when fitting a row to the terminal width. When a row overflows, whole segments are hidden across both `left` and `right` starting from the lowest `priority`, breaking ties by hiding `right` before `left` and then rightmost first. Only a sole remaining segment is truncated with an ellipsis to fit, or cleared if even its surrounding chrome does not fit in the available width.

## One-Shot External Command Mode

Setting `command` under `[statusline]` replaces `ox-plugin-statusline` and runs that command on each state change, rendering up to 4 stdout lines (dropping empty trailing lines) and sizing the statusline slot to match:

```toml
[statusline]
command = ["my-statusline", "--compact"]
```

`ox` sends the same enriched `StatusLineInput` JSON payload to `ox-plugin-statusline` `render` RPC calls and to `statusline.command` stdin (`model.display_name` is omitted when empty, `context.window_size` is `null` when unknown, and `expanded` is omitted when `false`):

```json
{
  "cwd": "/path/to/repo",
  "model": { "id": "gemini-4-hydrogen", "display_name": "Gemini 4 Hydrogen" },
  "context": { "used_tokens": 12000, "window_size": 1048576 },
  "status": "idle",
  "width": 104,
  "expanded": true,
  "theme": {
    "status_bar": { "fg": "#cdd6f4", "bg": "#313244" },
    "selected": { "fg": "#1e1e2e", "bg": "#b4befe", "bold": true }
  },
  "glyphs": { "nerd": true, "status_separator": " · " },
  "config": { "style": "pill" }
}
```

Each rendered line is parsed with an ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers.

## Plugin CLI and RPC

Running `ox-plugin-statusline` with no arguments starts a private stdio NDJSON-RPC 2.0 server loop.

| Flag              | Value  | Description                                                                        |
| ----------------- | ------ | ---------------------------------------------------------------------------------- |
| `--once`          | None   | Read one `StatusLineInput` JSON object from stdin, write rendered lines, and exit. |
| `--socket`        | `PATH` | Run as a shared Unix-socket NDJSON-RPC 2.0 daemon at `PATH`.                       |
| `--idle-timeout`  | `SECS` | Idle exit timeout in seconds for `--socket` mode (default `30`).                   |
| `-V`, `--version` | None   | Print the plugin name and version, then exit.                                      |

`--once` and `--socket` are mutually exclusive, and `--idle-timeout` requires `--socket`.

`ox-plugin-statusline` does not use an `initialize` handshake and handles two JSON-RPC methods:

| Method     | Description                                                                                              |
| ---------- | -------------------------------------------------------------------------------------------------------- |
| `render`   | Accepts a `StatusLineInput` payload and returns `{ lines }` containing ANSI SGR-styled status bar lines. |
| `shutdown` | Replies `{}` and exits cleanly over stdio, and returns `-32600` (`Invalid Request`) over `--socket`.     |
