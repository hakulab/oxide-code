---
title: Keybindings
description: Default keyboard shortcuts for the interactive TUI and custom keybindings overrides.
sidebar:
  order: 3
---

Default keyboard shortcuts for the interactive TUI, inline overlays, fullscreen modes, and `[keybindings]` overrides in `config.toml`. See [Commands] for slash commands and input triggers.

## Global and Session

| Key                           | Action Name          | Description                                                                                                                      |
| ----------------------------- | -------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `Shift+Up`                    | `scroll-up`          | Scroll transcript up by 1 line                                                                                                   |
| `Shift+Down`                  | `scroll-down`        | Scroll transcript down by 1 line                                                                                                 |
| `PageUp`                      | `page-up`            | Scroll transcript up by one page                                                                                                 |
| `PageDown`                    | `page-down`          | Scroll transcript down by one page                                                                                               |
| `Ctrl+Shift+P`, `Cmd+Shift+P` | `open-palette`       | Open searchable command palette (same as `/palette`)                                                                             |
| `Ctrl+G`, `Ctrl+X Ctrl+E`     | `open-editor`        | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                                            |
| `Esc Esc`                     | `open-rewind`        | Open fullscreen transcript rewind mode (same as `/rewind`)                                                                       |
| `Ctrl+L`                      | `clear-screen`       | Redraw the terminal and hide earlier turns while keeping recent turns and history (same as `/clear-screen`)                      |
| `Ctrl+O`                      | `toggle-expand`      | Toggle expanded thinking blocks and tool call details                                                                            |
| `Alt+S`                       | `toggle-side-chat`   | Open the concurrent side-chat pane or switch focus between it and main                                                           |
| `Ctrl+X Ctrl+D`               | `toggle-diff-pane`   | Toggle the right-hand Git diff side pane (same as `/diff`)                                                                       |
| `Alt+M`                       | `select-model`       | Open the filterable model picker to switch the active model for the current session (same as `/model`)                           |
| `Alt+T`                       | `cycle-effort`       | Cycle through the active model's supported reasoning effort levels for the current session                                       |
| `Shift+Tab`                   | `cycle-session-mode` | Cycle the active session mode (`Auto → Plan → Manual → YOLO → Auto`)                                                             |
| `Esc`                         | `dismiss-overlay`    | Dismiss active overlay, popup, or hint, or return focus to main (hiding narrow drawer without cancelling side chat)              |
| `Ctrl+Z`                      | `suspend`            | Suspend the TUI to the background (`SIGTSTP`)                                                                                    |
| `Ctrl+C`                      | `interrupt`          | Dismiss overlay or popup, cancel focused side-chat stream, clear input, or hide pane, or interrupt main turn / double-press exit |
| `Ctrl+D`                      | `delete-or-eof`      | Delete character at cursor, or press twice within 2s to exit when idle with an empty composer                                    |
| _(unbound)_                   | `quit`               | Exit the TUI immediately (also available via `/quit`, command palette, or custom `[keybindings]`)                                |

## Composer

### Cursor Movement

| Key                          | Action Name         | Description                                  |
| ---------------------------- | ------------------- | -------------------------------------------- |
| `Left`                       | `move-cursor-left`  | Move cursor left by one character            |
| `Right`                      | `move-cursor-right` | Move cursor right by one character           |
| `Ctrl+Left`, `Alt+Left`      | `move-word-left`    | Move cursor left by one word                 |
| `Ctrl+Right`, `Alt+Right`    | `move-word-right`   | Move cursor right by one word                |
| `Home`, `Ctrl+A`, `Cmd+Left` | `move-line-start`   | Move cursor to the start of the current line |
| `End`, `Ctrl+E`, `Cmd+Right` | `move-line-end`     | Move cursor to the end of the current line   |
| `Ctrl+Home`, `Cmd+Up`        | `move-cursor-home`  | Move cursor to the start of the input buffer |
| `Ctrl+End`, `Cmd+Down`       | `move-cursor-end`   | Move cursor to the end of the input buffer   |

### Editing, Undo, and Clipboard

