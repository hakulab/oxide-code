---
title: Statusline
description: TUI statusline host contract, [statusline] configuration, one-shot external command mode, and StatusLineInput schema.
sidebar:
  order: 5
---

The `ox` TUI delegates statusline rendering out of process to the official [`ox-plugin-statusline`][ox-plugin-statusline] plugin by default, or to a custom one-shot `statusline.command` (up to four rows):

- Setting `enabled = false` under `[statusline]` collapses the bar to zero height so the composer sits flush at the bottom of the terminal.
- When `ox-plugin-statusline` is absent from `PATH` and next to `ox`, the bar collapses gracefully to zero height as well.

![Comparison of pill, plain, and powerline statusline styles](../../assets/plugins/statusline-styles.webp)

## Configuration (`[statusline]`)

`ox-tui` reads these host-level fields under `[statusline]` in `config.toml`:

| Field     | Type       | Default | Description                                                                              |
| --------- | ---------- | ------- | ---------------------------------------------------------------------------------------- |
| `enabled` | `boolean`  | `true`  | Set to `false` to disable the statusline and collapse the bar to zero height             |
| `command` | `string[]` | None    | Optional argv array for one-shot external command mode, replacing `ox-plugin-statusline` |

To hide the bar completely:

```toml
[statusline]
enabled = false
```

All other fields under `[statusline]` are forwarded verbatim inside `StatusLineInput.config`. See [Statusline Plugin][ox-plugin-statusline] for `ox-plugin-statusline`'s shared daemon lifecycle, layout styles, built-in and command segments, and narrow-terminal priority options.

## One-Shot External Command Mode

Setting `command` under `[statusline]` replaces `ox-plugin-statusline` and runs that command on each state change, rendering up to 4 stdout lines (dropping empty trailing lines) and sizing the statusline slot to match:

```toml
[statusline]
command = ["my-statusline", "--compact"]
```

## `StatusLineInput` Schema

`ox-tui` sends the same enriched `StatusLineInput` JSON payload to `ox-plugin-statusline` `render` RPC calls and to `statusline.command` stdin:

```jsonc
{
  "cwd": "/path/to/repo",
  "model": {
    "id": "gemini-4-hydrogen",
    // Optional (omitted when empty)
    "display_name": "Gemini 4 Hydrogen"
  },
  "context": {
    "used_tokens": 12000,
    "window_size": 1048576 // null when unknown
  },
  "status": "idle", // "idle", "thinking", "streaming", "compacting", or "tool:<name>"
  "width": 104,
  "glyphs": {
    "status_separator": " · ",
    // Optional (omitted when false)
    "nerd": true
  },
  "theme": {
    // Representative subset of ThemeInput slots
    "status_bar": { "fg": "#cdd6f4", "bg": "#313244" },
    "selected": { "fg": "#1e1e2e", "bg": "#b4befe", "bold": true }
  },
  "config": { "style": "pill" },
  // Optional (omitted when unset, false, or zero)
  "reasoning_effort": "high",
  "cost_usd": 0.0425, // omitted when model pricing is unset or no turn cost is estimated
  "output_tokens_per_sec": 64.5, // omitted until a turn completes with positive output tokens and duration
  "active_subagents": 1, // omitted when zero
  "expanded": true // omitted when false
}
```

## ANSI SGR Parsing

Each rendered line is parsed with an ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers.

[ox-plugin-statusline]: ../../../plugins/ox-plugin-statusline/README.md
