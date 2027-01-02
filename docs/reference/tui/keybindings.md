---
title: Keybindings
description: Default keyboard shortcuts for the interactive TUI and custom keybindings overrides.
sidebar:
  order: 3
---

Default keyboard shortcuts for the interactive TUI, inline overlays, fullscreen modes, and `[keybindings]` overrides in `config.toml`. See [Commands] for slash commands and input triggers.

## Global and Session

| Key                           | Action Name            | Description                                                                                                                                                                                                 |
| ----------------------------- | ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Shift+Up`                    | `scroll-up`            | Scroll transcript up by 1 line                                                                                                                                                                              |
| `Shift+Down`                  | `scroll-down`          | Scroll transcript down by 1 line                                                                                                                                                                            |
| `PageUp`                      | `page-up`              | Scroll transcript up by one page                                                                                                                                                                            |
| `PageDown`                    | `page-down`            | Scroll transcript down by one page                                                                                                                                                                          |
| `Ctrl+Shift+P`, `Cmd+Shift+P` | `open-palette`         | Open searchable command palette                                                                                                                                                                             |
| `Ctrl+G`, `Ctrl+X Ctrl+E`     | `open-editor`          | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                                                                                                                       |
| `Esc Esc`                     | `open-rewind`          | Open fullscreen transcript rewind mode                                                                                                                                                                      |
| `Ctrl+L`                      | `clear-screen`         | Redraw the terminal and hide earlier turns while keeping recent turns and history                                                                                                                           |
| `Ctrl+O`                      | `toggle-expand`        | Expand or collapse all thinking blocks, tool details, shell output, and compaction cards, resetting per-entry click overrides                                                                               |
| `Ctrl+Shift+O`, `Alt+O`       | `toggle-focus`         | Toggle focus transcript view, collapsing contiguous completed tool calls and thinking blocks into clickable summary rows                                                                                    |
| `Alt+S`                       | `toggle-side-chat`     | Open the concurrent side-chat pane or switch focus between it and main                                                                                                                                      |
| `Ctrl+X Ctrl+D`               | `toggle-diff-pane`     | Toggle the right-hand Git diff side pane                                                                                                                                                                    |
| _(unbound)_                   | `toggle-mouse-capture` | Toggle terminal mouse capture for native text selection (also via `/mouse`, palette, or `[keybindings]`)                                                                                                    |
| `Alt+M`                       | `select-model`         | Open the filterable model picker for the current session                                                                                                                                                    |
| `Alt+T`                       | `cycle-effort`         | Cycle the active model's supported reasoning effort levels for the current session                                                                                                                          |
| `Shift+Tab`                   | `cycle-session-mode`   | Cycle the active [session mode][Permissions] (`Manual → Plan → YOLO → Manual`, or `Auto → Plan → Manual → YOLO → Auto` with a classifier)                                                                   |
| `Ctrl+B Ctrl+B`               | `detach-task`          | Move a running foreground `bash` command or [subagent][Subagents] to the background (press twice within 2s, or rebind under `[keybindings]`)                                                                |
| `Esc`                         | `dismiss-overlay`      | Dismiss overlay, popup, or hint, return empty focused subagent composer to `Root`, promote queued steering when busy and empty, or return focus to main (hiding narrow drawer without cancelling side chat) |
| `Ctrl+Z`                      | `suspend`              | Suspend the TUI to the background (`SIGTSTP`)                                                                                                                                                               |
| `Ctrl+C`                      | `interrupt`            | Dismiss overlay or popup, cancel focused side-chat stream, clear input, cancel focused subagent (empty composer), hide pane, or interrupt main turn / double-press exit                                     |
| `Ctrl+D`                      | `delete-or-eof`        | Delete character or inline token at cursor, or double-press within 2s when idle and empty to exit (warns on unfinished work)                                                                                |
| _(unbound)_                   | `quit`                 | Exit the TUI, prompting when unfinished work is active (also via `/quit`, palette, or `[keybindings]`)                                                                                                      |

## Composer

Cursor movement, word navigation, word kills, `Backspace`, and `Delete` treat inline attachment tokens, including large pasted text attachments, as atomic units. See [Inline Attachments and Large Pastes][tui-inline-tokens].

### Cursor Movement

| Key                          | Action Name         | Description                                                                                                            |
| ---------------------------- | ------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| `Left`                       | `move-cursor-left`  | Move cursor left by one character                                                                                      |
| `Right`                      | `move-cursor-right` | Move cursor right by one character, or accept inline ghost-text when at the end of input with no completion popup open |
| `Ctrl+Left`, `Alt+Left`      | `move-word-left`    | Move cursor left by one word                                                                                           |
| `Ctrl+Right`, `Alt+Right`    | `move-word-right`   | Move cursor right by one word                                                                                          |
| `Home`, `Ctrl+A`, `Cmd+Left` | `move-line-start`   | Move cursor to the start of the current line                                                                           |
| `End`, `Ctrl+E`, `Cmd+Right` | `move-line-end`     | Move cursor to the end of the current line                                                                             |
| `Ctrl+Home`, `Cmd+Up`        | `move-cursor-home`  | Move cursor to the start of the input buffer                                                                           |
| `Ctrl+End`, `Cmd+Down`       | `move-cursor-end`   | Move cursor to the end of the input buffer                                                                             |

### Editing, Undo, and Clipboard

| Key                                         | Action Name          | Description                                        |
| ------------------------------------------- | -------------------- | -------------------------------------------------- |
| `Backspace`                                 | `backspace`          | Delete character before the cursor                 |
| `Delete`                                    | `delete`             | Delete character at the cursor                     |
| `Ctrl+Backspace`, `Ctrl+W`, `Alt+Backspace` | `kill-word-left`     | Kill the word before the cursor                    |
| `Ctrl+Delete`, `Alt+Delete`                 | `kill-word-right`    | Kill the word after the cursor                     |
| `Ctrl+U`, `Cmd+Backspace`                   | `kill-to-line-start` | Kill text to the start of the current line         |
| `Ctrl+K`                                    | `kill-to-line-end`   | Kill text to the end of the current line           |
| `Alt+U`                                     | `clear-input`        | Clear the entire input buffer                      |
| `Ctrl+Y`                                    | `yank`               | Yank the most recently killed text at the cursor   |
| `Ctrl+_`, `Ctrl+Shift+-`, `Alt+Z`, `Cmd+Z`  | `undo`               | Undo last input edit                               |
| `Alt+Shift+Z`, `Cmd+Shift+Z`                | `redo`               | Redo last undone input edit                        |
| `Shift+Insert`, `Ctrl+V`, `Alt+V`           | `paste-clipboard`    | Paste an image or text from the local OS clipboard |

### History and Submission

| Key                       | Action Name       | Description                                                                                                                                                          |
| ------------------------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Up`, `Ctrl+P`            | `history-prev`    | Recall the latest queued steering message when the composer is empty, move up a line in multi-line input, or navigate to the previous prompt in persistent history   |
| `Down`, `Ctrl+N`          | `history-next`    | Move down a line in multi-line input, navigate to the next prompt in persistent history, or focus the background task strip when on the last line with tasks present |
| `Ctrl+R`                  | `reverse-search`  | Open interactive reverse search over persistent prompt history (`Tab` toggles current project / all projects)                                                        |
| `Tab`                     | _(contextual)_    | Accept the highlighted completion popup candidate when a popup is open, or accept inline ghost-text when at the end of input with no popup open                      |
| `Esc`                     | `dismiss-overlay` | Dismiss an active overlay, completion popup, or inline ghost-text suggestion                                                                                         |
| `Enter`                   | `submit`          | Submit prompt or slash command (or queue steering when the agent is busy)                                                                                            |
| `Ctrl+Enter`, `Alt+Enter` | `steer-interrupt` | Interrupt the active turn and inject the current input as [steering][Steering], or promote queued user messages immediately when the composer is empty               |
| `Shift+Enter`, `Ctrl+J`   | `insert-newline`  | Insert a literal newline in the input buffer                                                                                                                         |

