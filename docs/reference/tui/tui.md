---
title: TUI
description: Declarative layout, input box, transcript chrome, and glyph customization for the interactive TUI.
sidebar:
  order: 1
---

The `ox` TUI supports declarative layout, input box, transcript chrome, and glyph customization under `[tui]` in [`config.toml`][Configuration] and in standalone preset files under `tui/<name>.toml`. Built-in presets use the same TOML schema and live in [`crates/ox-tui/tui/`][tui-dir].

## Precedence

Effective TUI settings resolve from lowest to highest precedence:

1. Built-in [`tui/default.toml`][preset-default]
2. Active theme `[tui]` defaults (see [Themes])
3. Selected `[tui] preset` (built-in preset, bare `tui/<name>.toml` stem, or custom TOML file path)
4. Explicit user `[tui]` overrides in `config.toml` and `config.d/*.toml`

## Presets

Set `preset` under `[tui]` in `config.toml` to select a built-in preset, a bare `tui/<name>.toml` stem (from the configuration root or a package root), or a path to a custom TOML preset file:

```toml title="config.toml"
[tui]
preset = "nerd"

[tui.chrome]
density = "compact"
```

At startup, `ox` looks up a preset name in the configuration root, then in explicit [`package_roots`][Package Roots] (last to first), then in [bundled packages][Bundled Resource Packages], and finally in the built-in presets.

### Built-in Presets

| Name      | Description                                                        | Source                           |
| --------- | ------------------------------------------------------------------ | -------------------------------- |
| `default` | Default layout, input box, chrome, and Unicode glyphs              | [`default.toml`][preset-default] |
| `ascii`   | Pure 7-bit ASCII prompt and glyphs for legacy or minimal terminals | [`ascii.toml`][preset-ascii]     |
| `nerd`    | Nerd Font glyph set for patched terminal fonts                     | [`nerd.toml`][preset-nerd]       |

Standalone preset files (`tui/<name>.toml`) omit the `[tui]` prefix and use `show_welcome`, `transcript_view`, `[layout]`, `[input]`, `[chrome]`, `[glyphs]`, `[hints]`, `[tasks]`, and `[recap]` directly. They also support an optional top-level `inherits` field accepting a built-in preset name or a relative / absolute path to another preset file with cycle detection.

## Configuration Schema

Defaults below come from [`default.toml`][preset-default]. See [`ascii.toml`][preset-ascii] and [`nerd.toml`][preset-nerd] for preset overrides.

### `[tui]`

| Field             | Type      | Default    | Description                                                                                 |
| ----------------- | --------- | ---------- | ------------------------------------------------------------------------------------------- |
| `show_welcome`    | `boolean` | `true`     | Render the ephemeral startup welcome screen in the transcript pane before the first message |
| `transcript_view` | `string`  | `"normal"` | Initial transcript verbosity mode: `"focus"`, `"normal"`, or `"expanded"`                   |

In `"focus"` mode, contiguous completed tool calls and thinking blocks collapse into clickable summary rows while running tools, failed tools, and prose remain visible. Toggle focus mode interactively with `Ctrl+Shift+O` or `Alt+O` (`toggle-focus`).

When the transcript is empty and `show_welcome` is enabled, `ox` renders an ephemeral welcome screen inside the transcript pane:

- **Adaptive layout**: Wide terminals center a bounded-width container optically with left-aligned rows, while narrow or short terminals switch to a compact top-left view.
- **Clickable controls**: Clicking status metadata, quick entry points, or recent root sessions dispatches the matching overlay, mode cycle, shell prefill, or session resume directly (see [Mouse][keybindings-mouse]).
- **Lifecycle**: The welcome screen disappears on the first transcript entry (staying hidden after `/clear-screen`), reappears after `/clear`, and never mutates conversation history.

![Ephemeral startup welcome screen](../../assets/tui/welcome.webp)

### `[tui.layout]`

