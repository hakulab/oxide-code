# Statusline Reference

The `ox` TUI renders a single-row statusline at the bottom of the screen in one of two modes: built-in configurable segments (the default) or full external command replacement.

## Built-in Segment Mode

By default, the statusline displays a clean, icon-free layout split into left and right groups:

- **Left**: Active model identifier and context usage formatted as `Ctx: <pct>% (<used>k/<window>k)` when the context window size is known, or `Ctx: <used>k` otherwise. Context usage changes color across three configurable thresholds (`context_thresholds.warn_pct` and `context_thresholds.error_pct`, defaulting to `50` and `80`).
- **Right**: `expanded` when tool details are expanded (`Ctrl+O`), plus the active agent state (`thinking`, `streaming`, or the running tool name) only while busy.

`StatusLineConfig` exposes `left` and `right` vectors of `StatusSegment` values so callers can reorder or customize the bar:

| Segment           | Description                                                |
| ----------------- | ---------------------------------------------------------- |
| `model`           | Active model identifier                                    |
| `context`         | Context token usage with 3-tier color thresholds           |
| `expanded`        | Shown as `expanded` when tool call details are expanded    |
| `status`          | Active agent state (`thinking`, `streaming`, or tool name) |
| `command([args])` | First stdout line from an external command as one segment  |

## External Command Mode

Setting `statusline.command` replaces the built-in layout with the first line of stdout from an external command. `ox` writes a JSON snapshot to the command's stdin:

```json
{
  "cwd": "/path/to/repo",
  "workspace": { "current_dir": "/path/to/repo" },
  "model": { "id": "gemini-4-hydrogen" },
  "context": { "used_tokens": 12000, "window_size": 200000 },
  "status": "idle"
}
```

The stdout line is parsed with a built-in ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers.
