---
title: Statusline
description: Built-in configurable statusline segments, styles, and external command mode.
---

The `ox` TUI renders a statusline at the bottom of the screen in one of two modes: single-row built-in configurable segments (the default) or external command replacement (up to four rows).

## Built-in Segment Mode

By default, the statusline renders rounded pill badges split into left and right groups:

- **Left**: Active model display name (falling back to the wire model ID) and context usage formatted as `<pct>%` (or `Ctx: <pct>%` in `plain` and `powerline` styles) when the context window size is known, or `<used>k` otherwise. Context usage changes color across three configurable thresholds (`context_thresholds.warn_pct` and `context_thresholds.error_pct`, defaulting to `50` and `80`).
- **Right**: `expanded` when tool details are expanded (`Ctrl+O`).

`StatusLineConfig` is deserialized from TOML by `ox-tui` and exposes `style`, `left`, and `right` fields so callers can choose a layout style and reorder or customize the bar.

### Layout Styles (`statusline.style`)

![Comparison of pill, plain, and powerline statusline styles](../../assets/tui/statusline-styles.webp)

| Style       | Description                                                                                                               |
| ----------- | ------------------------------------------------------------------------------------------------------------------------- |
| `pill`      | Default. Rounded pill badges with theme-derived backgrounds and 1-cell Unicode icons (falling back to `[` / `]` in ASCII) |
| `plain`     | Minimal flush-left segments with an accent model label, configured `status_separator`, and `Ctx: <pct>%` labels           |
| `powerline` | Alternating pill backgrounds joined by chevron transitions (falling back to `>` / `<` in ASCII)                           |

### Built-in Segments

| Segment                              | Description                                                |
| ------------------------------------ | ---------------------------------------------------------- |
| `model`                              | Active model display name (or wire model identifier)       |
| `context`                            | Context token usage with 3-tier color thresholds           |
| `expanded`                           | Shown as `expanded` when tool call details are expanded    |
| `status`                             | Active agent state (`thinking`, `streaming`, or tool name) |
| `{ command = ["..."] }`              | First stdout line from an external command as one segment  |
| `{ segment = "...", fg = ..., ... }` | Built-in segment with per-segment style overrides          |
| `{ command = [...], fg = ..., ... }` | Command segment with per-segment style overrides           |

```toml
[statusline]
style = "pill"
left = [
  { segment = "model", fg = "#1e1e2e", bg = "#cba6f7" },
  "context",
  { command = ["git", "branch", "--show-current"], bg = "#a6e3a1" },
]
right = ["expanded", "status"]

[statusline.context_thresholds]
warn_pct = 50
error_pct = 80
```

To show turn status only in the statusline, include `"status"` in `left` or `right` and set `activity_indicator = false` under [`[tui.chrome]`](tui.md#tuichrome).

### Segment Colors and Styling

Segment styles resolve in three layers, from highest to lowest priority:

1. **Per-segment overrides**: inline `fg`, `bg`, `bold`, `dim`, `italic`, and `underlined` fields on `{ segment = "..." }` or `{ command = ["..."] }` entries, using the same `#RRGGBB` hex and ANSI color names as [Themes](themes.md#color-values).
2. **Theme `[statusline]` defaults**: optional `[statusline.model]`, `[statusline.expanded]`, and `[statusline.command]` slots in a custom theme file.
3. **Built-in layout defaults**: derived from the active theme's `overlay.selected`, `chrome.border`, `chrome.muted`, `chrome.status_bar`, and `tool.*` slots.

In `pill` and `powerline` styles, setting `bg` without `fg` automatically picks a contrasting foreground color, and `powerline` updates adjacent chevron transitions to match the custom background. Command segments without an explicit `fg` or `bg` override parse ANSI SGR escape sequences from their first stdout line.

## External Command Mode

Setting `command` on `StatusLineConfig` replaces the built-in layout with stdout from an external command, rendering up to 4 lines (dropping empty trailing lines) and sizing the statusline slot to match. Scripts written for Claude Code statuslines, such as [hakulab/statusline](https://github.com/hakulab/statusline), work directly:

```toml
[statusline]
command = ["my-statusline", "--compact"]
```

`ox` writes a JSON snapshot to the command's stdin with both native `context` fields and Claude Code-compatible `model.display_name` and `context_window` fields (`context_window` is omitted when the active model's window size is unknown):

```json
{
  "cwd": "/path/to/repo",
  "workspace": { "current_dir": "/path/to/repo" },
  "model": { "id": "gemini-4-hydrogen", "display_name": "Gemini 4 Hydrogen" },
  "context": { "used_tokens": 12000, "window_size": 1048576 },
  "context_window": {
    "context_window_size": 1048576,
    "current_usage": { "input_tokens": 12000 }
  },
  "status": "idle"
}
```

Each stdout line is parsed with a built-in ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers.