## Overlays and Completion

Inline overlays and trigger completion popups handle their own navigation keys while open and dismiss on `Esc` (or `q` in read-only and non-filterable overlays). The command palette, help overlay, selection list, and text input overlays also support standard readline editing chords:

- **Cursor movement**: `Ctrl+A`, `Ctrl+E`, `Ctrl+B`, `Ctrl+F`, `Alt+B`, `Alt+F`, `Ctrl+Left`, `Ctrl+Right`.
- **Character and word deletion**: `Ctrl+H`, `Ctrl+D`, `Ctrl+W`, `Alt+Backspace`, `Ctrl+Backspace`, `Alt+D`, `Ctrl+Delete`.
- **Line kill**: `Ctrl+U`, `Ctrl+K`.

### Completion Popup

Overflowing completion lists scroll with a top-border position indicator.

| Key     | Description                                                                |
| ------- | -------------------------------------------------------------------------- |
| `Up`    | Select the previous candidate                                              |
| `Down`  | Select the next candidate                                                  |
| `Tab`   | Insert the highlighted candidate into the composer                         |
| `Enter` | Insert the highlighted candidate, or execute the highlighted slash command |
| `Esc`   | Dismiss the completion popup                                               |

### Command Palette

| Key              | Description                                                                               |
| ---------------- | ----------------------------------------------------------------------------------------- |
| `Up`, `Ctrl+P`   | Move to the previous entry                                                                |
| `Down`, `Ctrl+N` | Move to the next entry                                                                    |
| `Enter`          | Execute the selected command, or prefill the composer for commands that require arguments |
| _(typing)_       | Filter entries by name, description, or shortcut                                          |
| `Esc`            | Dismiss the command palette                                                               |