| Key                                         | Action Name          | Description                                        |
| ------------------------------------------- | -------------------- | -------------------------------------------------- |
| `Backspace`                                 | `backspace`          | Delete character before the cursor                 |
| `Delete`                                    | `delete`             | Delete character at the cursor                     |
| `Ctrl+Backspace`, `Ctrl+W`, `Alt+Backspace` | `kill-word-left`     | Kill the word before the cursor                    |
| `Ctrl+Delete`, `Alt+Delete`                 | `kill-word-right`    | Kill the word after the cursor                     |
| `Ctrl+U`, `Cmd+Backspace`                   | `kill-to-line-start` | Kill text to the start of the current line         |
| `Ctrl+K`                                    | `kill-to-line-end`   | Kill text to the end of the current line           |
| `Ctrl+Y`                                    | `yank`               | Yank the most recently killed text at the cursor   |
| `Ctrl+_`, `Ctrl+Shift+-`, `Alt+Z`, `Cmd+Z`  | `undo`               | Undo last input edit                               |
| `Alt+Shift+Z`, `Cmd+Shift+Z`                | `redo`               | Redo last undone input edit                        |
| `Shift+Insert`, `Ctrl+V`, `Alt+V`           | `paste-clipboard`    | Paste an image or text from the local OS clipboard |

### History and Submission

