---
title: Keybindings
description: Default keyboard shortcuts for the interactive TUI and custom keybindings overrides.
---

Default keyboard shortcuts for the interactive TUI, inline overlays, fullscreen modes, and `[keybindings]` overrides in `config.toml`. See [Commands](commands.md) for slash commands and input triggers.

## Global and Session

| Key                           | Action Name       | Description                                                                                                 |
| ----------------------------- | ----------------- | ----------------------------------------------------------------------------------------------------------- |
| `Shift+Up`                    | `scroll-up`       | Scroll transcript up by 1 line                                                                              |
| `Shift+Down`                  | `scroll-down`     | Scroll transcript down by 1 line                                                                            |
| `PageUp`                      | `page-up`         | Scroll transcript up by one page                                                                            |
| `PageDown`                    | `page-down`       | Scroll transcript down by one page                                                                          |
| `Ctrl+Shift+P`, `Cmd+Shift+P` | `open-palette`    | Open searchable command palette (same as `/palette`)                                                        |
| `Ctrl+G`, `Ctrl+X Ctrl+E`     | `open-editor`     | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                       |
| `Esc Esc`                     | `open-rewind`     | Open fullscreen transcript rewind mode (same as `/rewind`)                                                  |
| `Ctrl+L`                      | `clear-screen`    | Redraw the terminal and hide earlier turns while keeping recent turns and history (same as `/clear-screen`) |
| `Ctrl+O`                      | `toggle-expand`   | Toggle expanded thinking blocks and tool call details                                                       |
| `Esc`                         | `dismiss-overlay` | Dismiss active overlay, completion popup, or contextual hint                                                |
| `Ctrl+C`                      | `quit`            | Quit                                                                                                        |
| `Ctrl+D`                      | `quit-if-empty`   | Delete character at cursor, or quit when the input buffer is empty                                          |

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
| `Ctrl+V`, `Alt+V`                           | `paste-clipboard`    | Paste an image or text from the local OS clipboard |

### History and Submission

| Key                                  | Action Name       | Description                                                                              |
| ------------------------------------ | ----------------- | ---------------------------------------------------------------------------------------- |
| `Up`, `Ctrl+P`                       | `history-prev`    | Move up a line in multi-line input or navigate to the previous prompt in session history |
| `Down`, `Ctrl+N`                     | `history-next`    | Move down a line in multi-line input or navigate to the next prompt in session history   |
| `Ctrl+R`                             | `reverse-search`  | Open interactive reverse search over session prompt history                              |
| `Enter`                              | `submit`          | Submit prompt or slash command (or queue steering when the agent is busy)                |
| `Ctrl+Enter`                         | `steer-interrupt` | Interrupt the active turn and inject the current input as steering                       |
| `Shift+Enter`, `Ctrl+J`, `Alt+Enter` | `insert-newline`  | Insert a literal newline in the input buffer                                             |

## Overlays and Completion

Inline overlays and trigger completion popups handle their own navigation keys while open and dismiss on `Esc`.

| Surface          | Keys                                                                          | Behavior                                                                                               |
| ---------------- | ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Completion popup | `Up` / `Down`, `Tab` or `Enter`, `Esc`                                        | Move through candidates, insert the highlighted candidate (submitting if already exact), or dismiss    |
| Command palette  | `Up` / `Ctrl+P`, `Down` / `Ctrl+N`, `Enter`, `Esc`, typing + readline editing | Filter by name, description, or shortcut, move through entries, execute the selection, or dismiss      |
| Selection list   | `Up` / `Down`, `Ctrl+R`, `Enter`, `Backspace` / typing, `Esc`                 | Filter items by substring, move or cycle (`Ctrl+R`) through matches, confirm the selection, or dismiss |
| Confirmation     | `Left` / `Right` / `Tab`, `y` / `n`, `Enter`, `Esc`                           | Toggle Yes / No, answer immediately with `y` or `n`, confirm the highlighted choice, or dismiss        |
| Text input       | `Enter`, `Esc`, typing + readline editing                                     | Edit single-line text, submit with `Enter`, or dismiss                                                 |

The command palette and text input overlays support standard readline editing chords (`Ctrl+A`, `Ctrl+E`, `Ctrl+B`, `Ctrl+F`, `Alt+B`, `Alt+F`, `Ctrl+Left`, `Ctrl+Right`, `Ctrl+H`, `Ctrl+D`, `Ctrl+W`, `Alt+Backspace`, `Ctrl+Backspace`, `Alt+D`, `Ctrl+Delete`, `Ctrl+U`, and `Ctrl+K`).

## Fullscreen Modes

### Rewind Mode

Opened with `/rewind [--no-prefill]` or `Esc Esc`. Transcript scrolling and expand toggling (`scroll-up`, `scroll-down`, `page-up`, `page-down`, and `toggle-expand`) follow your configured global bindings.

