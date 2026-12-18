---
title: Commands
description: Built-in interactive TUI slash commands and input triggers.
sidebar:
  order: 2
---

Built-in interactive TUI slash commands and input triggers. See [Keybindings] for default shortcuts and custom keymaps.

## Slash Commands

| Command                                  | Description                                                                                                                                             |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/archive`                               | Archive the current persisted session and start a fresh empty session                                                                                   |
| `/btw <question>`                        | Ask an ephemeral read-only side question over the current conversation without modifying history                                                        |
| `/clear`                                 | Clear transcript and conversation history                                                                                                               |
| `/clear-screen [N]`                      | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history                                                 |
| `/compact [focus]`                       | Compact older conversation history into a summary, optionally focusing on specific details (see [Compaction])                                           |
| `/context`                               | Open an overlay showing the active context window token breakdown by source, compaction headroom, and session prompt-cache hit ratio                    |
| `/copy [code [n]]`                       | Copy the last assistant message or a fenced code block to the system clipboard via OSC 52[^osc52]                                                       |
| `/diff [close \| refresh]`               | Toggle, refresh, or close the right-hand Git diff sidebar (working tree vs `Branch vs main`, auto-refreshes after `write`, `edit`, and `bash`)          |
| `/doctor`                                | Run offline environment, configuration, and plugin diagnostics in a read-only inline inspector overlay (`R` to rerun, `c` to copy)                      |
| `/effort [level]`                        | Select or set the session reasoning effort level (clamped to the active model's supported levels)                                                       |
| `/export [path]`                         | Export the conversation transcript to a Markdown file (defaults to `ox-export-<session-or-timestamp>.md`)[^export]                                      |
| `/fork [turn]`                           | Fork the active session, optionally up to a zero-based user turn index                                                                                  |
| `/help`                                  | Show available slash commands and keybindings                                                                                                           |
| `/mode [auto \| plan \| manual \| yolo]` | Switch session mode directly or open the interactive mode selector showing active hooks and guard rules                                                 |
| `/model [name]`                          | Switch the active model for the current session (or open the filterable model picker) without modifying `config.toml`                                   |
| `/palette`                               | Open searchable command palette                                                                                                                         |
| `/peers`                                 | List active in-process peers and other running `ox` sessions                                                                                            |
| `/plugin [reload]`                       | Open the live inline plugin and child-service status overlay, or pass `reload` to restart and reload all configured plugins in the background           |
| `/quit`                                  | Exit the TUI (aliases: `/exit`, `/q`)                                                                                                                   |
| `/recap`                                 | Generate a read-only session recap card via `host/complete` without modifying conversation history or the prompt cache (see [`[tui.recap]`][tui-recap]) |
| `/resume [id]`                           | Open fullscreen searchable session tree to browse, fold, preview sessions and epochs, resume, fork, rename, or delete, or switch directly to `id`       |
| `/rewind [--no-prefill]`                 | Open fullscreen transcript rewind mode to browse, rewind, or fork from a previous user turn (prefills composer unless `--no-prefill`)                   |
| `/side [topic \| list \| close]`         | Open or focus the concurrent read-only side-chat pane, fork a titled branch, reopen a child branch, or close the pane                                   |
| `/theme [name]`                          | Live-preview and switch built-in or `$XDG_CONFIG_HOME/ox/themes/*.toml` themes for the current session without modifying `config.toml`                  |
| `/unarchive`                             | Restore the current persisted session from archived to active                                                                                           |

### Plugin Commands

Active plugins expose their manifest `commands` entries as TUI slash commands according to these rules:

- **Canonical form**: Each command registers as `/<plugin>:<name>`, collapsing whitespace in the plugin and command names to `-` and stripping any leading `/` from the command name. Entries whose normalized name already contains `:` register as declared.
- **Completion and palette**: `/` completion and `/palette` match plugin commands against both the full `/<plugin>:<name>` and the `<name>` segment after `:` using prefix, substring, and fuzzy matching. Pressing `Enter` while the `/` completion popup is open executes the highlighted command, while `Tab` inserts it into the composer for adding arguments.
- **Dispatch**: Exact matches against built-in commands, built-in aliases, registered skills, and canonical `/<plugin>:<name>` commands resolve first. Otherwise, a bare `/<name>` with no `:` dispatches directly when exactly one plugin command ends in `:<name>`, and reports the sorted matching `/<plugin>:<name>` names when multiple plugins match.

Usage statistics (`/ox-plugin-stats:stats`, or `/stats` when unambiguous) are provided by the official [`ox-plugin-stats`][ox-plugin-stats] plugin when installed.

### Command Palette

Open the searchable command palette with `/palette` (or `Ctrl+Shift+P` / `Cmd+Shift+P`) to filter commands and inspect their keybinding hints.

![Command palette filtering commands and keybinding hints](../../assets/tui/command-palette.webp)

### Session Modes

Run `/mode` (or cycle with `Shift+Tab`) to switch between `auto`, `plan`, `manual`, and `yolo` approval modes and inspect active permission hooks and guard rules inline.

![Inline /mode picker showing session modes, active hooks, and guard rules](../../assets/tui/mode-picker.webp)

### Session Recap

Run `/recap` to generate a read-only session recap card via `host/complete` without modifying conversation history or the prompt cache (see [`[tui.recap]`][tui-recap] for optional idle return recaps).

![Inline /recap session recap card](../../assets/tui/recap-card.webp)

### Side Chat

Run `/side [topic]` (or `Alt+S`) to open a read-only side-chat pane forked from the active conversation without modifying main session history.

![Right-hand /side chat pane forked from the main transcript](../../assets/tui/side-chat.webp)

### Session Picker

Open the fullscreen searchable session picker with `/resume` to browse a collapsible history tree of saved sessions, nested forks and side chats, and archived pre-compaction epochs across the current folder or all projects:

- **Fold branches**: Press `Left` / `Right` (or click a fold chevron) to expand or collapse branches and compacted epochs.
- **Preview and fork epochs**: Inspect earlier epoch transcripts and press `Enter` or `Ctrl+F` (or double-click) to fork and continue from any archived epoch as a new active session.
- **Search**: Filter by title, ID, model, or path while preserving dimmed ancestor chains for matching sessions.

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

When `skill` and `command` share the same prefix, line-start completion merges command and skill candidates into one popup (commands win exact name collisions) and displays `[cmd]` / `[skill]` source tags only when candidates come from multiple sources. Mid-prompt completion shows only skill candidates without source tags.

See [Overlays and Completion] for completion popup navigation keys.

[^osc52]: OSC 52 clipboard writes work out of the box in Ghostty, Kitty, WezTerm, Alacritty, and VS Code local terminals, require enabling clipboard write in iTerm2 and `allow-passthrough on` in `tmux`, and are unsupported in Apple Terminal.app.

[^export]: `/export [path]` writes user messages, assistant replies, collapsible `<details>` tool calls, and local shell commands as GitHub Flavored Markdown, skipping thinking blocks, system notices, and rendered help or stats panels. Relative paths resolve against the active working directory, and missing parent directories are created automatically.

[Compaction]: ../core/compaction.md
[Keybindings]: keybindings.md
[Overlays and Completion]: keybindings.md#overlays-and-completion
[ox-plugin-stats]: ../../../plugins/ox-plugin-stats/README.md
[Rewind Mode]: keybindings.md#rewind-mode
[TUI]: tui.md#tuiinputtriggers
[tui-recap]: tui.md#tuirecap