| Key                                  | Action Name       | Description                                                                                                                                                       |
| ------------------------------------ | ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Up`, `Ctrl+P`                       | `history-prev`    | Recall the latest queued steering message when the composer is empty, move up a line in multi-line input, or navigate to the previous prompt in session history   |
| `Down`, `Ctrl+N`                     | `history-next`    | Move down a line in multi-line input, navigate to the next prompt in session history, or focus the background task strip when on the last line with tasks present |
| `Ctrl+R`                             | `reverse-search`  | Open interactive reverse search over session prompt history                                                                                                       |
| `Enter`                              | `submit`          | Submit prompt or slash command (or queue steering when the agent is busy)                                                                                         |
| `Ctrl+Enter`                         | `steer-interrupt` | Interrupt the active turn and inject the current input as steering                                                                                                |
| `Shift+Enter`, `Ctrl+J`, `Alt+Enter` | `insert-newline`  | Insert a literal newline in the input buffer                                                                                                                      |

## Overlays and Completion

Inline overlays and trigger completion popups handle their own navigation keys while open and dismiss on `Esc`.

| Surface          | Keys                                                                          | Behavior                                                                                                     |
| ---------------- | ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Completion popup | `Up` / `Down`, `Tab` or `Enter`, `Esc`                                        | Move through candidates, insert with `Tab` (or execute the highlighted slash command on `Enter`), or dismiss |
| Command palette  | `Up` / `Ctrl+P`, `Down` / `Ctrl+N`, `Enter`, `Esc`, typing + readline editing | Filter by name, description, or shortcut, move through entries, execute the selection, or dismiss            |
| Selection list   | `Up` / `Down`, `Ctrl+R`, `Enter`, `Backspace` / typing, `Esc`                 | Filter items by substring, move or cycle (`Ctrl+R`) through matches, confirm the selection, or dismiss       |
| Confirmation     | `Left` / `Right` / `Tab`, `y` / `n`, `Enter`, `Esc`                           | Toggle Yes / No, answer immediately with `y` or `n`, confirm the highlighted choice, or dismiss              |
| Text input       | `Enter`, `Esc`, typing + readline editing                                     | Edit single-line text, submit with `Enter`, or dismiss                                                       |
| Plugin status    | `Up` / `Down`, `j` / `k`, `PageUp` / `PageDown`, `r`, `Esc` / `q`             | Scroll plugin and child-service status rows, trigger a non-blocking reload (`r`), or close                   |

The command palette and text input overlays support standard readline editing chords:

- **Cursor movement**: `Ctrl+A`, `Ctrl+E`, `Ctrl+B`, `Ctrl+F`, `Alt+B`, `Alt+F`, `Ctrl+Left`, `Ctrl+Right`.
- **Character and word deletion**: `Ctrl+H`, `Ctrl+D`, `Ctrl+W`, `Alt+Backspace`, `Ctrl+Backspace`, `Alt+D`, `Ctrl+Delete`.
- **Line kill**: `Ctrl+U`, `Ctrl+K`.

## Background Task Strip

When background subagents, persistent teammates, or plugin background tasks are active, a vertical task list renders below the composer (up to `max_visible` rows, default `5`) showing each task's status icon, name, and configured metadata segments (`model`, `elapsed`, and `summary`, see [`[tui.tasks]`][tui-tasks]). Press `Down` from the bottom line of the composer to focus the first row.

| Key           | Behavior                                                                                |
| ------------- | --------------------------------------------------------------------------------------- |
| `Up` / `Down` | Move selection between background task rows (`Up` on the first row returns to composer) |
| `Enter`       | Open the fullscreen live preview for the selected task                                  |
| `k`           | Cancel the selected active background task                                              |
| `x`           | Dismiss the selected finished task row                                                  |
| `Esc`         | Return keyboard focus to the composer                                                   |

## Diff Side Pane

Opened with `/diff` or `Ctrl+X Ctrl+D` (or automatically on wide terminals when `[tui.layout] diff_pane = true`).

| Key                         | Behavior                                                                          |
| --------------------------- | --------------------------------------------------------------------------------- |
| `Left` / `Right`, `h` / `l` | Select the previous or next changed file                                          |
| `Up` / `Down`, `j` / `k`    | Scroll the unified diff body up or down by 1 line (`Shift+Up` / `Shift+Down` too) |
| `PageUp` / `PageDown`       | Scroll the unified diff body up or down by one page                               |
| `Home` / `g`, `End` / `G`   | Jump to the top or bottom of the selected file's diff                             |
| `Tab` / `Shift+Tab`         | Toggle between working-tree changes and `Branch vs main`                          |
| `r`                         | Trigger an asynchronous Git diff refresh immediately                              |
| `Esc`                       | Return focus to the main composer (hiding the fullscreen view on narrow screens)  |
| `q` / `Ctrl+X Ctrl+D`       | Close the diff side pane                                                          |
| `Alt+S`                     | Switch to the Side Chat pane                                                      |

## Fullscreen Modes

### Rewind Mode

Opened with `/rewind [--no-prefill]` or `Esc Esc`. Transcript scrolling and expand toggling follow your configured global bindings.

| Key                    | Behavior                                                                   |
| ---------------------- | -------------------------------------------------------------------------- |
| `Up`, `k`, `Shift+Tab` | Select the previous user turn                                              |
| `Down`, `j`, `Tab`     | Select the next user turn                                                  |
| `Enter`                | Rewind to the selected user turn (prefills composer unless `--no-prefill`) |
| `f`                    | Fork from the selected user turn (prefills composer unless `--no-prefill`) |
| `Esc`                  | Exit rewind mode without modifying the session                             |

### Session Picker

Opened with `/resume`.

| Key                   | Behavior                                                                                                   |
| --------------------- | ---------------------------------------------------------------------------------------------------------- |
| `Up` / `Down`         | Move selection up or down by 1 row                                                                         |
| `Right`               | Expand a collapsed session with branches or compacted epochs, or move to its first child                   |
| `Left`                | Collapse an expanded session, or jump selection to its parent session                                      |
| `PageUp` / `PageDown` | Jump up or down by one page                                                                                |
| `Tab`                 | Toggle between the current working directory and all projects                                              |
| `Ctrl+E`              | Toggle the conversation preview pane                                                                       |
| `Enter`               | Switch to the highlighted session, or fork and open a new active session from a highlighted archived epoch |
| `Ctrl+F`              | Fork the highlighted session or archived epoch into a new active session                                   |
| `Ctrl+R`              | Rename the highlighted session inline (`Enter` to save, `Esc` to cancel)                                   |
| `Ctrl+D` / `Delete`   | Delete the highlighted non-active session after confirmation (`y` to delete, `n` / `Esc` to cancel)        |
| Typing / `Backspace`  | Filter sessions by title, ID, model, or working directory                                                  |
| `Esc`                 | Clear the active search query, or close the picker when the query is empty                                 |

### Task Preview

Open this overlay by clicking a background task row or pressing `Enter` on a focused row. It shows live streamed output (128 KiB bounded buffer) alongside state, elapsed duration, description, and kind-specific metadata (profile, model, and turn count for subagents, or task kind and exit code for plugin tasks).

Incoming permission confirmation prompts close the preview automatically so approval dialogs stay visible.

| Key                   | Behavior                                                                                              |
| --------------------- | ----------------------------------------------------------------------------------------------------- |
| `Left` / `Right`      | Switch to the previous or next background task                                                        |
| `Up` / `Down`         | Scroll the preview output up or down by 1 line                                                        |
| `PageUp` / `PageDown` | Scroll the preview output up or down by one page                                                      |
| `Home` / `End`        | Jump to the top or bottom (live tail) of the preview output                                           |
| `Ctrl+O`              | Toggle expanded thinking blocks, tool call details, and shell output                                  |
| `m`                   | Open inline follow-up message input for an active subagent (`Enter` sends via mailbox, `Esc` cancels) |
| `k`                   | Cancel the viewed active background task                                                              |
| `Esc` / `q`           | Close the fullscreen preview                                                                          |

## Mouse

When mouse capture is enabled (the default), scrolling, clicking controls (buttons, rows, and footer actions), and clicking outside popups or overlays to dismiss them work across interactive surfaces. Additional interactions:

| Surface               | Action                                | Behavior                                                                                              |
| --------------------- | ------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Transcript, `/rewind` | Click tool call or multi-line thought | Toggle expanded thinking blocks and tool call details                                                 |
| Composer              | Click staged attachment chip          | Remove the attachment while idle                                                                      |
| `/rewind`, `/resume`  | Double-click turn, session, or epoch  | Rewind to the turn, switch to the session, or fork from the archived epoch (single click selects)     |
| `/resume`             | Click fold chevron                    | Expand or collapse a session's child branches and archived epochs                                     |
| `/resume`             | Click scope badge                     | Toggle between the current working directory and all projects                                         |
| Side Chat pane        | Click pane or scroll wheel            | Focus the side-chat pane on click (click main to return focus) or scroll its transcript independently |
| Diff side pane        | Click file, scope badge, or wheel     | Focus the diff pane, select a file, toggle `Working` vs `Branch vs main`, or scroll the unified diff  |
| Background task strip | Click task row                        | Open the fullscreen live preview for that background task                                             |
| Notice bar            | Click notice pill                     | Open the inline `/plugin` status overlay                                                              |
| Task preview          | Scroll wheel or click controls        | Scroll the preview output, toggle expanded blocks, or trigger footer actions                          |

Hold `Shift` while clicking or dragging (or `Option` in macOS Terminal.app) to bypass mouse capture for native terminal text selection. Set `capture = false` under [`[tui.input.mouse]`][tui-input-mouse] in `config.toml` to disable mouse capture completely.

## Customizing Keybindings

Override default global and composer keybindings under [`[keybindings]`][keybindings-config] in `config.toml` by mapping any kebab-case action name from the tables above to a single key string, a list of key strings, or `[]` to unbind the action. Each configured action replaces all default bindings for that action.

```toml
[keybindings]
quit = "Ctrl+Q"
open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
open-editor = "Ctrl+X Ctrl+E"
toggle-expand = []
```

Separate multi-chord sequences with spaces. Modifier names are case-insensitive: `Ctrl` (`Control`), `Alt` (`Opt`, `Option`, `Meta`), `Shift`, and `Cmd` (`Super`, `Command`, `Win`). Overlay, popup, and fullscreen bindings are built in, while rewind-mode transcript scrolling and expand actions follow configured global bindings.

[Commands]: commands.md
[keybindings-config]: ../core/configuration.md#keybindings
[tui-input-mouse]: tui.md#tuiinputmouse
[tui-tasks]: tui.md#tuitasks