### Help Overlay (`/help`)

Opened with `/help [query]`. Lists slash commands, skills (including non-user-invocable skills with activation metadata), and keybindings with a wrapped detail pane for the highlighted entry and bottom-border hints and position counter.

| Key              | Description                                                                                                                    |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `Up`, `Ctrl+P`   | Move to the previous matching entry                                                                                            |
| `Down`, `Ctrl+N` | Move to the next matching entry                                                                                                |
| `Enter`          | Run immediate no-arg commands, or prefill the composer for commands with arguments, queued commands, and user-invocable skills |
| _(typing)_       | Filter entries by name, alias, source or kind keyword (`skill`, `plugin`, `keybinding`), shortcut, usage, or description       |
| `Esc`            | Dismiss the help overlay                                                                                                       |

### Selection List

| Key                                    | Description                                                                        |
| -------------------------------------- | ---------------------------------------------------------------------------------- |
| `Up`, `Ctrl+P`, `k` (non-filterable)   | Move to the previous match                                                         |
| `Down`, `Ctrl+N`, `j` (non-filterable) | Move to the next match                                                             |
| `Ctrl+R`                               | Cycle through matches                                                              |
| `Tab`                                  | Toggle current project vs all projects in reverse prompt history search            |
| `Enter`                                | Confirm the highlighted selection                                                  |
| _(typing)_                             | Filter items by substring (filterable selection lists)                             |
| `Esc`, `q` (non-filterable)            | Dismiss the selection list (`q` applies to non-filterable pickers such as `/mode`) |

### Confirmation

| Key                                 | Description                                                               |
| ----------------------------------- | ------------------------------------------------------------------------- |
| `Left`, `Right`, `Tab`, `Shift+Tab` | Move between decision buttons                                             |
| `Up`, `Down`                        | Scroll the message when it overflows, or move between buttons if it fits  |
| `PageUp`, `PageDown`                | Scroll the message by one page when it overflows                          |
| `y`                                 | Answer Yes or Allow once immediately                                      |
| `a`                                 | Allow in this session immediately on permission prompts with session rule |
| `n`                                 | Answer No or Deny immediately                                             |
| `d`                                 | Deny in this session immediately on permission prompts with session rule  |
| `Enter`                             | Confirm the highlighted choice                                            |
| `Esc`                               | Dismiss the confirmation (defaults to No or Deny)                         |

When a permission prompt opens while you are actively typing in the composer, side chat, or fullscreen text inputs, overlay keys are briefly guarded (`keys guarded` in the title) until typing pauses for 500ms. `Ctrl+C` and mouse interactions remain immediate.

### Text Input

| Key        | Description            |
| ---------- | ---------------------- |
| _(typing)_ | Edit single-line text  |
| `Enter`    | Submit the input       |
| `Esc`      | Dismiss the text input |

