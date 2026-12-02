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

| Key                        | Action                                                                   |
| -------------------------- | ------------------------------------------------------------------------ |
| `Enter`                    | Submit prompt or slash command                                           |
| `Shift+Enter`, `Alt+Enter` | Insert a literal newline in the input buffer                             |
| `Left`, `Right`            | Move cursor left or right                                                |
| `Home`, `End`              | Move cursor to the start or end of the input buffer                      |
| `Backspace`, `Delete`      | Delete character before or at the cursor                                 |
| `Up`, `Down`               | Scroll transcript up or down by 1 line                                   |
| `PageUp`, `PageDown`       | Scroll transcript up or down by 5 lines                                  |
| `Ctrl+L`                   | Redraw the terminal and hide earlier turns (keeps recent turns, history) |
| `Ctrl+O`                   | Toggle expanded tool call details                                        |
| `Esc`                      | Dismiss active overlay                                                   |
| `Ctrl+C`                   | Quit                                                                     |
| `Ctrl+D`                   | Quit when the input buffer is empty                                      |
