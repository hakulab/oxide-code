---
title: Plugin UI
description: Shared render context, ANSI statusline and fullscreen view shell, and semantic tool display blocks for oxide-code plugins.
sidebar:
  order: 5
---

The core plugin wire protocol stays UI-agnostic, while the interactive TUI and other UI hosts support ANSI-rendered statuslines, ANSI-rendered fullscreen command views, and semantic `display` blocks on `tool/call` responses. See [Plugin Protocol] for the core stdio NDJSON-RPC 2.0 transport and [Plugin Methods] for capability method schemas.

## Shared `RenderContext`

Interactive hosts pass a `render` object inside `params.context` on [`command/invoke`][command-invoke] (omitted by headless hosts) so plugins can lay out ANSI output for the active viewport, glyph preset, and theme without coupling to a UI toolkit.

```jsonc
{
  "width": 102,
  "height": 22,
  "glyphs": {
    "status_separator": " · ",
    // Optional (omitted when false)
    "nerd": true
  },
  "theme": {
    // Representative subset of semantic theme slots
    "fg": { "fg": "#cdd6f4" },
    "muted": { "fg": "#6c7086" },
    "title": { "fg": "#89b4fa", "bold": true }
  },
  "ansi": {
    // Pre-rendered SGR prefixes for reset, bold, dim, and each theme slot
    "reset": "\u001b[0m",
    "bold": "\u001b[1m",
    "dim": "\u001b[2m",
    "fg": "\u001b[38;2;205;214;244m",
    "muted": "\u001b[38;2;108;112;134m",
    "title": "\u001b[1;38;2;137;180;250m"
  }
}
```

| Field    | Type      | Description                                                                                                                  |
| -------- | --------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `width`  | `integer` | Available body width in display columns, excluding 1-column horizontal shell padding on each side                            |
| `height` | `integer` | Available body height in display rows, excluding shell header, dividers, and footer                                          |
| `glyphs` | `object`  | `{ status_separator, ascii?, nerd? }`, where `ascii` and `nerd` are omitted when `false`                                     |
| `theme`  | `object`  | Map of 15 semantic style slots (`fg`, `muted`, `border`, `title`, `accent`, `ok`, `warn`, `error`, `info`, and layout roles) |
| `ansi`   | `object`  | Pre-rendered ANSI SGR prefixes for `reset`, `bold`, `dim`, and every `theme` slot so script plugins can emit styled text     |

The 15 `theme` style slots are:

```text
fg, muted, border, border_focused, selected,
title, heading, accent, link,
table_header, table_border,
ok, warn, error, info
```

Each style slot object carries optional `fg` and `bg` colors (`#RRGGBB` hex or ANSI color name) and optional `bold`, `dim`, `italic`, and `underlined` boolean modifiers.

## Statusline ANSI Lines

The interactive TUI renders up to 4 ANSI SGR-styled statusline rows from either `ox-plugin-statusline` or a custom one-shot `[statusline].command`:

- **RPC daemon / stdio mode (`ox-plugin-statusline`)**: The TUI sends `render` JSON-RPC 2.0 requests with the statusline JSON payload and reads `{ "lines": ["..."] }` from the response.
- **One-shot command mode (`[statusline].command`)**: The TUI pipes the statusline JSON payload to stdin and renders up to 4 lines from stdout, dropping empty trailing lines.

The statusline JSON payload reuses the same `glyphs` and `theme` slot objects alongside session, model, context, width, and `[statusline]` configuration (see [Statusline] for the full schema).

Width-only terminal resizes are debounced by `60ms`. Returned lines support ANSI SGR 16-color, 256-color, 24-bit RGB, and text modifiers.

## Fullscreen Plugin View Shell

When `command/invoke` returns a `view` object alongside `content` and `mode`, the interactive TUI parses, clamps, and caches the ANSI lines into a fullscreen interactive shell. Headless and non-UI hosts ignore `view` and fall back to `content` and `mode`.

![Fullscreen plugin view shell rendering the multi-tab /stats view](../../assets/plugins/stats-command.webp)

### Payload Forms

The shell accepts these payload forms:

1. **Multi-tab view**: `title`, a non-empty `tabs` array (`{ label, lines, id?, scope_label?, filterable? }[]`), and optional `subtitle`, `filters` (`{ id, label, args }[]`), `active_filter`, and `footer`. When a tab omits `id`, the host assigns `tab-<index>`.
2. **Single-tab shorthand**: `{ lines: [...], title?, subtitle?, filters?, active_filter?, footer? }`. The host wraps `lines` into a single tab (`id: "main"`, label defaulting to `title` or `"View"`, `scope_label` copied from `subtitle`, `filterable: true` when `filters` is non-empty) and renders the header without a tab strip.

Multi-tab example:

```jsonc
{
  "title": "Stats",
  "tabs": [
    {
      "label": "Overview",
      "lines": [
        "\u001b[1mSessions\u001b[0m  14    \u001b[1mTokens\u001b[0m  1.2M"
      ],
      // Optional
      "id": "overview", // defaults to "tab-<index>"
      "scope_label": "Last 30 days",
      "filterable": true // defaults to false
    },
    {
      "label": "Context",
      "lines": [
        "Context Window  21.0% (42k / 200k)"
      ],
      // Optional
      "id": "context",
      "scope_label": "Current session",
      "filterable": false
    }
  ],
  // Optional
  "filters": [
    { "id": "24h", "label": "24h", "args": "24h" },
    { "id": "7d", "label": "7d", "args": "7d" },
    { "id": "30d", "label": "30d", "args": "30d" },
    { "id": "all", "label": "All", "args": "all" }
  ],
  "active_filter": "30d"
}
```

