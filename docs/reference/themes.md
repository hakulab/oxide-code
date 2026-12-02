# Themes

`ox-tui` supports built-in color palettes and custom TOML theme files loaded with `Theme::from_toml` or `Theme::load_file`. Built-in palettes dogfood the same TOML schema and live in [`crates/ox-tui/themes/`](../../crates/ox-tui/themes/catppuccin-mocha.toml).

## Selecting a Theme

Set the top-level `theme` key in `config.toml` to a built-in palette name or the path to a custom TOML theme file:

```toml
# Built-in palette
theme = "catppuccin-mocha"

# Custom theme file
# theme = "/path/to/custom-theme.toml"
```

## Built-in Palettes

| Name               | Description                                     | Source                                                                      |
| ------------------ | ----------------------------------------------- | --------------------------------------------------------------------------- |
| `default`          | Dark / light-safe ANSI terminal default palette | [`default.toml`](../../crates/ox-tui/themes/default.toml)                   |
| `catppuccin-mocha` | Catppuccin Mocha dark true-color palette        | [`catppuccin-mocha.toml`](../../crates/ox-tui/themes/catppuccin-mocha.toml) |
| `catppuccin-latte` | Catppuccin Latte light true-color palette       | [`catppuccin-latte.toml`](../../crates/ox-tui/themes/catppuccin-latte.toml) |

## Writing a Custom Theme

Start from an optional `inherits` (or `base`) parent theme, which defaults to `default`, and override only the semantic slots or `[tui]` sections you want to change. Unknown keys are rejected.

`inherits` accepts a built-in theme name (`default`, `catppuccin-mocha`, `catppuccin-latte`) or a relative / absolute path to another TOML theme file, inheriting both colors and `[tui]` defaults with cycle detection.

Effective TUI settings resolve from lowest to highest precedence:

1. Built-in `tui/default.toml`
2. Theme `[tui]` defaults
3. Selected `[tui] preset`
4. User `[tui]` overrides in `config.toml` or `config.d/`

```toml
inherits = "catppuccin-mocha"

[user_prefix]
fg = "#74c7ec"
bold = true

[status_bar]
fg = "white"
bg = "#313244"

[tui.input]
border = "rounded"
```

### Style Fields

Each slot table accepts any subset of these fields:

| Field        | Type      | Default | Description                                         |
| ------------ | --------- | ------- | --------------------------------------------------- |
| `fg`         | `string`  | None    | Foreground color (`#RRGGBB` hex or ANSI color name) |
| `bg`         | `string`  | None    | Background color (`#RRGGBB` hex or ANSI color name) |
| `bold`       | `boolean` | None    | Add (`true`) or remove (`false`) bold modifier      |
| `italic`     | `boolean` | None    | Add (`true`) or remove (`false`) italic modifier    |
| `dim`        | `boolean` | None    | Add (`true`) or remove (`false`) dim modifier       |
| `underlined` | `boolean` | None    | Add (`true`) or remove (`false`) underline modifier |

### Color Values

- **True-color hex**: 6-digit `#RRGGBB` (for example `#b4befe`).
- **Named ANSI**: `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `gray` / `grey`, `dark-gray` (`dark_gray`, `darkgray`), `light-red` (`light_red`), `light-green` (`light_green`), `light-yellow` (`light_yellow`), `light-blue` (`light_blue`), `light-magenta` (`light_magenta`), `light-cyan` (`light_cyan`), `white`, `reset`.

## Semantic Slots

| Slot               | Usage                                           |
| ------------------ | ----------------------------------------------- |
| `border`           | Unfocused pane and card borders                 |
| `border_focused`   | Active input or overlay borders                 |
| `muted`            | Placeholders and secondary metadata             |
| `user_prefix`      | Prefix label for user prompts                   |
| `user_body`        | Body text for user prompts                      |
| `thinking_prefix`  | Prefix label for model reasoning                |
| `thinking_body`    | Body text for model reasoning                   |
| `assistant_prefix` | Prefix label for assistant responses            |
| `assistant_body`   | Body text for assistant responses               |
| `tool_running`     | Running tool status label                       |
| `tool_ok`          | Successful tool status label                    |
| `tool_error`       | Failed tool status label                        |
| `tool_body`        | Indented tool arguments and output              |
| `system`           | System notices and harness errors               |
| `md_heading`       | Markdown heading lines                          |
| `md_bullet`        | Markdown list bullet markers                    |
| `md_inline_code`   | Markdown inline code spans                      |
| `md_code_block`    | Markdown fenced code block body                 |
| `md_code_fence`    | Markdown fenced code block borders and language |
| `md_blockquote`    | Markdown blockquote prefix and text             |
| `md_rule`          | Markdown thematic break horizontal rule         |
| `md_table_border`  | Markdown table box-drawing borders              |
| `md_table_header`  | Markdown table header cells                     |
| `md_code_keyword`  | Syntax-highlighted keywords in code blocks      |
| `md_code_string`   | Syntax-highlighted strings in code blocks       |
| `md_code_comment`  | Syntax-highlighted comments in code blocks      |
| `md_code_number`   | Syntax-highlighted numbers in code blocks       |
| `md_code_type`     | Syntax-highlighted types in code blocks         |
| `overlay_title`    | Overlay title and prompt text                   |
| `overlay_selected` | Highlighted overlay list or confirmation item   |
| `overlay_item`     | Unselected overlay list or confirmation item    |
| `status_bar`       | Status bar foreground and background            |

See [`crates/ox-tui/themes/catppuccin-mocha.toml`](../../crates/ox-tui/themes/catppuccin-mocha.toml) for a complete example setting all 32 slots.

## Bundled `[tui.glyphs]` Overrides

Themes and user configuration can override individual icons under `[tui.glyphs]`:

| Field              | Type     | Default | Description                                             |
| ------------------ | -------- | ------- | ------------------------------------------------------- |
| `accent_bar`       | `string` | `"▎ "`  | Left accent bar prefix for user and thinking messages   |
| `tool_collapsed`   | `string` | `"▸"`   | Fold marker for collapsed tool calls                    |
| `tool_expanded`    | `string` | `"▾"`   | Fold marker for expanded tool calls                     |
| `tool_ok`          | `string` | `"✓"`   | Status icon for successful tool calls                   |
| `tool_error`       | `string` | `"✗"`   | Status icon for failed tool calls                       |
| `tool_running`     | `string` | `"⋯"`   | Status icon for running tool calls                      |
| `status_separator` | `string` | `" · "` | Separator placed between statusline and header segments |

For full icon sets such as ASCII or Nerd Font, select a `[tui] preset` in `config.toml` or a `tui/<name>.toml` file.
