---
title: Commands
description: Built-in interactive TUI slash commands and input triggers.
---

Built-in interactive TUI slash commands and input triggers. See [Keybindings](keybindings.md) for default shortcuts and custom keymaps.

## Slash Commands

| Command                          | Aliases       | Description                                                                                                                           |
| -------------------------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `/clear`                         | None          | Clear transcript and conversation history                                                                                             |
| `/clear-screen [N]`              | None          | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history                               |
| `/compact [focus]`               | None          | Compact older conversation history into a summary, optionally focusing on specific details (see [Compaction](../core/compaction.md))  |
| `/copy [code [n]]`               | None          | Copy the last assistant message or a fenced code block to the system clipboard via OSC 52[^osc52]                                     |
| `/export [path]`                 | None          | Export the conversation transcript to a Markdown file (defaults to `ox-export-<session-or-timestamp>.md`)[^export]                    |
| `/fork [turn]`                   | None          | Fork the active session, optionally up to a zero-based user turn index                                                                |
| `/help`                          | None          | Show available slash commands and keybindings                                                                                         |
| `/palette`                       | None          | Open searchable command palette                                                                                                       |
| `/quit`                          | `/exit`, `/q` | Exit the TUI                                                                                                                          |
| `/resume [id]`                   | None          | Open fullscreen searchable session picker to browse, preview, resume, fork, rename, or delete sessions, or switch directly to `id`    |
| `/rewind [--no-prefill]`         | None          | Open fullscreen transcript rewind mode to browse, rewind, or fork from a previous user turn (prefills composer unless `--no-prefill`) |
| `/stats [day\|week\|month\|all]` | None          | Show token usage statistics for the selected period (default `all`, overridable by plugins)                                           |

Active plugins can register additional slash commands and override `/stats` (other core built-ins cannot be shadowed). When a plugin advertises `stats`, `/stats` dispatches asynchronously to that plugin via `command/invoke`, falling back to the built-in summary when no plugin provides `stats`.

### Command Palette

Open the searchable command palette with `/palette` (or `Ctrl+Shift+P` / `Cmd+Shift+P`) to filter commands and inspect their keybinding hints.

![Command palette filtering commands and keybinding hints](../../assets/tui/command-palette.webp)

### Session Picker

Open the fullscreen searchable session picker with `/resume` to browse, filter, preview, resume, fork, rename, or delete saved sessions across the current folder or all projects.

![Fullscreen searchable session picker with split transcript preview](../../assets/tui/resume-picker.webp)

### Transcript Rewind

Open fullscreen transcript rewind mode with `/rewind [--no-prefill]` (or `Esc Esc`) to browse earlier user turns and rewind or fork from any point (see [Rewind Mode](keybindings.md#rewind-mode) for navigation shortcuts).

![Fullscreen transcript rewind mode selecting an earlier user turn](../../assets/tui/rewind-picker.webp)

## Input Triggers and Local Shell

Trigger prefixes are configurable under `[tui.input.triggers]` in `config.toml` (see [TUI](tui.md#tuiinputtriggers)).

![Inline trigger completion popup showing filtered file candidates](../../assets/tui/trigger-completion.webp)

| Prefix  | Scope      | Behavior                                                                                                                     |
| ------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `/cmd`  | Line-start | Execute a slash command (completion popup shows `[cmd]` candidates)                                                          |
| `!cmd`  | Line-start | Execute `sh -c <cmd>` locally in `cwd` (bounded to 64 KiB) and inject output into context when `shell_inject_default = true` |
| `!!cmd` | Line-start | Execute `sh -c <cmd>` locally and invert `shell_inject_default` (local-only by default)                                      |
| `@path` | Inline     | Workspace file completion (skips `.git`, `target`, and `node_modules`)                                                       |
| `$name` | Inline     | Skill completion and submit-time expansion for known `user_invocable` skills (unknown tokens like `$HOME` stay untouched)    |

When `skill` and `command` share the same prefix (for example `skill = "/"` alongside `command = "/"`), line-start completion merges `[cmd]` and `[skill]` candidates into one popup (commands win exact name collisions), while mid-prompt completion shows only `[skill]` candidates.

See [Overlays and Completion](keybindings.md#overlays-and-completion) for completion popup navigation keys.

[^osc52]: OSC 52 clipboard writes work out of the box in Ghostty, Kitty, WezTerm, Alacritty, and VS Code local terminals, require enabling clipboard write in iTerm2 and `allow-passthrough on` in `tmux`, and are unsupported in Apple Terminal.app.

[^export]: `/export [path]` writes user messages, assistant replies, collapsible `<details>` tool calls, and local shell commands as GitHub Flavored Markdown, skipping thinking blocks, system notices, and rendered help or stats panels. Relative paths resolve against the active working directory, and missing parent directories are created automatically.
