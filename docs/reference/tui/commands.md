---
title: Commands
description: Built-in interactive TUI slash commands and input triggers.
---

Built-in interactive TUI slash commands and input triggers. See [Keybindings] for default shortcuts and custom keymaps.

## Slash Commands

| Command                                                | Description                                                                                                                                       |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/btw <question>`                                      | Ask an ephemeral read-only side question over the current conversation without modifying history                                                  |
| `/clear`                                               | Clear transcript and conversation history                                                                                                         |
| `/clear-screen [N]`                                    | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history                                           |
| `/compact [focus]`                                     | Compact older conversation history into a summary, optionally focusing on specific details (see [Compaction])                                     |
| `/context`                                             | Open an overlay showing the active context window token breakdown by source, compaction headroom, and session prompt-cache hit ratio              |
| `/copy [code [n]]`                                     | Copy the last assistant message or a fenced code block to the system clipboard via OSC 52[^osc52]                                                 |
| `/export [path]`                                       | Export the conversation transcript to a Markdown file (defaults to `ox-export-<session-or-timestamp>.md`)[^export]                                |
| `/fork [turn]`                                         | Fork the active session, optionally up to a zero-based user turn index                                                                            |
| `/help`                                                | Show available slash commands and keybindings                                                                                                     |
| `/palette`                                             | Open searchable command palette                                                                                                                   |
| `/peers`                                               | List active in-process peers and other running `ox` sessions                                                                                      |
| `/permissions [list \| clear [session\|project\|all]]` | List or clear persisted tool permission allowlist rules (see [Permissions])                                                                       |
| `/plugin reload`                                       | Restart and reload all configured plugins without waiting for crash backoff delays (rebuilds tools, hooks, prompt sections, and slash commands)   |
| `/quit`                                                | Exit the TUI (aliases: `/exit`, `/q`)                                                                                                             |
| `/resume [id]`                                         | Open fullscreen searchable session tree to browse, fold, preview sessions and epochs, resume, fork, rename, or delete, or switch directly to `id` |
| `/rewind [--no-prefill]`                               | Open fullscreen transcript rewind mode to browse, rewind, or fork from a previous user turn (prefills composer unless `--no-prefill`)             |
| `/side [topic \| list \| close]`                       | Open or focus the concurrent read-only side-chat pane, fork a titled branch, reopen a child branch, or close the pane                             |

Active plugins register slash commands canonically as `/<plugin>:<name>` (collapsing whitespace to `-` and stripping any leading `/` from the command name, while keeping pre-qualified names containing `:` as declared). When a bare `/<name>` does not collide with a built-in command, a built-in alias, or another plugin's command, the TUI also exposes `/<name>` as a convenience alias (overriding any skill of the same name) in both dispatch and `/` completion. Collisions with built-ins or between plugins disable the bare alias and display a startup warning directing users to `/<plugin>:<name>`. Usage statistics (`/ox-plugin-stats:stats` and its uncontested `/stats [24h|7d|30d|all] [--plain]` alias, default `30d`) are provided by the official [`ox-plugin-stats`][ox-plugin-stats] plugin when installed.

### Command Palette

Open the searchable command palette with `/palette` (or `Ctrl+Shift+P` / `Cmd+Shift+P`) to filter commands and inspect their keybinding hints.

![Command palette filtering commands and keybinding hints](../../assets/tui/command-palette.webp)

### Session Picker

Open the fullscreen searchable session picker with `/resume` to browse a collapsible history tree of saved sessions, nested forks and side chats, and archived pre-compaction epochs across the current folder or all projects. Use `←` / `→` (or click a fold chevron) to expand or collapse branches and compacted epochs, preview earlier epoch transcripts and press `Enter` or `Ctrl+F` (or double-click) to fork and continue from any archived epoch as a new active session, or filter by title, id, model, or path with dimmed ancestor chains preserved during search.

![Fullscreen searchable session picker with split transcript preview](../../assets/tui/resume-picker.webp)

### Transcript Rewind

Open fullscreen transcript rewind mode with `/rewind [--no-prefill]` (or `Esc Esc`) to browse earlier user turns and rewind or fork from any point (see [Rewind Mode] for navigation shortcuts).

![Fullscreen transcript rewind mode selecting an earlier user turn](../../assets/tui/rewind-picker.webp)

## Input Triggers and Local Shell

Trigger prefixes are configurable under `[tui.input.triggers]` in `config.toml` (see [TUI]).

![Inline trigger completion popup showing filtered file candidates](../../assets/tui/trigger-completion.webp)

| Prefix  | Scope      | Behavior                                                                                                                     |
| ------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `/cmd`  | Line-start | Execute a slash command (completion popup shows matching slash commands)                                                     |
| `!cmd`  | Line-start | Execute `sh -c <cmd>` locally in `cwd` (bounded to 64 KiB) and inject output into context when `shell_inject_default = true` |
| `!!cmd` | Line-start | Execute `sh -c <cmd>` locally and invert `shell_inject_default` (local-only by default)                                      |
| `@path` | Inline     | Workspace file completion (skips `.git`, `target`, and `node_modules`)                                                       |
| `$name` | Inline     | Skill completion and submit-time expansion for known `user-invocable` skills (unknown tokens like `$HOME` stay untouched)    |

When `skill` and `command` share the same prefix, line-start completion merges command and skill candidates into one popup (commands win exact name collisions) and displays `[cmd]` / `[skill]` source tags only when candidates come from multiple sources, while mid-prompt completion shows only skill candidates without source tags.

See [Overlays and Completion] for completion popup navigation keys.

[^osc52]: OSC 52 clipboard writes work out of the box in Ghostty, Kitty, WezTerm, Alacritty, and VS Code local terminals, require enabling clipboard write in iTerm2 and `allow-passthrough on` in `tmux`, and are unsupported in Apple Terminal.app.

[^export]: `/export [path]` writes user messages, assistant replies, collapsible `<details>` tool calls, and local shell commands as GitHub Flavored Markdown, skipping thinking blocks, system notices, and rendered help or stats panels. Relative paths resolve against the active working directory, and missing parent directories are created automatically.

[Compaction]: ../core/compaction.md
[Keybindings]: keybindings.md
[Overlays and Completion]: keybindings.md#overlays-and-completion
[ox-plugin-stats]: ../../../plugins/ox-plugin-stats/README.md
[Permissions]: ../core/permissions.md
[Rewind Mode]: keybindings.md#rewind-mode
[TUI]: tui.md#tuiinputtriggers