| Field              | Type       | Default                                 | Description                                                                                                                   |
| ------------------ | ---------- | --------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `slots`            | `string[]` | `["transcript", "input", "statusline"]` | Ordered vertical slots inside the primary canvas: `"header"`, `"transcript"`, `"input"`, `"statusline"`, and `"hints"`        |
| `diff_pane`        | `boolean`  | `false`                                 | Open the `/diff` Git pane by default on wide terminals when no persisted UI state override exists, leaving focus in the input |
| `side_breakpoint`  | `integer`  | `100`                                   | Terminal column threshold below which active side docks project into the bottom dock without altering saved slot assignments  |
| `min_primary_cols` | `integer`  | `52`                                    | Minimum column width reserved for the primary conversation canvas when fitting side docks                                     |

#### `[tui.layout.docks]` and `[tui.layout.panes]`

The workspace supports fixed `left`, `right`, and `bottom` dock slots around the primary canvas (see [TUI Layer Model]). Each dock slot hosts one or more dockable panes with clickable tab switching and a close button (`×`), and each divider supports mouse dragging to resize and double-clicking to reset to its configured ratio.

- **Slot defaults (`[tui.layout.docks.<slot>]`)**: Configure `open` (`false` by default) and `ratio` as clamped fractions of terminal width or height, using the defaults shown below.
- **Pane defaults (`[tui.layout.panes]`)**: Assign each dockable pane to `"left"`, `"right"`, or `"bottom"`. By default, `agents` docks on `"left"`, `side_chat`, `diff`, and `sessions` dock on `"right"`, and `plugin_view` docks on `"bottom"`.
- **Dockable panes**: `Agents` displays active subagents and background tasks with unread tracking, `SideChat` hosts `/side` conversations, `Diff` hosts `/diff` Git changes, `Sessions` hosts the `/resume` session picker, and `PluginView` hosts interactive plugin views such as `/stats`.
- **Runtime persistence**: Interactive layout changes from divider dragging, keyboard resizing, tab switches, and `/layout` commands persist atomically to `$XDG_STATE_HOME/ox/ui-state.toml` (`schema_version = 1`) so read-only `config.toml` files are never modified. The `side_chat`, `sessions`, and `plugin_view` panes are ephemeral and excluded from startup restore so fresh launches never render empty tabs. Run `/layout reset` to restore the declarative defaults from `config.toml`.

```toml title="config.toml"
[tui.layout]
slots = ["transcript", "input", "statusline"]
diff_pane = false
side_breakpoint = 100
min_primary_cols = 52

[tui.layout.docks.left]
open = false
ratio = 0.24

[tui.layout.docks.right]
open = false
ratio = 0.36

[tui.layout.docks.bottom]
open = false
ratio = 0.28

[tui.layout.panes]
agents = "left"
side_chat = "right"
diff = "right"
sessions = "right"
plugin_view = "bottom"
```

![Right-hand /diff Git sidebar beside the transcript](../../assets/tui/diff-pane.webp)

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

| Field          | Type      | Default | Description                                                                                                                                     |
| -------------- | --------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `capture`      | `boolean` | `true`  | Enable terminal mouse capture at startup for scrolling, clicking, and drag-to-select copy across TUI surfaces (toggle per session via `/mouse`) |
| `scroll_lines` | `integer` | `3`     | Number of transcript lines scrolled per mouse wheel tick (clamped to `≥ 1`)                                                                     |

#### `[tui.input.paste]`

![Composer chrome with inline attachment tokens and contextual hint bar](../../assets/tui/composer-chrome.webp)

| Field        | Type      | Default | Description                                                                                                              |
| ------------ | --------- | ------- | ------------------------------------------------------------------------------------------------------------------------ |
| `fold_lines` | `integer` | `8`     | Line count threshold above which bracketed text pastes attach as `pasted-N.txt` (shell-mode `!` pastes stay inline)      |
| `fold_chars` | `integer` | `512`   | Character count threshold above which bracketed text pastes attach as `pasted-N.txt` (shell-mode `!` pastes stay inline) |

#### `[tui.input.history]`

