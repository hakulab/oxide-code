---
title: Statusline
description: TUI statusline host contract, [statusline] configuration, one-shot external command mode, and StatusLineInput schema.
---

The `ox` TUI delegates statusline rendering out of process to the official [`ox-plugin-statusline`](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-statusline/README.md) plugin (the default) or a custom one-shot `statusline.command` (up to four rows). Setting `enabled = false` under `[statusline]` collapses the bar to zero height so the composer sits flush at the bottom of the terminal, and if `ox-plugin-statusline` is absent from `PATH` and next to `ox`, the bar collapses gracefully to zero height as well.

![Comparison of pill, plain, and powerline statusline styles](../../assets/plugins/statusline-styles.webp)

## Configuration (`[statusline]`)

`ox-tui` reads two host-level fields under `[statusline]` in `config.toml`:

| Field     | Type       | Default | Description                                                                              |
| --------- | ---------- | ------- | ---------------------------------------------------------------------------------------- |
| `enabled` | `boolean`  | `true`  | Set to `false` to disable the statusline and collapse the bar to zero height             |
| `command` | `string[]` | None    | Optional argv array for one-shot external command mode, replacing `ox-plugin-statusline` |

To hide the bar completely:

```toml
[statusline]
enabled = false
```

All other fields under `[statusline]` are forwarded verbatim inside `StatusLineInput.config`. See [Statusline Plugin](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-statusline/README.md) for `ox-plugin-statusline`'s shared daemon lifecycle, layout styles (`pill`, `plain`, `powerline`), built-in and command segments, and narrow-terminal priority options.

## One-Shot External Command Mode

Setting `command` under `[statusline]` replaces `ox-plugin-statusline` and runs that command on each state change, rendering up to 4 stdout lines (dropping empty trailing lines) and sizing the statusline slot to match:

```toml
[statusline]
command = ["my-statusline", "--compact"]
```

## `StatusLineInput` Schema

`ox-tui` sends the same enriched `StatusLineInput` JSON payload to `ox-plugin-statusline` `render` RPC calls and to `statusline.command` stdin:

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

Optional field rules:

- `model.display_name` is omitted when empty.
- `context.window_size` is `null` when unknown.
- `expanded` is omitted when `false`.

## ANSI SGR Parsing

Each rendered line is parsed with an ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers.
