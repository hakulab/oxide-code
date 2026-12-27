---
title: Statusline
description: TUI statusline host contract, [statusline] configuration, one-shot external command mode, and JSON input payload schema.
sidebar:
  order: 5
---

The `ox` TUI delegates statusline rendering out of process to the official [`ox-plugin-statusline`][ox-plugin-statusline] plugin by default, or to a custom one-shot `statusline.command` (up to 4 rows). When `[statusline].enabled = false` or `ox-plugin-statusline` is absent from `PATH` and next to `ox`, the bar collapses to zero height so the composer sits flush at the bottom of the terminal.

![Comparison of pill, plain, and powerline statusline styles](../../assets/plugins/statusline-styles.webp)

## Configuration (`[statusline]`)

The `ox` TUI reads these host-level fields under `[statusline]` in [`config.toml`][Configuration]:

| Field     | Type       | Default | Description                                                                              |
| --------- | ---------- | ------- | ---------------------------------------------------------------------------------------- |
| `enabled` | `boolean`  | `true`  | Set to `false` to disable the statusline and collapse the bar to zero height             |
| `command` | `string[]` | None    | Optional argv array for one-shot external command mode, replacing `ox-plugin-statusline` |

All other fields under `[statusline]` are forwarded verbatim inside the payload's `config` object. By default, `ox-plugin-statusline` renders a single-row `pill` layout and supports up to 4 rows via `[[statusline.rows]]` with optional per-row `style` overrides. See [Statusline Plugin][ox-plugin-statusline] for the default segment layout, shared daemon lifecycle, segment options, and narrow-terminal priority rules.

## One-Shot External Command Mode

Setting `command` under `[statusline]` replaces `ox-plugin-statusline` and runs that command on each state change, rendering up to 4 stdout lines (dropping empty trailing lines) and sizing the statusline slot to match:

```toml title="config.toml"
[statusline]
command = ["my-statusline", "--compact"]
```

## JSON Input Payload Schema

The TUI sends the same enriched JSON payload to `ox-plugin-statusline` `render` RPC calls and to `statusline.command` stdin:

```jsonc
{
  "cwd": "/path/to/repo",
  "model": {
    "id": "gemini-helium",
    // Optional (omitted when empty)
    "display_name": "Gemini Helium",
  },
  "context": {
    "used_tokens": 12000,
    "window_size": 1048576, // omitted when unknown
  },
  // "idle", "thinking", "streaming", "compacting", or "tool:<name>"
  "status": "idle",
  // "auto", "plan", "manual", or "yolo" (omitted when suppressed during startup)
  "session_mode": "auto",
  "width": 104,
  "glyphs": {
    "status_separator": " · ",
    // Optional (omitted when false)
    "nerd": true,
  },
  "theme": {
    // Representative subset of semantic theme slots
    "status_bar": { "fg": "#cdd6f4", "bg": "#313244" },
    "selected": { "fg": "#1e1e2e", "bg": "#b4befe", "bold": true },
  },
  "config": { "style": "pill" },
  // Optional (omitted when unset, false, or zero)
  "reasoning_effort": "high",
  // Omitted when model pricing is unset or no turn cost is estimated
  "cost_usd": 0.0425,
  // Cumulative spend for the current local calendar day (omitted when unavailable or disabled)
  "today_cost_usd": 1.28,
  // Omitted until a turn completes with positive output tokens and duration
  "output_tokens_per_sec": 64.5,
  "active_tasks": 1, // omitted when zero
  "expanded": true, // omitted when false
  "transcript_view": "expanded", // "focus", "normal", or "expanded" (omitted when unset)
  // Keybinding labels for Normal-view shortcut hints (omitted when both are unbound)
  "view_hints": {
    "expand": "Ctrl+O",
    "focus": "Alt+O",
  },
}
```

## ANSI SGR Parsing

Each rendered line is parsed with an ANSI SGR parser supporting 16-color, 256-color, and 24-bit RGB foreground and background colors along with bold, dim, italic, underline, and reset modifiers (see [Plugin UI] for the shared ANSI render contract and [Themes] for statusline style slots).

## Clickable Regions

`ox-plugin-statusline` `render` responses may include an optional `regions` array alongside `lines` to declare clickable segments in 0-based statusline-local cell coordinates:

```jsonc
{
  "lines": ["..."],
  "regions": [
    {
      "row": 0,
      "col": 13,
      "width": 7,
      "height": 1, // optional, defaults to 1
      "action": { "type": "slash_command", "command": "/context" },
    },
  ],
}
```

Region validation and dispatch:

- **Caps and clipping**: The TUI validates up to 64 regions per response and clips coordinates to the rendered statusline area.
- **Allowed actions**: Only exact `slash_command` actions targeting `"/context"`, `"/stats"`, `"/model"`, `"/effort"`, `"/resume"`, or `"/diff"` (without arguments) are dispatched as [slash commands][Commands] through the active command prefix.
- **One-shot command mode**: `statusline.command` renders plain ANSI lines without interactive regions.

[Commands]: commands.md
[Configuration]: ../core/configuration.md#statusline
[ox-plugin-statusline]: ../../../plugins/ox-plugin-statusline/README.md
[Plugin UI]: ../plugins/ui.md#statusline-ansi-lines
[Themes]: themes.md#semantic-slots