Persists composer prompt history per canonicalized working directory in `$XDG_STATE_HOME/ox/history.jsonl` (`0600`, coordinated by `history.lock`). Press `Ctrl+R` (or run `/history`) to search history, where multiline prompts display with `↵` separators and `Tab` toggles between the current project and all projects. While typing at the end of the composer input without an active completion popup, the TUI also renders dimmed inline ghost text from the most recent matching project history entry (and optionally supplies or upgrades it via non-blocking [`prompt/suggest`][prompt-suggest] plugin RPCs when a plugin advertises `capabilities.prompt_suggest`). Accept ghost text with `Tab` or `Right` at end of input, or dismiss it with `Esc`.

| Field             | Type      | Default | Description                                                            |
| ----------------- | --------- | ------- | ---------------------------------------------------------------------- |
| `enabled`         | `boolean` | `true`  | Enable recording and loading persistent composer prompt history        |
| `max_entries`     | `integer` | `1000`  | Maximum retained deduplicated history entries per project              |
| `max_entry_bytes` | `integer` | `16384` | Maximum byte length of a single recorded prompt entry                  |
| `ignore_space`    | `boolean` | `true`  | Skip recording prompts that start with a leading space before trimming |

#### `[tui.input.triggers]`

| Field                  | Type      | Default | Description                                                                               |
| ---------------------- | --------- | ------- | ----------------------------------------------------------------------------------------- |
| `command`              | `string`  | `"/"`   | Line-start trigger prefix for slash commands                                              |
| `shell`                | `string`  | `"!"`   | Line-start trigger prefix for local shell execution (`!!` inverts `shell_inject_default`) |
| `file`                 | `string`  | `"@"`   | Inline trigger prefix for workspace file completion                                       |
| `skill`                | `string`  | `"$"`   | Inline trigger prefix for skill completion and submit-time expansion                      |
| `shell_inject_default` | `boolean` | `true`  | Whether single-prefix `!cmd` injects its output into conversation context by default      |

Typing the shell trigger prefix (`!` or `!!`) switches the composer into shell mode with a top-left `SHELL` (or `SHELL · LOCAL`, `SHELL | LOCAL` in ASCII) border badge, an accented border and prompt, and a polarity-specific placeholder. Pressing `Esc` while idle with an empty shell prefix clears the composer back to prompt mode.

### `[tui.chrome]`

| Field                | Type      | Default    | Description                                                                    |
| -------------------- | --------- | ---------- | ------------------------------------------------------------------------------ |
| `density`            | `string`  | `"normal"` | Vertical spacing between transcript entries: `"compact"` or `"normal"`         |
| `activity_indicator` | `boolean` | `true`     | Show the live activity spinner row above the input box while a turn is running |

#### `[tui.chrome.prefixes]`

Configures the first-line and continuation prefix for each transcript message role. Each role accepts one of these value shapes:

- **Non-empty string**: Uses the string on the first line and hanging-indent spaces matching its display width on continuation lines.
- **Empty string (`""`)**: Renders both first and continuation lines at column 0 with no leading space.
- **Table (`{ first, continuation? }`)**: Sets `first` and an optional `continuation` string (omitting `continuation` uses the same hanging-indent rule).

```toml title="config.toml"
[tui.chrome.prefixes]
user = "❯ "
thinking = { first = "▎ ", continuation = "▎ " }
assistant = ""
system = "· "
```

See [`default.toml`][preset-default] and [`ascii.toml`][preset-ascii] for the built-in prefix values.

| Role        | Theme Slot                 | Description                          |
| ----------- | -------------------------- | ------------------------------------ |
| `user`      | `message.user_prefix`      | Prefix for user prompts              |
| `thinking`  | `message.thinking_prefix`  | Prefix for model reasoning           |
| `assistant` | `message.assistant_prefix` | Prefix for assistant responses       |
| `system`    | `message.system`           | Prefix for system notices and errors |

### `[tui.glyphs]`

All glyph fields default to the Unicode values in [`default.toml`][preset-default], with 7-bit ASCII and Nerd Font overrides in [`ascii.toml`][preset-ascii] and [`nerd.toml`][preset-nerd].