### Inspector Overlay (`/plugin` and `/doctor`)

| Key              | Description                                                                                    |
| ---------------- | ---------------------------------------------------------------------------------------------- |
| `Up`, `k`        | Move selection up by 1 row                                                                     |
| `Down`, `j`      | Move selection down by 1 row                                                                   |
| `PageUp`         | Scroll up by one page                                                                          |
| `PageDown`       | Scroll down by one page                                                                        |
| `Enter`, `Space` | Toggle expand or collapse on the selected row                                                  |
| `Right`, `l`     | Expand the selected row                                                                        |
| `Left`, `h`      | Collapse the selected row, or jump to its parent                                               |
| `r`              | Restart the selected plugin or service when idle (`/plugin`)                                   |
| `R`              | Reload all configured plugins when idle (`/plugin`) or rerun all diagnostic checks (`/doctor`) |
| `c`, `y`         | Copy the selected item's details to the clipboard                                              |
| `Esc`, `q`       | Close the inspector overlay                                                                    |

## Background Task Strip

When background subagents, teammates, or plugin tasks are active, a task strip renders below the composer (configured under [`[tui.tasks]`][tui-tasks]). Press `Down` from the bottom line of the composer to focus the first row.

| Key        | Description                                                                                                             |
| ---------- | ----------------------------------------------------------------------------------------------------------------------- |
| `Up`       | Move to the previous background task row (or return to composer on the first row)                                       |
| `Down`     | Move to the next background task row                                                                                    |
| `Right`    | Expand the selected collapsed finished-tasks summary row                                                                |
| `Left`     | Collapse the expanded finished-tasks summary row (from the summary row or an expanded finished task)                    |
| `Enter`    | Focus a subagent in place, open the fullscreen live preview for a plugin task, or toggle the finished-tasks summary row |
| `k`        | Cancel the selected active background task                                                                              |
| `x`        | Dismiss the selected finished task row, or dismiss all finished tasks from the finished-tasks summary row               |
| `Esc`, `q` | Return keyboard focus to the composer                                                                                   |

## Diff Side Pane

Opened with `/diff` or `Ctrl+X Ctrl+D` (or automatically on wide terminals when `[tui.layout] diff_pane = true`).

| Key                       | Description                                                                      |
| ------------------------- | -------------------------------------------------------------------------------- |
| `[`                       | Select the previous changed file                                                 |
| `]`                       | Select the next changed file                                                     |
| `Left`, `h`               | Scroll the unified diff body left                                                |
| `Right`, `l`              | Scroll the unified diff body right                                               |
| `0`                       | Reset horizontal scroll to the left edge                                         |
| `Up`, `Shift+Up`, `k`     | Scroll the unified diff body up by 1 line                                        |
| `Down`, `Shift+Down`, `j` | Scroll the unified diff body down by 1 line                                      |
| `PageUp`                  | Scroll the unified diff body up by one page                                      |
| `PageDown`                | Scroll the unified diff body down by one page                                    |
| `Home`, `g`               | Jump to the top of the selected file's diff                                      |
| `End`, `G`                | Jump to the bottom of the selected file's diff                                   |
| `Tab`, `Shift+Tab`        | Toggle between working-tree changes and `Branch vs main`                         |
| `r`                       | Trigger an asynchronous Git diff refresh immediately                             |
| `Esc`                     | Return focus to the main composer (hiding the fullscreen view on narrow screens) |
| `q`, `Ctrl+X Ctrl+D`      | Close the diff side pane                                                         |
| `Alt+S`                   | Switch to the Side Chat pane                                                     |

## Fullscreen Modes

### Rewind Mode

Opened with `/rewind [--no-prefill]` or `Esc Esc`. Both rewind and fork prefill the composer unless `--no-prefill` is passed. Transcript scrolling and expand toggling follow your configured single-chord global bindings.

| Key                    | Description                   |
| ---------------------- | ----------------------------- |
| `Up`, `k`, `Shift+Tab` | Select the previous user turn |
| `Down`, `j`, `Tab`     | Select the next user turn     |
| `Enter`                | Rewind to the selected turn   |
| `f`                    | Fork from the selected turn   |
| `Esc`, `q`             | Exit rewind mode              |

