# Commands

Built-in interactive TUI slash commands and default keybindings.

## Slash Commands

| Command             | Aliases       | Description                                                                                             |
| ------------------- | ------------- | ------------------------------------------------------------------------------------------------------- |
| `/clear`            | None          | Clear transcript and conversation history                                                               |
| `/clear-screen [N]` | None          | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history |
| `/help`             | None          | Show available slash commands and keybindings                                                           |
| `/quit`             | `/exit`, `/q` | Exit the TUI                                                                                            |

## Keybindings

| Key                                                            | Action                                                                   |
| -------------------------------------------------------------- | ------------------------------------------------------------------------ |
| `Left`, `Right`                                                | Move cursor left or right by one character                               |
| `Alt+Left`, `Ctrl+Left`, `Alt+Right`, `Ctrl+Right`             | Move cursor left or right by one word                                    |
| `Home`, `Super+Left`, `Ctrl+A`, `End`, `Super+Right`, `Ctrl+E` | Move cursor to the start or end of the current line                      |
| `Ctrl+Home`, `Super+Up`, `Ctrl+End`, `Super+Down`              | Move cursor to the start or end of the input buffer                      |
| `Backspace`, `Delete`                                          | Delete character before or at the cursor                                 |
| `Alt+Backspace`, `Ctrl+Backspace`, `Ctrl+W`                    | Kill the word before the cursor                                          |
| `Alt+Delete`, `Ctrl+Delete`                                    | Kill the word after the cursor                                           |
| `Super+Backspace`, `Ctrl+U`, `Ctrl+K`                          | Kill text to the start or end of the current line                        |
| `Ctrl+Y`                                                       | Yank the most recently killed text at the cursor                         |
| `Ctrl+P`, `Ctrl+N`                                             | Navigate to the previous or next prompt in session history               |
| `Ctrl+R`                                                       | Open interactive reverse search over session prompt history              |
| `Enter`                                                        | Submit prompt or slash command                                           |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J`                           | Insert a literal newline in the input buffer                             |
| `Up`, `Down`                                                   | Scroll transcript up or down by 1 line                                   |
| `PageUp`, `PageDown`                                           | Scroll transcript up or down by 5 lines                                  |
| `Ctrl+G`                                                       | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)    |
| `Ctrl+L`                                                       | Redraw the terminal and hide earlier turns (keeps recent turns, history) |
| `Ctrl+O`                                                       | Toggle expanded tool call details                                        |
| `Esc`                                                          | Dismiss active overlay                                                   |
| `Ctrl+C`                                                       | Quit                                                                     |
| `Ctrl+D`                                                       | Delete character at cursor, or quit when the input buffer is empty       |
