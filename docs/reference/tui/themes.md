---
title: Themes
description: Built-in color palettes and custom TOML theme files for the interactive TUI.
sidebar:
  order: 4
---

The `ox` TUI supports built-in color palettes and custom TOML theme files. Built-in palettes use the same TOML schema and live in [`crates/ox-tui/themes/`][themes-dir].

## Selecting a Theme

Set the top-level `theme` key in [`config.toml`][Configuration] to a built-in palette name, a bare `themes/<name>.toml` stem (from the configuration root or a [package root][Package Roots]), or the path to a custom TOML theme file:

```toml title="config.toml"
# Built-in palette
theme = "catppuccin-mocha"

# Custom theme file
# theme = "/path/to/custom-theme.toml"
```

At startup, `ox` looks up a theme name in the configuration root, then in explicit `package_roots` (last to first), then in bundled packages, and finally in the built-in palettes.

Run [`/theme`][Commands] to open the filterable picker. It lists built-in palettes and custom TOML files from the active configuration root's `themes/` directory. If that directory is missing, the picker looks in `$XDG_CONFIG_HOME/ox/themes/`.

Highlighting an entry with `↑` / `↓` previews it live, `Esc` restores the previous theme, and `Enter` applies the choice for the current session without modifying `config.toml`.

To switch directly, use `/theme <name>`. It checks built-in palettes first, then the picker's theme directory. You can also pass a file path to select a specific theme.

## Built-in Palettes

| Name               | Description                                                              | Source                                      |
| ------------------ | ------------------------------------------------------------------------ | ------------------------------------------- |
| `catppuccin-mocha` | Catppuccin Mocha dark true-color palette (default)                       | [`catppuccin-mocha.toml`][catppuccin-mocha] |
| `catppuccin-latte` | Catppuccin Latte light true-color palette                                | [`catppuccin-latte.toml`][catppuccin-latte] |
| `material-dark`    | Google Material 3 Dark true-color palette                                | [`material-dark.toml`][material-dark]       |
| `ansi`             | Dark / light-safe 16-color terminal ANSI palette (uses terminal fg / bg) | [`ansi.toml`][ansi]                         |

### Previews

#### `catppuccin-mocha`

![Catppuccin Mocha theme preview](../../assets/themes/catppuccin-mocha.webp)

#### `catppuccin-latte`

![Catppuccin Latte theme preview](../../assets/themes/catppuccin-latte.webp)

#### `material-dark`

![Material Dark theme preview](../../assets/themes/material-dark.webp)

#### `ansi`

![ANSI theme preview](../../assets/themes/ansi.webp)

## Writing a Custom Theme

Start from an optional `inherits` parent theme, which defaults to `catppuccin-mocha`, and override only the semantic slots or `[tui]` sections you want to change. Unknown keys are rejected.

`inherits` accepts a built-in theme name or a relative / absolute path to another TOML theme file, inheriting both colors and `[tui]` defaults with cycle detection.

See [TUI] for supported `[tui]` subsections, presets, and [precedence][tui-precedence] with user overrides.

```toml title="themes/custom.toml"
inherits = "catppuccin-mocha"

[message.user_prefix]
fg = "#74c7ec"
bold = true

[chrome.status_bar]
fg = "white"
bg = "#313244"

[tui.input]
border = "rounded"
```

### Style Fields

Each slot table accepts any subset of these optional fields (omitted fields inherit from the parent theme):

| Field        | Type      | Description                                                                           |
| ------------ | --------- | ------------------------------------------------------------------------------------- |
| `fg`         | `string`  | Foreground color (`#RRGGBB` hex, ANSI color name, `reset`, or 256-color `"0".."255"`) |
| `bg`         | `string`  | Background color (`#RRGGBB` hex, ANSI color name, `reset`, or 256-color `"0".."255"`) |
| `bold`       | `boolean` | Add (`true`) or remove (`false`) bold modifier                                        |
| `italic`     | `boolean` | Add (`true`) or remove (`false`) italic modifier                                      |
| `dim`        | `boolean` | Add (`true`) or remove (`false`) dim modifier                                         |
| `underlined` | `boolean` | Add (`true`) or remove (`false`) underline modifier                                   |

### Color Values

- **True-color hex**: 6-digit `#RRGGBB`.

- **256-color palette index**: Decimal string `"0"` through `"255"`.