Single-tab shorthand example:

```jsonc
{
  "lines": [
    "\u001b[32mPASS\u001b[0m  42 tests passed in 1.4s"
  ],
  // Optional
  "title": "Build Summary",
  "subtitle": "release"
}
```

### Shell Chrome and Interactions

Layout constraints for the four shell regions:

- **Header**: Displays clickable filter pills on filterable tabs, or `scope_label` / `subtitle` on non-filterable tabs.
- **Dividers**: Omitted when terminal height is under 5 rows.
- **Body**: Adds 1-column horizontal padding on each side.
- **Footer**: Appends optional custom `footer` text and a right-aligned scroll indicator (`first-last / total`) whenever content exceeds the viewport height.

| Action        | Keyboard                                                      | Mouse                                                           |
| ------------- | ------------------------------------------------------------- | --------------------------------------------------------------- |
| Switch tabs   | `Tab` / `Right` / `l`, `Shift+Tab` / `Left` / `h`, `1`-`9`    | Click a tab label in the header                                 |
| Cycle filters | `]` / `f` / `t` (next), `[` (previous)                        | Click a filter pill in the header or `[/] filter` in the footer |
| Scroll body   | `j` / `Down`, `k` / `Up`, `PageDown`, `PageUp`, `Home`, `End` | Scroll wheel (3 lines per notch)                                |
| Refresh view  | `r`                                                           | Click `r refresh` in the footer                                 |
| Close view    | `q`, `Esc`, `Ctrl+C`                                          | Click `q/Esc close` in the footer                               |

Selecting a filter or pressing `r` re-invokes `command/invoke` with the selected filter's `args` (or the last command arguments when no filter is active). When the view updates in place for the same plugin and command, the shell preserves `active_tab` (clamped to the new tab count) and resets `scroll_offset` to `0`.

### Debounced Resize Refresh

Terminal resizes are debounced by `60ms`. On resize, the TUI re-invokes `command/invoke` with updated `context.render` dimensions, preserving `active_tab` and clamping `scroll_offset` to the new line count.

Each refresh uses a monotonic generation counter so stale responses from overlapping resizes or closed views are dropped.

### View Safety Caps

Before caching a `view` payload, the TUI strips embedded `\r` and `\n` characters from body lines, sanitizes single-line chrome labels (collapsing control characters and whitespace, appending `"..."` when truncated), and enforces these hard caps:

| Limit         | Cap      | Scope                                                                           |
| ------------- | -------- | ------------------------------------------------------------------------------- |
| Tabs          | `8`      | Maximum tabs retained per view                                                  |
| Filters       | `8`      | Maximum top-level filter presets retained per view                              |
| Lines per tab | `2000`   | Maximum ANSI lines retained per tab                                             |
| Line size     | `4096`   | Maximum UTF-8 bytes retained per raw ANSI line (sliced at a char boundary)      |
| Total size    | `524288` | Maximum cumulative UTF-8 bytes (`512 KiB`) across all lines in a view           |
| Label length  | `120`    | Maximum Unicode scalar values for titles, subtitles, footers, tabs, and filters |

## `ToolDisplay` Semantic Presentation Blocks

A plugin's [`tool/call`][tool-call] response may include an optional `display` object carrying structured presentation metadata for UI hosts without altering the model-facing `content` string:

```jsonc
{
  // All top-level fields are optional
  "summary": "src/lib.rs",
  "preview": "+2 -1",
  "blocks": [
    {
      "type": "diff",
      "path": "src/lib.rs",
      "lang": "rs",
      "start_line": 1,
      "additions": 2,
      "deletions": 1,
      "old_text": "old\n",
      "new_text": "new\nmore\n",
      "content": "@@ -1,1 +1,2 @@\n-old\n+new\n+more",
      // Optional truncation metadata
      "truncated": true, // defaults to false
      "omitted_lines": 12
    }
  ]
}
```

The `display` object accepts optional `summary` (single-line header target), optional `preview` (compact single-line status or result count), and `blocks` (an array of tagged block objects discriminated by `"type"`):

| `type`     | Fields                                                                                                                           |
| ---------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `code`     | `content`, optional `lang`, `title`, `start_line`, `truncated`, `omitted_lines`                                                  |
| `diff`     | `content`, optional `path`, `lang`, `start_line`, `additions`, `deletions`, `old_text`, `new_text`, `truncated`, `omitted_lines` |
| `markdown` | `content`, optional `title`, `truncated`, `omitted_lines`                                                                        |
| `fields`   | `fields` (array of `{ key, value }` strings), optional `title`                                                                   |
| `text`     | `content`, optional `title`, `is_error`, `truncated`, `omitted_lines`                                                            |

Before rendering, the host clamps `display` payloads to these limits:

- **Single-line fields** (`summary`, `preview`, titles, langs, paths, and `fields` entries): Sanitized and capped at `120` characters.
- **Block `content`**: Capped at `200` lines and `16 KiB` (`16384` UTF-8 bytes). When shortened, `truncated` is set to `true` and dropped lines accumulate in `omitted_lines`.
- **Structured `diff` snapshots** (`old_text` and `new_text`): Preserved intact without truncation up to `1 MiB` (`1048576` combined UTF-8 bytes, `MAX_DIFF_TEXT_BYTES`). When the combined size exceeds that cap, both `old_text` and `new_text` are omitted while the clamped unified diff `content` is kept.

[command-invoke]: methods.md#commandinvoke
[Plugin Methods]: methods.md
[Plugin Protocol]: protocol.md
[Statusline]: ../tui/statusline.md
[tool-call]: methods.md#toolcall