| Key                    | Behavior                                                                   |
| ---------------------- | -------------------------------------------------------------------------- |
| `Up`, `k`, `Shift+Tab` | Select the previous user turn                                              |
| `Down`, `j`, `Tab`     | Select the next user turn                                                  |
| `Enter`                | Rewind to the selected user turn (prefills composer unless `--no-prefill`) |
| `f`                    | Fork from the selected user turn (prefills composer unless `--no-prefill`) |
| `Esc`                  | Exit rewind mode without modifying the session                             |

### Session Picker

Opened with `/resume`.

| Key                   | Behavior                                                                                            |
| --------------------- | --------------------------------------------------------------------------------------------------- |
| `Up` / `Down`         | Move selection up or down by 1 session                                                              |
| `PageUp` / `PageDown` | Jump up or down by one page                                                                         |
| `Tab`                 | Toggle between the current working directory and all projects                                       |
| `Ctrl+E`              | Toggle the conversation preview pane                                                                |
| `Enter`               | Switch to the highlighted session                                                                   |
| `Ctrl+F`              | Fork the highlighted session                                                                        |
| `Ctrl+R`              | Rename the highlighted session inline (`Enter` to save, `Esc` to cancel)                            |
| `Ctrl+D`              | Delete the highlighted non-active session after confirmation (`y` to delete, `n` / `Esc` to cancel) |
| Typing / `Backspace`  | Filter sessions by title, ID, model, or working directory                                           |
| `Esc`                 | Clear the active search query, or close the picker when the query is empty                          |

## Mouse

When mouse capture is enabled (the default), left-clicking and scrolling work across interactive surfaces.

| Surface                  | Action                                | Behavior                                                      |
| ------------------------ | ------------------------------------- | ------------------------------------------------------------- |
| Transcript               | Wheel up / down                       | Scroll transcript up or down                                  |
| Transcript               | Click tool call or multi-line thought | Toggle expanded thinking blocks and tool call details         |
| Composer attachments     | Click attachment chip                 | Remove the clicked staged attachment while idle               |
| Statusline               | Click `expanded` badge                | Toggle expanded thinking blocks and tool call details         |
| Completion popup         | Wheel up / down                       | Move through candidates                                       |
| Completion popup         | Click row                             | Accept the clicked candidate                                  |
| Completion popup         | Click outside                         | Dismiss the popup                                             |
| Overlays (list, palette) | Wheel up / down                       | Move selection up or down                                     |
| Overlays (list, palette) | Click row                             | Activate the clicked item                                     |
| Overlays (confirm)       | Click `[Yes]`                         | Confirm yes                                                   |
| Overlays (confirm)       | Click `[No]`                          | Confirm no                                                    |
| Overlays (any)           | Click outside                         | Dismiss the active overlay                                    |
| `/rewind`                | Wheel up / down                       | Scroll transcript up or down                                  |
| `/rewind`                | Click turn                            | Select the clicked user turn                                  |
| `/rewind`                | Double-click turn                     | Rewind to the clicked user turn                               |
| `/rewind`                | Click tool call or multi-line thought | Toggle expanded thinking blocks and tool call details         |
| `/rewind`                | Click footer action                   | Run the clicked footer action                                 |
| `/resume`                | Wheel up / down on session list       | Move selection up or down                                     |
| `/resume`                | Wheel up / down on preview pane       | Scroll preview pane up or down                                |
| `/resume`                | Click session row                     | Select the clicked session                                    |
| `/resume`                | Double-click session row              | Switch to the clicked session                                 |
| `/resume`                | Click scope badge                     | Toggle between the current working directory and all projects |
| `/resume`                | Click footer action                   | Run the clicked footer action                                 |

Hold `Shift` while clicking or dragging (or `Option` in macOS Terminal.app) to bypass mouse capture for native terminal text selection. Set `capture = false` under `[input.mouse]` in `config.toml` to disable mouse capture completely.

## Customizing Keybindings

Override default global and composer keybindings under [`[keybindings]`](../core/configuration.md#keybindings) in `config.toml` by mapping any kebab-case action name from the tables above to a single key string, a list of key strings, or `[]` to unbind the action. Each configured action replaces all default bindings for that action.

```toml
[keybindings]
quit = "Ctrl+Q"
open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
open-editor = "Ctrl+X Ctrl+E"
toggle-expand = []
```

Separate multi-chord sequences with spaces. Modifier names are case-insensitive and accept `Ctrl` (`Control`), `Alt` (`Opt`, `Option`, `Meta`), `Shift`, and `Cmd` (`Super`, `Command`, `Win`). Overlay, completion popup, and fullscreen mode bindings are built in, while transcript viewport actions in rewind mode (`scroll-up`, `scroll-down`, `page-up`, `page-down`, and `toggle-expand`) follow their configured global bindings.
