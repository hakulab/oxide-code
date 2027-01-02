---
title: Plugin UI
description: Shared render context, ANSI statusline and fullscreen view shell, and semantic tool display blocks for oxide-code plugins.
sidebar:
  order: 5
---

The core plugin wire protocol stays UI-agnostic, while the interactive TUI and other UI hosts support ANSI-rendered statuslines, ANSI-rendered fullscreen command views, and semantic `display` blocks on `tool/call` responses. See [Plugin Protocol] for the core stdio NDJSON-RPC 2.0 transport and [Plugin Methods] for capability method schemas.

## Shared Render Context

Interactive hosts pass a `render` object inside `params.context` on [`command/invoke`][command-invoke] (omitted by headless hosts) so plugins can lay out ANSI output for the active viewport, [glyph preset][TUI], and [theme][Themes] without coupling to a UI toolkit.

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

| Field    | Type      | Description                                                                                                              |
| -------- | --------- | ------------------------------------------------------------------------------------------------------------------------ |
| `width`  | `integer` | Available body width in display columns, excluding 1-column horizontal shell padding on each side                        |
| `height` | `integer` | Available body height in display rows, excluding shell header, dividers, and footer                                      |
| `glyphs` | `object`  | `{ status_separator, ascii?, nerd? }`, where `ascii` and `nerd` are omitted when `false`                                 |
| `theme`  | `object`  | Map of semantic style slots for plugin views                                                                             |
| `ansi`   | `object`  | Pre-rendered ANSI SGR prefixes for `reset`, `bold`, `dim`, and every `theme` slot so script plugins can emit styled text |

Each style slot in `theme` accepts optional `fg` and `bg` [color values][theme-color-values] and optional `bold`, `dim`, `italic`, and `underlined` boolean modifiers.

## Statusline ANSI Lines

The interactive TUI renders up to 4 ANSI SGR-styled statusline rows from either `ox-plugin-statusline` or a custom one-shot `[statusline].command`:

- **RPC daemon / stdio mode (`ox-plugin-statusline`)**: The TUI sends `render` JSON-RPC 2.0 requests with the statusline JSON payload and reads `{ "lines": ["..."], "regions": [...] }` from the response, where `regions` is an optional array of [clickable regions][statusline-clickable-regions].
- **One-shot command mode (`[statusline].command`)**: The TUI pipes the statusline JSON payload to stdin and renders up to 4 lines from stdout, dropping empty trailing lines.

The statusline payload shares the `glyphs` object and style format with plugin views. Its `theme` object has its own slots, including `status_bar` and optional segment overrides (see [Statusline] for an example payload).

Width-only statusline resizes are debounced by `60ms`. Returned lines support ANSI SGR 16-color, 256-color, 24-bit RGB, and text modifiers.

## Plugin View Shell

When `command/invoke` returns a `view` object alongside `content` and `mode`, the interactive TUI parses, clamps, and caches the ANSI lines into the dockable `PluginView` shell (expanding to the full frame when terminal height cannot fit the bottom dock). Headless and non-UI hosts ignore `view` and fall back to `content` and `mode`.

![Plugin view shell rendering the multi-tab /stats view](../../assets/plugins/stats-command.webp)

Plugins can also return clickable `file://` links to self-contained offline HTML reports (for example [`/stats`][Stats Plugin] `report`), adapting automatically to light and dark color schemes:

![Self-contained /stats report HTML analytics view in light mode](../../assets/plugins/stats-report-light.webp)

![Self-contained /stats report HTML analytics view in dark mode](../../assets/plugins/stats-report-dark.webp)

### Payload Forms

The shell accepts these payload forms:

1. **Multi-tab view**: `title`, a non-empty `tabs` array (`{ label, lines, id?, scope_label?, filterable?, regions? }[]`), and optional `subtitle`, `filters` (`{ id, label, args }[]`), `active_filter`, and `footer`. When a tab omits `id`, the host assigns `tab-<index>`.

2. **Single-tab shorthand**: `{ lines: [...], title?, subtitle?, filters?, active_filter?, footer?, regions? }`. The host wraps `lines` into a single tab and renders the header without a tab strip:

   - `id`: `"main"`
   - `label`: defaults to `title`, or `"View"` when omitted
   - `scope_label`: copied from `subtitle`
   - `filterable`: `true` when `filters` is non-empty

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

Layout constraints by shell region:

- **Header**: Displays clickable filter pills on filterable tabs, or `scope_label` / `subtitle` on non-filterable tabs.
- **Dividers**: Omitted when terminal height is under 5 rows.
- **Body**: Adds 1-column horizontal padding on each side and clips optional body hit `regions` against the active vertical scroll offset while preserving drag-to-select copy and wheel scrolling.
- **Footer**: Appends optional custom `footer` text and a right-aligned scroll indicator (`first-last / total`) whenever content exceeds the viewport height, temporarily displaying local `inspect` notices until the next click or keypress.

See [Plugin View][keybindings-plugin-view] and [Mouse][keybindings-mouse] for keyboard and mouse controls (tab switching, filter cycling, body hit regions, scrolling, copying, refreshing, and closing).

Selecting a filter or pressing `r` re-invokes `command/invoke` with the selected filter's `args` (or the last command arguments when no filter is active). When the same plugin and command update the view in place, the shell scrolls to the top. It keeps the selected tab's position, falling back to the last tab if necessary.

### Body Hit Regions

Tabs (and the single-tab shorthand) may include an optional `regions` array of clickable rectangles in 0-based body-local cell coordinates (`{ row, col, width, height?, action }`, where `height` defaults to `1`). Unknown action types are skipped during deserialization for forward compatibility.

| Action `type`   | Fields                      | Host behavior                                                                                                               |
| --------------- | --------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `reinvoke`      | `args`                      | Re-invokes the owning plugin command with sanitized `args` (same security posture as filter `args`)                         |
| `inspect`       | `content`, optional `title` | Displays a sanitized local inspection notice in the fullscreen footer without an RPC round-trip                             |
| `slash_command` | `command`                   | Closes the view and dispatches an allowlisted slash command (`/context`, `/diff`, `/effort`, `/model`, `/resume`, `/stats`) |

### Debounced Resize Refresh

Terminal resizes are debounced by `60ms`. On resize, the TUI re-invokes `command/invoke` with updated `context.render` dimensions while keeping the selected tab and preserving the scroll position within the bounds of the refreshed view.

The TUI ignores resize responses after the view closes or a newer resize refresh starts.

### View Safety Caps

Before caching a `view` payload, the TUI strips embedded `\r` and `\n` characters from body lines, sanitizes single-line chrome labels (collapsing control characters and whitespace, appending `"..."` when truncated), and enforces these hard caps:

| Limit         | Cap      | Scope                                                                                                                 |
| ------------- | -------- | --------------------------------------------------------------------------------------------------------------------- |
| Tabs          | `8`      | Maximum tabs retained per view                                                                                        |
| Filters       | `8`      | Maximum top-level filter presets retained per view                                                                    |
| Lines per tab | `2000`   | Maximum ANSI lines retained per tab                                                                                   |
| Line size     | `4096`   | Maximum UTF-8 bytes retained per raw ANSI line (sliced at a char boundary)                                            |
| Total size    | `524288` | Maximum cumulative UTF-8 bytes (`512 KiB`) across all lines in a view                                                 |
| Label length  | `120`    | Maximum Unicode scalar values for titles, subtitles, footers, tabs, filters, `reinvoke` `args`, and `inspect` `title` |
| Hit regions   | `256`    | Maximum clickable body hit regions retained per tab (zero-size and out-of-bounds rectangles are dropped)              |
| Inspect text  | `240`    | Maximum Unicode scalar values for sanitized `inspect` action content                                                  |

## Semantic Tool Display Blocks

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

- **Block and field counts**: Capped at `64` blocks per `ToolDisplay` and `64` entries per `fields` block.
- **Single-line fields**: `summary`, `preview`, titles, `lang`, `path`, and `fields` entries are sanitized and capped at `120` characters.
- **Block `content`**: Capped at `200` lines and `16 KiB` (`16384` UTF-8 bytes). When shortened, `truncated` is set to `true` and dropped lines accumulate in `omitted_lines`.
- **Structured `diff` snapshots** (`old_text` and `new_text`): Preserved intact without truncation up to `1 MiB` combined UTF-8 bytes. When the combined size exceeds that cap, both `old_text` and `new_text` are omitted while the clamped unified diff `content` is kept.

[command-invoke]: methods.md#commandinvoke
[keybindings-mouse]: ../tui/keybindings.md#mouse
[keybindings-plugin-view]: ../tui/keybindings.md#plugin-view
[Plugin Methods]: methods.md
[Plugin Protocol]: protocol.md
[Stats Plugin]: ../../../plugins/ox-plugin-stats/README.md
[Statusline]: ../tui/statusline.md
[statusline-clickable-regions]: ../tui/statusline.md#clickable-regions
[theme-color-values]: ../tui/themes.md#color-values
[Themes]: ../tui/themes.md
[tool-call]: methods.md#toolcall
[TUI]: ../tui/tui.md#presets