### Session Picker

Opened with `/resume`.

| Key                     | Description                                                                                                |
| ----------------------- | ---------------------------------------------------------------------------------------------------------- |
| `Up`                    | Move selection up by 1 row                                                                                 |
| `Down`                  | Move selection down by 1 row                                                                               |
| `Right`                 | Expand a collapsed session with branches or compacted epochs, or move to its first child                   |
| `Left`                  | Collapse an expanded session, or jump selection to its parent session                                      |
| `PageUp`                | Jump up by one page                                                                                        |
| `PageDown`              | Jump down by one page                                                                                      |
| `Tab`                   | Toggle between the current working directory and all projects                                              |
| `Shift+Tab`             | Cycle archive filter (`Active`, `Archived`, `All`)                                                         |
| `Ctrl+E`                | Toggle the conversation preview pane                                                                       |
| `Enter`                 | Switch to the highlighted session, or fork and open a new active session from a highlighted archived epoch |
| `Ctrl+F`                | Fork the highlighted session or archived epoch into a new active session                                   |
| `Ctrl+R`                | Rename the highlighted session inline (`Enter` to save, `Esc` to cancel)                                   |
| `Ctrl+A`                | Archive the highlighted non-active session, or unarchive an archived session in place                      |
| `Ctrl+D`, `Delete`      | Delete the highlighted non-active session after confirmation (`y` to delete, `n` or `Esc` to cancel)       |
| _(typing)_, `Backspace` | Filter sessions by title, ID, model, or working directory                                                  |
| `Esc`                   | Clear the active search query, or close the picker when the query is empty                                 |

### Task Preview

Open this overlay by clicking a background plugin task row or pressing `Enter` on a focused plugin task row to inspect live streamed output alongside task state, elapsed duration, and metadata. Background subagents and teammates focus in place inside the main transcript and composer, with a breadcrumb bar above the transcript (`Esc` on an empty composer returns to Root).

Incoming permission confirmation prompts close the preview automatically so approval dialogs stay visible.

| Key        | Description                                                                                                      |
| ---------- | ---------------------------------------------------------------------------------------------------------------- |
| `Left`     | Switch to the previous plugin task                                                                               |
| `Right`    | Switch to the next plugin task                                                                                   |
| `Up`       | Scroll the preview output up by 1 line                                                                           |
| `Down`     | Scroll the preview output down by 1 line                                                                         |
| `PageUp`   | Scroll the preview output up by one page                                                                         |
| `PageDown` | Scroll the preview output down by one page                                                                       |
| `Home`     | Jump to the top of the preview output                                                                            |
| `End`      | Jump to the bottom (live tail) of the preview output                                                             |
| `Ctrl+O`   | Expand or collapse all thinking blocks, tool call details, and shell output, and reset per-entry click overrides |
| `k`        | Cancel the viewed active plugin task                                                                             |
| `Esc`, `q` | Close the fullscreen preview                                                                                     |

### Plugin View

Opened by plugin slash commands that return a [fullscreen view][Plugin UI] (such as `/stats`). Copying while a fullscreen view is active displays transient confirmation or error feedback directly in the view footer without modifying the inline transcript.

| Key                      | Description                                                          |
| ------------------------ | -------------------------------------------------------------------- |
| `Tab`, `Right`, `l`      | Switch to the next tab                                               |
| `Shift+Tab`, `Left`, `h` | Switch to the previous tab                                           |
| `1`–`9`                  | Jump directly to a tab by number                                     |
| `t`, `f`, `]`            | Cycle to the next filter preset on filterable tabs                   |
| `[`                      | Cycle to the previous filter preset on filterable tabs               |
| `Up`, `k`                | Scroll the view body up by 1 line                                    |
| `Down`, `j`              | Scroll the view body down by 1 line                                  |
| `PageUp`                 | Scroll the view body up by one page                                  |
| `PageDown`               | Scroll the view body down by one page                                |
| `Home`                   | Jump to the top of the view body                                     |
| `End`                    | Jump to the bottom of the view body                                  |
| `c`, `y`                 | Copy the active tab's plain-text / Markdown content to the clipboard |
| `r`                      | Refresh the plugin view                                              |
| `Esc`, `q`               | Close the plugin view                                                |