| Field              | Type                 | Description                                                                                                                    |
| ------------------ | -------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `tool_collapsed`   | `string`             | Fold marker for collapsed tool calls, local shell outputs, compaction summary cards, and thinking blocks                       |
| `tool_expanded`    | `string`             | Fold marker for expanded tool calls, local shell outputs, and compaction summary cards                                         |
| `tool_ok`          | `string`             | Status icon for successful tool calls                                                                                          |
| `tool_error`       | `string`             | Status icon for failed tool calls                                                                                              |
| `spinner`          | `string \| string[]` | Static glyph or animation frames for the activity indicator                                                                    |
| `tool_running`     | `string \| string[]` | Optional static glyph or animation frames for running tool calls and background tasks (inherits `spinner` when unset or empty) |
| `status_separator` | `string`             | Separator placed between statusline and header segments                                                                        |
| `attachment`       | `string`             | Fallback icon prefix rendered inside inline attachment tokens (empty in the `ascii` preset omits the icon)                     |
| `attachment_image` | `string`             | Optional icon override for `image/*` inline attachment tokens (inherits `attachment` when unset or empty)                      |
| `attachment_text`  | `string`             | Optional icon override for `text/*`, `application/json`, and `application/xml` inline attachment tokens                        |
| `attachment_pdf`   | `string`             | Optional icon override for `application/pdf` inline attachment tokens                                                          |
| `attachment_audio` | `string`             | Optional icon override for `audio/*` inline attachment tokens                                                                  |
| `attachment_video` | `string`             | Optional icon override for `video/*` inline attachment tokens                                                                  |
| `search`           | `string`             | Search input icon shown in searchable overlays and pickers                                                                     |
| `copy`             | `string`             | Icon prefix rendered before the `copy` label on fenced code block headers                                                      |
| `tip`              | `string`             | Icon prefix rendered inside the active contextual tip badge                                                                    |

### `[tui.hints]`

Controls contextual, rate-limited tips, including dynamic plugin tips via [`host/emit_hint`][Plugin Callbacks]. By default, tips render right-aligned on the bottom rail of the permanent above-input chrome zone whenever no notice or contextual action hint holds higher priority and space permits. Including `"hints"` in `layout.slots` moves tips into a dedicated slot that collapses to 0 rows when inactive and omits tips from the above-input rail:

- **Dismissal**: Press `Esc` when no higher-priority overlay, popup, focused pane, or pending cancellation handles it (including while the agent is busy) to dismiss the current tip permanently.
- **Auto-retirement and state**: Built-in tips retire automatically once you use the underlying feature. Display counts, dismissals, and retirements persist in `$XDG_STATE_HOME/ox/tui-hints.json`.

| Field                | Type      | Default | Description                                                                                                    |
| -------------------- | --------- | ------- | -------------------------------------------------------------------------------------------------------------- |
| `enabled`            | `boolean` | `true`  | Enable or disable contextual hints                                                                             |
| `max_shows_per_hint` | `integer` | `3`     | Maximum number of times each contextual hint is shown before retiring (non-contextual hints show at most once) |
| `cooldown_secs`      | `integer` | `86400` | Per-hint cooldown in seconds before showing the same hint                                                      |
| `min_interval_secs`  | `integer` | `300`   | Minimum interval in seconds between showing any two hints                                                      |

### `[tui.tasks]`

Controls the background task strip below the composer. The model and summary follow the task name in the configured order. When enabled, elapsed time stays at the right edge if space permits.

![Vertical background task strip scrolling with overflow hints and focusing a subagent in place](../../assets/tui/task-strip.webp)

```toml title="config.toml"
[tui.tasks]
segments = ["model", "elapsed", "summary"]
max_visible = 5
```

| Field         | Type       | Default                           | Description                                                                                                 |
| ------------- | ---------- | --------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `segments`    | `string[]` | `["model", "elapsed", "summary"]` | Metadata segments shown in each task row                                                                    |
| `max_visible` | `integer`  | `5`                               | Maximum strip rows shown at once before scrolling with `↑ N more` / `↓ N more` overflow hints (minimum `1`) |

