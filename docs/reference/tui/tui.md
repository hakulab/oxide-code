---
title: TUI
description: Declarative layout, input box, transcript chrome, and glyph customization for ox-tui.
sidebar:
  order: 1
---

`ox-tui` supports declarative layout, input box, transcript chrome, and glyph customization under `[tui]` in `config.toml` and in standalone preset files under `tui/<name>.toml`. Built-in presets use the same TOML schema and live in [`crates/ox-tui/tui/`](https://github.com/hakulab/oxide-code/tree/main/crates/ox-tui/tui/).

## Precedence

Effective TUI settings resolve across four layers from lowest to highest precedence:

1. Built-in [`tui/default.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/default.toml)
2. Active theme `[tui]` defaults (see [Themes](themes.md#bundled-tui-defaults))
3. Selected `[tui] preset` (built-in preset, bare `tui/<name>.toml` stem, or custom TOML file path)
4. Explicit user `[tui]` overrides in `config.toml` and `config.d/*.toml`

## Presets

Set `preset` under `[tui]` in `config.toml` to select a built-in preset, a bare `tui/<name>.toml` stem (from the configuration root or a `package_roots` directory), or a path to a custom TOML preset file:

```toml
[tui]
preset = "nerd"

[tui.chrome]
density = "compact"
```

### Built-in Presets

| Name      | Description                                                        | Source                                                                                           |
| --------- | ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------ |
| `default` | Default layout, input box, chrome, and Unicode glyphs              | [`default.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/default.toml) |
| `ascii`   | Pure 7-bit ASCII prompt and glyphs for legacy or minimal terminals | [`ascii.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/ascii.toml)     |
| `nerd`    | Nerd Font glyph set for patched terminal fonts                     | [`nerd.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/nerd.toml)       |

Standalone preset files (`tui/<name>.toml`) omit the `[tui]` prefix and use `[layout]`, `[input]`, `[chrome]`, `[glyphs]`, and `[hints]` directly. They also support an optional top-level `inherits` field accepting a built-in preset name or a relative / absolute path to another preset file with cycle detection.

## Configuration Schema

Defaults below come from [`default.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/default.toml). See [`ascii.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/ascii.toml) and [`nerd.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/nerd.toml) for preset overrides.

### `[tui.layout]`

Sets the ordered vertical slots via `slots` (`string[]`), choosing from `"header"`, `"transcript"`, `"input"`, `"statusline"`, and `"hints"`:

```toml
[tui.layout]
# Default slot order
slots = ["transcript", "input", "statusline"]
```

### `[tui.input]`

| Field              | Type      | Default                     | Description                                                                                 |
| ------------------ | --------- | --------------------------- | ------------------------------------------------------------------------------------------- |
| `border`           | `string`  | `"top_bottom"`              | Input box border style: `"top_bottom"`, `"rounded"`, or `"none"`                            |
| `prompt`           | `string`  | `"❯ "`                      | Prompt prefix rendered before the first input line                                          |
| `placeholder`      | `string`  | `"Ask anything... (/help)"` | Muted placeholder shown when the input buffer is empty                                      |
| `min_height`       | `integer` | `1`                         | Minimum visible content rows in the input box                                               |
| `max_height`       | `integer` | `6`                         | Maximum visible content rows in the input box                                               |
| `chord_timeout_ms` | `integer` | `500`                       | Timeout in milliseconds before a pending multi-key chord prefix expires (clamped to `≥ 50`) |

#### `[tui.input.mouse]`

| Field          | Type      | Default | Description                                                                  |
| -------------- | --------- | ------- | ---------------------------------------------------------------------------- |
| `capture`      | `boolean` | `true`  | Enable terminal mouse capture for scrolling and clicking across TUI surfaces |
| `scroll_lines` | `integer` | `3`     | Number of transcript lines scrolled per mouse wheel tick (clamped to `≥ 1`)  |

#### `[tui.input.paste]`

![Composer chrome with attachment and paste chips and contextual hint bar](../../assets/tui/composer-chrome.webp)

| Field        | Type      | Default | Description                                                             |
| ------------ | --------- | ------- | ----------------------------------------------------------------------- |
| `fold_lines` | `integer` | `8`     | Line count threshold above which bracketed pastes fold into a chip      |
| `fold_chars` | `integer` | `500`   | Character count threshold above which bracketed pastes fold into a chip |

#### `[tui.input.triggers]`

| Field                  | Type      | Default | Description                                                                               |
| ---------------------- | --------- | ------- | ----------------------------------------------------------------------------------------- |
| `command`              | `string`  | `"/"`   | Line-start trigger prefix for slash commands                                              |
| `shell`                | `string`  | `"!"`   | Line-start trigger prefix for local shell execution (`!!` inverts `shell_inject_default`) |
| `file`                 | `string`  | `"@"`   | Inline trigger prefix for workspace file completion                                       |
| `skill`                | `string`  | `"$"`   | Inline trigger prefix for skill completion and submit-time expansion                      |
| `shell_inject_default` | `boolean` | `true`  | Whether single-prefix `!cmd` injects its output into conversation context by default      |

### `[tui.chrome]`

| Field                | Type      | Default    | Description                                                                    |
| -------------------- | --------- | ---------- | ------------------------------------------------------------------------------ |
| `density`            | `string`  | `"normal"` | Vertical spacing between transcript entries: `"compact"` or `"normal"`         |
| `activity_indicator` | `boolean` | `true`     | Show the live activity spinner row above the input box while a turn is running |

#### `[tui.chrome.prefixes]`

Configures the first-line and continuation prefix for each transcript message role. Each role accepts either a plain `string` (hanging-indent continuation spaces matching its display width, or empty when `""`) or a table with `first` and optional `continuation` strings (omitting `continuation` uses the same hanging-indent rule). Setting any role to `""` renders both first and continuation lines at column 0 with no leading space.

```toml
[tui.chrome.prefixes]
user = "❯ "
thinking = { first = "▎ ", continuation = "▎ " }
assistant = ""
system = "· "
```

See [`default.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/default.toml) and [`ascii.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/ascii.toml) for the built-in prefix values.

| Role        | Theme Slot                 | Description                          |
| ----------- | -------------------------- | ------------------------------------ |
| `user`      | `message.user_prefix`      | Prefix for user prompts              |
| `thinking`  | `message.thinking_prefix`  | Prefix for model reasoning           |
| `assistant` | `message.assistant_prefix` | Prefix for assistant responses       |
| `system`    | `message.system`           | Prefix for system notices and errors |

### `[tui.glyphs]`

All glyph fields default to the Unicode values in [`default.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/default.toml), with 7-bit ASCII and Nerd Font overrides in [`ascii.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/ascii.toml) and [`nerd.toml`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/tui/nerd.toml).

| Field              | Type                 | Description                                                                                                             |
| ------------------ | -------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `tool_collapsed`   | `string`             | Fold marker for collapsed tool calls                                                                                    |
| `tool_expanded`    | `string`             | Fold marker for expanded tool calls                                                                                     |
| `tool_ok`          | `string`             | Status icon for successful tool calls                                                                                   |
| `tool_error`       | `string`             | Status icon for failed tool calls                                                                                       |
| `spinner`          | `string \| string[]` | Static glyph or animation frames for the activity indicator                                                             |
| `tool_running`     | `string \| string[]` | Optional static glyph or animation frames for running tool calls and subagents (inherits `spinner` when unset or empty) |
| `status_separator` | `string`             | Separator placed between statusline and header segments                                                                 |
| `attachment`       | `string`             | Icon prefix rendered before pending attachment chips                                                                    |
| `search`           | `string`             | Search input icon shown in the command palette                                                                          |

### `[tui.hints]`

Controls contextual, rate-limited tips shown in the `hints` slot (or a transient row above the input box when `hints` is omitted from `layout.slots`). Press `Esc` while idle with no overlay or completion popup active to dismiss the current tip permanently. Display counts and dismissals are persisted in the local state store under `tui.hints`.

| Field                | Type      | Default | Description                                                |
| -------------------- | --------- | ------- | ---------------------------------------------------------- |
| `enabled`            | `boolean` | `true`  | Enable or disable contextual hints                         |
| `max_shows_per_hint` | `integer` | `3`     | Maximum number of times each hint is shown before retiring |
| `cooldown_secs`      | `integer` | `86400` | Per-hint cooldown in seconds before showing the same hint  |
| `min_interval_secs`  | `integer` | `300`   | Minimum interval in seconds between showing any two hints  |

## Mouse Interaction

While mouse capture is enabled (see [`[tui.input.mouse]`](#tuiinputmouse)), mouse scrolling and clicking work across the transcript, inline overlays, completion popups, and fullscreen modes. See [Mouse](keybindings.md#mouse) for the full interaction table.

To select and copy text natively with your terminal emulator while mouse capture is active, hold `Shift` (or `Option` on macOS terminals) while dragging.

## Inline Overlays

Interactive confirmations, pickers, and the command palette render inline between the transcript and the composer so the active conversation remains visible.

![Permission confirmation overlay over an active tool call](../../assets/tui/permission-confirm.webp)

## Related References

- [Themes](themes.md): color palettes, semantic slots, and theme-bundled `[tui]` defaults.
- [Statusline](statusline.md): built-in statusline styles, segments, and external ANSI command protocol.
- [Commands](commands.md): interactive TUI slash commands and input triggers.
- [Keybindings](keybindings.md): default keyboard shortcuts, fullscreen modes, and `[keybindings]` overrides.