### Entry Viewer

Opened by clicking `[Show all N lines]` on a large expanded tool call, shell output, thinking block, or compaction summary in the transcript, Side Chat, `/rewind`, or Task preview. Closing the viewer returns to the previous fullscreen mode when opened from `/rewind` or Task preview.

| Key         | Description                                                                   |
| ----------- | ----------------------------------------------------------------------------- |
| `Up`, `k`   | Scroll up by 1 line                                                           |
| `Down`, `j` | Scroll down by 1 line                                                         |
| `PageUp`    | Scroll up by one page                                                         |
| `PageDown`  | Scroll down by one page                                                       |
| `Home`, `g` | Jump to the top of the entry                                                  |
| `End`, `G`  | Jump to the bottom of the entry                                               |
| `c`, `y`    | Copy the entry's full raw content to the clipboard                            |
| `Esc`, `q`  | Close the entry viewer and return to the transcript or previous fullscreen UI |

## Mouse

When mouse capture is enabled (the default), scrolling, left-button drag-to-select copy, clicking controls (buttons, rows, and footer actions), and clicking outside popups or overlays to dismiss them work across interactive surfaces. Additional interactions:

| Surface                                        | Action                                                                   | Behavior                                                                                                                                                                                         |
| ---------------------------------------------- | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Any content pane, overlay, input, or popup     | Left-button drag and release                                             | Highlight cells in the originating pane, pause auto-follow, and copy on release                                                                                                                  |
| Any active drag selection                      | `Esc`, right-click, scroll, resize, or focus loss                        | Cancel the active selection without copying (`Esc` leaves open overlays and fullscreen modes open)                                                                                               |
| Transcript, Side Chat, `/rewind`, Task preview | Click tool call, shell output, compaction summary, or multi-line thought | Toggle expand or collapse on the clicked entry                                                                                                                                                   |
| Transcript                                     | Click a focus group summary row                                          | Expand or collapse that contiguous group of completed tool calls and thinking blocks                                                                                                             |
| Transcript                                     | Click a session recap card                                               | Toggle the recap body (`Ctrl+O` resets the card to expanded)                                                                                                                                     |
| Transcript, Side Chat, `/rewind`, Task preview | Click `[Show all N lines]` action                                        | Open the fullscreen entry viewer for that entry                                                                                                                                                  |
| Transcript, Side Chat, Task preview            | Click code block header `copy` button                                    | Copy the fenced code block's raw text to the clipboard                                                                                                                                           |
| Transcript, Side Chat                          | Click jump-to-bottom pill                                                | Scroll to the bottom of the pane and clear unread indicators when scrolled up                                                                                                                    |
| Input border or header                         | Click session mode badge                                                 | Cycle the active [session mode][Permissions] (equivalent to `Shift+Tab`)                                                                                                                         |
| Welcome screen                                 | Click summary item, entry point, or recent session                       | Open `/model`, `/effort`, `/doctor`, `/plugin`, `/help skill`, `/help`, or `/resume`, cycle mode, prefill `!` when empty, or resume the recent session                                           |
| `/rewind`, `/resume`                           | Double-click turn, session, or epoch                                     | Rewind to the turn, switch to the session, or fork from the archived epoch (single click selects)                                                                                                |
| `/resume`                                      | Click fold chevron                                                       | Expand or collapse a session's child branches and archived epochs                                                                                                                                |
| `/resume`                                      | Click scope or archive badge                                             | Toggle current working directory vs all projects, or cycle `Active` / `Archived` / `All`                                                                                                         |
| Side Chat pane                                 | Click pane or scroll wheel                                               | Focus the side-chat pane on click (click main to return focus) or scroll its transcript independently                                                                                            |
| Diff side pane                                 | Click file, scope badge, or wheel                                        | Focus the diff pane, select a file, toggle `Working` vs `Branch vs main`, or scroll the unified diff                                                                                             |
| Session breadcrumb bar                         | Click `← Root` or `[Esc back]`                                           | Return focus from an in-place subagent session back to `Root`                                                                                                                                    |
| Header, breadcrumb, or permission banner       | Click unfocused permission badge                                         | Focus the session with a pending permission prompt and display its approval overlay                                                                                                              |
| Background task strip                          | Click task or summary row                                                | Focus a subagent in place, open fullscreen live preview for a plugin task, or toggle the finished-tasks summary row                                                                              |
| Notice bar                                     | Click notice pill                                                        | Open the inline `/plugin` inspector for plugin or MCP notices, or dismiss other notices                                                                                                          |
| [Statusline]                                   | Click `dir`, `git`, `model`, `effort`, `context`, or `cost` segment      | Dispatch `/resume`, `/diff`, `/model`, `/effort`, `/context`, or `/stats`                                                                                                                        |
| Task preview                                   | Scroll wheel or click controls                                           | Scroll the preview output, expand or collapse all entries, or trigger footer actions                                                                                                             |
| Plugin view                                    | Click tabs, filters, body regions, footer, or wheel                      | Switch tabs, cycle filters, trigger plugin-declared body actions (re-invoke, inspect notice, or allowlisted slash command), scroll the view body, or copy, refresh, and close via footer actions |
| Entry viewer                                   | Scroll wheel or click footer actions                                     | Scroll the entry body, copy full raw content (`c copy`), or close the viewer (`Esc/q close`)                                                                                                     |