| Segment   | Description                                                                                                                                                                |
| --------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `model`   | Resolved model display name for subagents and teammates (omitted for plugin tasks that have no model)                                                                      |
| `elapsed` | Compact elapsed duration since task start (`14s`, `2m15s`), frozen when the task reaches a terminal state                                                                  |
| `summary` | Structured subagent status (task description, phase, active tool detail, and turn count) or latest non-empty output line for plugin tasks, filling the remaining row width |

### `[tui.recap]`

Controls opt-in lazy on-return session recaps and optional mutually exclusive `model` or `profile` overrides for `/recap`. Recaps render a read-only card in the transcript without modifying conversation history or invalidating the provider prompt cache.

```toml title="config.toml"
[tui.recap]
idle_secs = 900
profile = "fast"
```

| Field       | Type      | Default | Description                                                                                                                                                                        |
| ----------- | --------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `idle_secs` | `integer` | None    | Idle duration in seconds before lazy on-return recap triggers on regaining terminal focus, first keystroke, or `/resume` of an old session (`0` disables, alias `recap_idle_secs`) |
| `model`     | `string`  | None    | Optional model key or wire model ID override for recap generation                                                                                                                  |
| `profile`   | `string`  | None    | Optional agent profile override for recap generation                                                                                                                               |

## Inline Attachments and Large Pastes

Attachments and large bracketed text pastes insert inline at the cursor position in the composer as single-line placeholder tokens, keeping surrounding text editable in place:

- **Attachment tokens**: Pasting or dropping media files, clipboard images, image data URIs, or text exceeding [`[tui.input.paste]`][tui-input-paste] thresholds (outside `!` shell mode) inserts a numbered token such as `[◫ Image #1: shot.png]` or `[◫ File #3: pasted-1.txt]`. Tokens render with the resolved `[tui.glyphs]` attachment icon (empty in the `ascii` preset), and multi-file drops insert all tokens separated by spaces in a single undo step.
- **Atomic editing**: Cursor movement, word navigation, word kills, `Backspace`, and `Delete` treat inline attachment tokens as atomic units.
- **History and round-trips**: Undo, Redo, Yank (`Ctrl+Y`), external editor (`Ctrl+G`), and unsent draft history browsing (`Up` / `Down`) preserve referenced attachment payloads while pruning unreferenced ones. Submitted prompt history strips attachment tokens so large pasted `.txt` attachments stay out of persisted history.
- **Ordered submission**: Submitting the composer preserves the inline order of interleaved text and attachments. Text attachments decode to text blocks on the wire, including on uncataloged models.

## Mouse Interaction

[`[tui.input.mouse]`][tui-input-mouse] sets whether terminal mouse capture starts enabled. While capture is enabled, scrolling, clicking controls (including plugin-declared body hit regions in plugin views), and drag-to-select copy work across TUI surfaces, and you can toggle capture per session via `/mouse` (see [Commands]) or `toggle-mouse-capture` (see [Keybindings]). See [Mouse][keybindings-mouse] for the full interaction table, drag-selection rules, and `Shift` / `Option` native text-selection bypass.

## Notices and Startup

A permanent above-input chrome zone (at least 1 row tall) sits flush above the input box so transient indicators never shift the transcript. Its top-down left flow stacks the activity indicator above queued steering rows, while its bottom-anchored rail keeps the centered jump-to-bottom pill and the right-aligned status message pinned directly above the input box (see [TUI Layer Model]).

- **Priority order**: Right-aligned messages resolve strictly in order: notices first, then contextual action hints while steering messages are queued, then contextual tips when `"hints"` is omitted from `layout.slots`.
- **Narrow viewports**: When left-flow content and a right-aligned message cannot share the bottom row, notices stack onto a dedicated bottom footer below the activity indicator and queued steering while action hints and tips yield to them.
- **Density spacing**: In `"normal"` density, a 1-row breathing gap sits above the chrome zone whenever the transcript is non-empty and viewport height permits.

![Right-aligned notice bar co-located with the activity indicator cycling through queued toasts](../../assets/tui/notice-bar.webp)