- **Named ANSI**: Standard 16-color names and `reset` (hyphenated, underscored, `light_*`, and `bright_*` variants are accepted):

  ```text
  black, red, green, yellow, blue, magenta, cyan, white, reset
  gray (grey), dark-gray (dark_gray, darkgray, bright_black)
  light-red (light_red, bright_red), light-green (light_green, bright_green),
  light-yellow (light_yellow, bright_yellow), light-blue (light_blue, bright_blue),
  light-magenta (light_magenta, bright_magenta), light-cyan (light_cyan, bright_cyan),
  bright_white
  ```

## Semantic Slots

Slots are grouped into two-level TOML tables: `[chrome.*]`, `[message.*]`, `[tool.*]`, `[markdown.*]`, `[code.*]`, `[diff.*]`, `[overlay.*]`, and the optional [`[statusline.*]`][Statusline] table.

| Slot                       | Usage                                                           |
| -------------------------- | --------------------------------------------------------------- |
| `chrome.border`            | Unfocused input, divider, and pane borders                      |
| `chrome.border_focused`    | Active input or overlay borders                                 |
| `chrome.muted`             | Placeholders and secondary metadata                             |
| `chrome.status_bar`        | Status bar foreground and background                            |
| `chrome.accent`            | Highlighted accent notices                                      |
| `message.user_prefix`      | Prefix label for user prompts                                   |
| `message.user_body`        | Body text for user prompts                                      |
| `message.thinking_prefix`  | Prefix label for model reasoning                                |
| `message.thinking_body`    | Body text for model reasoning                                   |
| `message.assistant_prefix` | Prefix label for assistant responses                            |
| `message.assistant_body`   | Body text for assistant responses                               |
| `message.system`           | System notices and harness errors                               |
| `tool.running`             | Running tool status label                                       |
| `tool.ok`                  | Successful tool status label                                    |
| `tool.error`               | Failed tool status label                                        |
| `tool.body`                | Indented tool arguments and output                              |
| `markdown.heading`         | Markdown heading lines                                          |
| `markdown.bullet`          | Markdown list bullet markers                                    |
| `markdown.inline_code`     | Markdown inline code spans                                      |
| `markdown.link`            | Markdown links, bare URLs, and issue references                 |
| `markdown.code_block`      | Markdown fenced code block body                                 |
| `markdown.code_fence`      | Markdown fenced code block borders and language                 |
| `markdown.blockquote`      | Markdown blockquote prefix and text                             |
| `markdown.rule`            | Markdown thematic break horizontal rule                         |
| `markdown.table_border`    | Markdown table box-drawing borders                              |
| `markdown.table_header`    | Markdown table header cells                                     |
| `code.keyword`             | Syntax-highlighted keywords in code blocks                      |
| `code.string`              | Syntax-highlighted strings in code blocks                       |
| `code.comment`             | Syntax-highlighted comments in code blocks                      |
| `code.number`              | Syntax-highlighted numbers in code blocks                       |
| `code.type`                | Syntax-highlighted types in code blocks                         |
| `diff.added`               | Added diff lines and header `+N` stats                          |
| `diff.removed`             | Removed diff lines and header `-M` stats                        |
| `overlay.title`            | Overlay title and prompt text                                   |
| `overlay.selected`         | Highlighted overlay list or confirmation item                   |
| `overlay.item`             | Unselected overlay list or confirmation item                    |
| `statusline.model`         | Optional override for the statusline `model` segment            |
| `statusline.expanded`      | Optional override for the statusline `expanded` segment         |
| `statusline.command`       | Optional override for statusline `{ command = [...] }` segments |

See [`catppuccin-mocha.toml`][catppuccin-mocha] for an example of the default palette.

[ansi]: ../../../crates/ox-tui/themes/ansi.toml
[catppuccin-latte]: ../../../crates/ox-tui/themes/catppuccin-latte.toml
[catppuccin-mocha]: ../../../crates/ox-tui/themes/catppuccin-mocha.toml
[Commands]: commands.md
[Configuration]: ../core/configuration.md#top-level-fields
[material-dark]: ../../../crates/ox-tui/themes/material-dark.toml
[Package Roots]: ../extensions/packages.md#package-roots
[Statusline]: statusline.md
[themes-dir]: ../../../crates/ox-tui/themes/
[TUI]: tui.md
[tui-precedence]: tui.md#precedence
