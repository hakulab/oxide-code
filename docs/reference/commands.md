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

| Key                                         | Action                                                                   |
| ------------------------------------------- | ------------------------------------------------------------------------ |
| `Enter`                                     | Submit prompt or slash command                                           |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J`        | Insert a literal newline in the input buffer                             |
| `Left`, `Right`, `Ctrl+B`, `Ctrl+F`         | Move cursor left or right by one character                               |
| `Alt+B`, `Alt+F`, `Ctrl+Left`, `Ctrl+Right` | Move cursor left or right by one word                                    |
| `Ctrl+A`, `Ctrl+E`                          | Move cursor to the start or end of the current line                      |
| `Home`, `End`                               | Move cursor to the start or end of the input buffer                      |
| `Backspace`, `Ctrl+H`, `Delete`             | Delete character before or at the cursor                                 |
| `Ctrl+U`, `Ctrl+K`                          | Kill text to the start or end of the current line                        |
| `Ctrl+W`, `Alt+Backspace`, `Ctrl+Backspace` | Kill the word before the cursor                                          |
| `Alt+D`, `Ctrl+Delete`                      | Kill the word after the cursor                                           |
| `Ctrl+Y`                                    | Yank the most recently killed text at the cursor                         |
| `Ctrl+P`, `Ctrl+N`                          | Navigate to the previous or next prompt in session history               |
| `Ctrl+R`                                    | Open interactive reverse search over session prompt history              |
| `Ctrl+G`                                    | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)    |
| `Up`, `Down`                                | Scroll transcript up or down by 1 line                                   |
| `PageUp`, `PageDown`                        | Scroll transcript up or down by 5 lines                                  |
| `Ctrl+L`                                    | Redraw the terminal and hide earlier turns (keeps recent turns, history) |
| `Ctrl+O`                                    | Toggle expanded tool call details                                        |
| `Esc`                                       | Dismiss active overlay                                                   |
| `Ctrl+C`                                    | Quit                                                                     |
| `Ctrl+D`                                    | Delete character at cursor, or quit when the input buffer is empty       |
