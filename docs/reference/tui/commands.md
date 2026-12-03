# Commands

Built-in interactive TUI slash commands and default keybindings.

## Slash Commands

| Command                  | Aliases       | Description                                                                                                |
| ------------------------ | ------------- | ---------------------------------------------------------------------------------------------------------- |
| `/clear`                 | None          | Clear transcript and conversation history                                                                  |
| `/clear-screen [N]`      | None          | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history    |
| `/fork [turn]`           | None          | Fork the active session, optionally up to a zero-based user turn index                                     |
| `/help`                  | None          | Show available slash commands and keybindings                                                              |
| `/palette`               | None          | Open searchable command palette                                                                            |
| `/quit`                  | `/exit`, `/q` | Exit the TUI                                                                                               |
| `/rewind [--no-prefill]` | None          | Open an interactive picker to rewind before an earlier user turn (prefills composer unless `--no-prefill`) |

## Keybindings

| Key                                         | Action                                                                                                      |
| ------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `Left`                                      | Move cursor left by one character                                                                           |
| `Right`                                     | Move cursor right by one character                                                                          |
| `Alt+Left`, `Ctrl+Left`                     | Move cursor left by one word                                                                                |
| `Alt+Right`, `Ctrl+Right`                   | Move cursor right by one word                                                                               |
| `Home`, `Cmd+Left`, `Ctrl+A`                | Move cursor to the start of the current line                                                                |
| `End`, `Cmd+Right`, `Ctrl+E`                | Move cursor to the end of the current line                                                                  |
| `Ctrl+Home`, `Cmd+Up`                       | Move cursor to the start of the input buffer                                                                |
| `Ctrl+End`, `Cmd+Down`                      | Move cursor to the end of the input buffer                                                                  |
| `Backspace`                                 | Delete character before the cursor                                                                          |
| `Delete`                                    | Delete character at the cursor                                                                              |
| `Alt+Backspace`, `Ctrl+Backspace`, `Ctrl+W` | Kill the word before the cursor                                                                             |
| `Alt+Delete`, `Ctrl+Delete`                 | Kill the word after the cursor                                                                              |
| `Cmd+Backspace`, `Ctrl+U`                   | Kill text to the start of the current line                                                                  |
| `Ctrl+K`                                    | Kill text to the end of the current line                                                                    |
| `Ctrl+Y`                                    | Yank the most recently killed text at the cursor                                                            |
| `Ctrl+P`                                    | Navigate to the previous prompt in session history                                                          |
| `Ctrl+N`                                    | Navigate to the next prompt in session history                                                              |
| `Ctrl+R`                                    | Open interactive reverse search over session prompt history                                                 |
| `Enter`                                     | Submit prompt or slash command (or queue steering when the agent is busy)                                   |
| `Ctrl+Enter`                                | Interrupt the active turn and inject the current input as steering (`steer-interrupt`)                      |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J`        | Insert a literal newline in the input buffer                                                                |
| `Up`                                        | Scroll transcript up by 1 line                                                                              |
| `Down`                                      | Scroll transcript down by 1 line                                                                            |
| `PageUp`                                    | Scroll transcript up by 5 lines                                                                             |
| `PageDown`                                  | Scroll transcript down by 5 lines                                                                           |
| `Ctrl+G`                                    | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                       |
| `Ctrl+L`                                    | Redraw the terminal and hide earlier turns while keeping recent turns and history (same as `/clear-screen`) |
| `Ctrl+O`                                    | Toggle expanded tool call details                                                                           |
| `Esc`                                       | Dismiss active overlay                                                                                      |
| `Ctrl+C`                                    | Quit                                                                                                        |
| `Ctrl+D`                                    | Delete character at cursor, or quit when the input buffer is empty                                          |

When configuring custom `[keybindings]` chords, use `Plus` for the `+` key (for example `Ctrl+Plus` or `Plus`).
