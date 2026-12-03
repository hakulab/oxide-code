# Commands

Built-in interactive TUI slash commands and default keybindings.

## Slash Commands

| Command                          | Aliases       | Description                                                                                                |
| -------------------------------- | ------------- | ---------------------------------------------------------------------------------------------------------- |
| `/clear`                         | None          | Clear transcript and conversation history                                                                  |
| `/clear-screen [N]`              | None          | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history    |
| `/compact [focus]`               | None          | Compact older conversation history into a summary, optionally focusing on specific details                 |
| `/copy [code [n]]`               | None          | Copy the last assistant message or a fenced code block to the system clipboard via OSC 52                  |
| `/export [path]`                 | None          | Export the conversation transcript to a Markdown file (defaults to `ox-export-<session-or-timestamp>.md`)  |
| `/fork [turn]`                   | None          | Fork the active session, optionally up to a zero-based user turn index                                     |
| `/help`                          | None          | Show available slash commands and keybindings                                                              |
| `/palette`                       | None          | Open searchable command palette                                                                            |
| `/quit`                          | `/exit`, `/q` | Exit the TUI                                                                                               |
| `/rewind [--no-prefill]`         | None          | Open an interactive picker to rewind before an earlier user turn (prefills composer unless `--no-prefill`) |
| `/stats [day\|week\|month\|all]` | None          | Show token usage statistics for the selected period (default `all`, overridable by plugins)                |

`/copy` uses OSC 52, which works out of the box in Ghostty, Kitty, WezTerm, Alacritty, and VS Code local terminals, requires enabling clipboard write in iTerm2 and `allow-passthrough on` in `tmux`, and is unsupported in Apple Terminal.app.

`/export [path]` writes `User`, `Assistant`, collapsible `<details>` `ToolCall`, and `Shell` entries as GitHub Flavored Markdown, skipping `Thinking`, `System`, and `Markdown` entries. Relative paths resolve against the active working directory, and missing parent directories are created automatically.

Active plugins can register additional slash commands and override `/stats` (core built-ins such as `/clear`, `/clear-screen`, `/compact`, `/copy`, `/export`, `/fork`, `/help`, `/palette`, `/quit`, and `/rewind` cannot be shadowed). When a plugin advertises `stats`, `/stats` dispatches asynchronously to that plugin via `command/invoke`, falling back to the built-in summary when no plugin provides `stats`.

## Input Triggers and Local Shell

Trigger prefixes are configurable under `[tui.input.triggers]` in `config.toml` (see [TUI](tui.md#tuiinputtriggers)):

| Prefix  | Scope      | Behavior                                                                                                                     |
| ------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `/cmd`  | Line-start | Execute a slash command (completion popup shows `[cmd]` candidates)                                                          |
| `!cmd`  | Line-start | Execute `sh -c <cmd>` locally in `cwd` (bounded to 64 KiB) and inject output into context when `shell_inject_default = true` |
| `!!cmd` | Line-start | Execute `sh -c <cmd>` locally and invert `shell_inject_default` (local-only by default)                                      |
| `@path` | Inline     | Workspace file completion (skips `.git`, `target`, and `node_modules`)                                                       |
| `$name` | Inline     | Skill completion and submit-time expansion for known `user_invocable` skills (unknown tokens like `$HOME` stay untouched)    |

When `skill` and `command` share the same prefix (for example `skill = "/"` alongside `command = "/"`), line-start completion merges `[cmd]` and `[skill]` candidates into one popup (commands win exact name collisions), while mid-prompt completion shows only `[skill]` candidates.

While the non-blocking completion popup is open, `Up` and `Down` navigate candidates, `Tab` or `Enter` inserts the highlighted candidate, and `Esc` dismisses the popup.

## Keybindings

| Key                                         | Action                                                                                                      |
| ------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `Left`                                      | Move cursor left by one character                                                                           |
| `Right`                                     | Move cursor right by one character                                                                          |
| `Ctrl+Left`, `Alt+Left`                     | Move cursor left by one word                                                                                |
| `Ctrl+Right`, `Alt+Right`                   | Move cursor right by one word                                                                               |
| `Home`, `Ctrl+A`, `Cmd+Left`                | Move cursor to the start of the current line                                                                |
| `End`, `Ctrl+E`, `Cmd+Right`                | Move cursor to the end of the current line                                                                  |
| `Ctrl+Home`, `Cmd+Up`                       | Move cursor to the start of the input buffer                                                                |
| `Ctrl+End`, `Cmd+Down`                      | Move cursor to the end of the input buffer                                                                  |
| `Backspace`                                 | Delete character before the cursor                                                                          |
| `Delete`                                    | Delete character at the cursor                                                                              |
| `Ctrl+Backspace`, `Ctrl+W`, `Alt+Backspace` | Kill the word before the cursor                                                                             |
| `Ctrl+Delete`, `Alt+Delete`                 | Kill the word after the cursor                                                                              |
| `Ctrl+U`, `Cmd+Backspace`                   | Kill text to the start of the current line                                                                  |
| `Ctrl+K`                                    | Kill text to the end of the current line                                                                    |
| `Ctrl+Y`                                    | Yank the most recently killed text at the cursor                                                            |
| `Ctrl+P`                                    | Navigate to the previous prompt in session history                                                          |
| `Ctrl+N`                                    | Navigate to the next prompt in session history                                                              |
| `Ctrl+R`                                    | Open interactive reverse search over session prompt history                                                 |
| `Enter`                                     | Submit prompt or slash command (or queue steering when the agent is busy)                                   |
| `Ctrl+Enter`                                | Interrupt the active turn and inject the current input as steering (`steer-interrupt`)                      |
| `Shift+Enter`, `Ctrl+J`, `Alt+Enter`        | Insert a literal newline in the input buffer                                                                |
| `Up`                                        | Scroll transcript up by 1 line                                                                              |
| `Down`                                      | Scroll transcript down by 1 line                                                                            |
| `PageUp`                                    | Scroll transcript up by 5 lines                                                                             |
| `PageDown`                                  | Scroll transcript down by 5 lines                                                                           |
| `Ctrl+G`, `Ctrl+X Ctrl+E`                   | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                       |
| `Esc Esc`                                   | Open the interactive rewind picker (same as `/rewind`)                                                      |
| `Ctrl+L`                                    | Redraw the terminal and hide earlier turns while keeping recent turns and history (same as `/clear-screen`) |
| `Ctrl+O`                                    | Toggle expanded tool call details                                                                           |
| `Esc`                                       | Dismiss active overlay or completion popup                                                                  |
| `Ctrl+C`                                    | Quit                                                                                                        |
| `Ctrl+D`                                    | Delete character at cursor, or quit when the input buffer is empty                                          |