- **Priority notices**: Urgent prompts such as double-press quit confirmation and in-flight spinner notices for plugin startup, reload, and automatic restarts take display priority while active.
- **Persistent plugin notices**: Keyed [`host/notice`][host-notice] updates from plugins support `accent` severity and an optional live elapsed timer, staying visible until updated, cleared, or dismissed.
- **Toast queue**: Other notices for unavailable plugins, degraded or failed child services, clipboard feedback, and task cancellation errors play sequentially for a few seconds each, counting down the `(+N)` badge before clearing.
- **Click actions**: Clicking a plugin or MCP health notice opens the `/plugin` inspector overlay. Clicking any other notice, including a persistent keyed plugin notice, dismisses it and advances to the next queued toast. Action hints and tips on the bottom rail are non-clickable.
- **Pending steering**: Queued steering messages stack below the activity indicator in the left flow, scaling up to 8 rows on tall viewports and shrinking to preserve the minimum transcript height on short viewports. Only the final visible steering row reserves space for an inline right-aligned status message, and any overflow displays a `+N more queued` count on that final row.

Interactive TUI sessions open immediately while configured plugins load in the background with a `Loading plugins...` spinner notice. Prompts submitted before startup finishes queue and dispatch once ready. Pressing `Esc` or `Ctrl+C` cancels the queued submission and restores the draft to an empty composer.

## Inline Overlays

Confirmations, pickers, the command palette, completion popups, `/help`, scrollable info views, and the `/plugin` and `/doctor` inspectors float above the input box without reflowing or shifting the transcript behind them. Inline overlays leave a 1-row breathing gap above the input box when space permits and occlude everything behind both the panel and that gap visually and for mouse clicks (see [TUI Layer Model]).

List overlays such as pickers and slash-command selectors in [Commands] share top titles, vertical padding when viewport height allows, and bottom-border keybinding hints with a right-aligned position counter.

![Permission confirmation overlay over an active tool call](../../assets/tui/permission-confirm.webp)

Bare `/plugin` (or clicking a plugin or MCP health notice) opens the live inspector for active, restarting, and unavailable plugins, child services, and `statusline` health. `/doctor` opens the same read-only inspector with the offline diagnostics from [`ox doctor`][cli-doctor]:

![Inline /doctor inspector overlay moving selection and expanding check diagnostics](../../assets/tui/inspector.webp)

See [Inspector Overlay][keybindings-inspector] for navigation, expand / collapse, restart, reload, and copy shortcuts.

## Related References

- [Themes]: color palettes, semantic slots, and theme-bundled `[tui]` defaults.
- [Statusline]: built-in statusline styles, segments, and external ANSI command protocol.
- [Commands]: interactive TUI slash commands and input triggers.
- [Keybindings]: default keyboard shortcuts, fullscreen modes, and `[keybindings]` overrides.
- [TUI Layer Model]: z-order rendering stack, above-input chrome invariants, and slot sizing rules.

[Bundled Resource Packages]: ../extensions/packages.md#bundled-resource-packages
[cli-doctor]: ../core/cli.md#ox-doctor
[Commands]: commands.md
[Configuration]: ../core/configuration.md
[host-notice]: ../plugins/callbacks.md#hostnotice
[Keybindings]: keybindings.md
[keybindings-inspector]: keybindings.md#inspector-overlay-plugin-and-doctor
[keybindings-mouse]: keybindings.md#mouse
[Package Roots]: ../extensions/packages.md#package-roots
[Plugin Callbacks]: ../plugins/callbacks.md#hostemit_hint
[preset-ascii]: ../../../crates/ox-tui/tui/ascii.toml
[preset-default]: ../../../crates/ox-tui/tui/default.toml
[preset-nerd]: ../../../crates/ox-tui/tui/nerd.toml
[prompt-suggest]: ../plugins/methods.md#promptsuggest
[Statusline]: statusline.md
[Themes]: themes.md
[TUI Layer Model]: ../../architecture/tui-layers.md
[tui-dir]: ../../../crates/ox-tui/tui/
[tui-input-mouse]: #tuiinputmouse
[tui-input-paste]: #tuiinputpaste