Mouse capture overrides and native selection:

- **One-off native selection**: Hold `Shift` while clicking or dragging (or `Option` in macOS Terminal.app) while capture is enabled.
- **Session toggle**: Run `/mouse [on | off | toggle]` (see [Commands]), select `toggle-mouse-capture` from `/palette`, or bind it under [`[keybindings]`][keybindings-config]. Bare `/mouse` toggles capture, while `/mouse on` and `/mouse off` set capture and resynchronize terminal state even when it already matches.
- **Startup default**: Set `capture = false` under [`[tui.input.mouse]`][tui-input-mouse] in `config.toml` to start sessions with mouse capture disabled (allowing native terminal text selection while ignoring TUI mouse clicks and scrolling).
- **Binding scope**: Single-chord `toggle-mouse-capture` bindings work globally across overlays, completion popups, side panes, and fullscreen modes without closing them, while multi-chord bindings trigger from the main composer.

## Customizing Keybindings

Override default global and composer keybindings under [`[keybindings]`][keybindings-config] in `config.toml` by mapping any kebab-case action name from the tables above to a single key string, a list of key strings, or `[]` to unbind the action. Each configured action replaces all default bindings for that action.

```toml title="config.toml"
[keybindings]
quit = "Ctrl+Q"
open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
open-editor = "Ctrl+X Ctrl+E"
toggle-expand = []
```

To invert `Enter` for multiline drafting and submit with `Ctrl+Enter` or `Alt+Enter` (rebind `steer-interrupt` as well to keep interrupt steering on another shortcut):

```toml title="config.toml"
[keybindings]
insert-newline = "Enter"
submit = ["Ctrl+Enter", "Alt+Enter"]
```

Chord syntax and surface scope:

- **Multi-chord sequences**: Separate chords with spaces.
- **Case-insensitive modifiers**: `Ctrl` / `Control`, `Alt` / `Opt` / `Option` / `Meta`, `Shift`, and `Cmd` / `Super` / `Command` / `Win`.
- **Built-in overlay and fullscreen bindings**: Overlay, popup, and fullscreen bindings are built in, while configured single-chord global bindings still apply to `quit`, `interrupt`, `suspend`, and `toggle-mouse-capture` across those surfaces, as well as to rewind-mode transcript scrolling and `toggle-expand` in rewind mode and task preview.

[Commands]: commands.md
[keybindings-config]: ../core/configuration.md#keybindings
[Permissions]: ../core/permissions.md#session-modes
[Plugin UI]: ../plugins/ui.md#fullscreen-plugin-view-shell
[Statusline]: statusline.md
[Steering]: ../core/steering.md
[Subagents]: ../extensions/subagents.md
[tui-inline-tokens]: tui.md#inline-attachments-and-large-pastes
[tui-input-mouse]: tui.md#tuiinputmouse
[tui-tasks]: tui.md#tuitasks
