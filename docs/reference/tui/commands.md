---
title: Commands
description: Built-in interactive TUI slash commands and input triggers.
sidebar:
  order: 2
---

Built-in interactive TUI slash commands and input triggers. See [Keybindings] for default shortcuts and custom keymaps.

## Slash Commands

### Session & History

| Command                    | Description                                                                                                                                                        |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `/archive`                 | Archive the current persisted session and start a fresh empty session                                                                                              |
| `/clear`                   | Clear the transcript and start a new conversation, keeping the previous saved session available through `/resume`                                                  |
| `/clear-screen [N]`        | Redraw the terminal and hide earlier turns, keeping the most recent `N` turns (default `2`) and history                                                            |
| `/detach`                  | Detach cleanly from a daemon-hosted session while leaving the session and active turns running in `ox daemon`                                                      |
| `/export [path]`           | Export the conversation transcript to a Markdown file (defaults to `ox-export-<session-or-timestamp>.md`)[^export]                                                 |
| `/fork [turn]`             | [Fork][Sessions] the active session, optionally up to a 1-based user turn number                                                                                   |
| `/history [clear [--all]]` | Open reverse history search (<kbd>Tab</kbd> toggles current project / all projects), or clear history for the current project or all projects                      |
| `/quit`                    | Exit the TUI (aliases: `/exit`, `/q`)                                                                                                                              |
| `/recap`                   | Generate a read-only session recap card without modifying history or invalidating the prompt cache (see [`[tui.recap]`][tui-recap])                                |
| `/resume [id]`             | Open searchable session tree in its configured dock pane to browse, fold, preview sessions and epochs, resume, fork, rename, or delete, or switch directly to `id` |
| `/rewind [--no-prefill]`   | Open fullscreen transcript rewind mode to browse, rewind chat or restore pre-edit file snapshots, or fork from a previous user turn                                |
| `/unarchive`               | Restore the current persisted session from archived to active                                                                                                      |

### Context & Model

| Command                                       | Description                                                                                                                                                                                                 |
| --------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/compact [focus]`                            | Compact older conversation history into a summary, optionally focusing on specific details (see [Compaction])                                                                                               |
| `/concurrency [N \| unlimited]`               | Show or set the session maximum number of parallel-safe tool calls run concurrently (applies to the next parallel wave without modifying `config.toml`)                                                     |
| `/context`                                    | Open an overlay showing the active context window token breakdown by source, compaction headroom, and session prompt-cache hit ratio                                                                        |
| `/effort [level]`                             | Select or set the session [reasoning effort][Models] level (clamped to the active model's supported levels)                                                                                                 |
| `/login [provider] [--device] [--no-browser]` | Authenticate a configured `auth_plugin` provider interactively in standalone and daemon modes (surfaces `auth/challenge` notices, cancels on <kbd>Esc</kbd>, and takes effect immediately on the next turn) |
| `/model [name]`                               | Switch the active model for the current session (or open the filterable model picker) without modifying `config.toml`                                                                                       |
| `/profile [name \| none]`                     | Switch the active [profile][profiles] or clear back to base configuration in standalone sessions (warns on prompt-prefix cache invalidation when history is non-empty)                                      |

### Modes & Inspection

| Command                                  | Description                                                                                                                                                                          |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `/doctor`                                | Run offline environment, configuration, and plugin diagnostics in a read-only inline inspector overlay (see [`ox doctor`][cli-doctor])                                               |
| `/help [query]`                          | Open the searchable inline help overlay covering slash commands, skills, and keybindings (optionally prefilled with `query`, or press <kbd>?</kbd> on empty input or non-text panes) |
| `/mode [auto \| plan \| manual \| yolo]` | Switch [session mode][Permissions] directly or open the interactive mode selector with Auto-mode classifier status (use `/doctor` for hooks and guard rules)                         |
| `/palette`                               | Open searchable command palette                                                                                                                                                      |
| `/peers`                                 | Open an inline info overlay listing active in-process [peers][Subagents] and other running `ox` sessions                                                                             |
| `/plugin [reload]`                       | Open the [plugin][Official Plugins] and child-service status overlay, or reread plugin settings and command hooks and restart plugins with `reload`                                  |

### Workspace & UI

| Command                                                                                   | Description                                                                                                                                             |
| ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/btw <question>`                                                                         | Ask an ephemeral read-only side question over the current conversation without modifying history                                                        |
| `/copy [code [n]]`                                                                        | Copy the last assistant message or a fenced code block to the system clipboard via OSC 52 and best-effort local OS write[^osc52]                        |
| `/diff [close \| refresh]`                                                                | Toggle, refresh, or close the Git diff dock pane (working tree vs `Branch vs main`, auto-refreshes after `write`, `edit`, and `bash`)                   |
| `/layout [reset \| dock <pane> <slot> \| toggle <slot \| pane> \| size <slot> <percent>]` | Inspect dock slots, reset to `config.toml` defaults, dock or toggle a pane or slot, or resize a slot to a percentage (see [`[tui.layout]`][tui-layout]) |
| `/mouse [on \| off \| toggle]`                                                            | Toggle or set terminal [mouse capture][mouse] for the current session without modifying `config.toml`, restoring native text selection when off         |
| `/side [topic \| list \| close]`                                                          | Open or focus the concurrent read-only side-chat pane, fork a titled branch, reopen a child branch, or close the pane                                   |
| `/theme [name]`                                                                           | Preview and switch [themes] for the current session without modifying `config.toml`                                                                     |

### Plugin Commands

Active plugins expose their manifest `commands` entries as TUI slash commands according to these rules:

- **Canonical form**: Each command registers as `/<plugin>:<name>`, collapsing whitespace in the plugin and command names to `-` and stripping any leading `/` from the command name. Entries whose normalized name already contains `:` register as declared.
- **Completion and palette**: `/` completion and `/palette` match plugin commands against both the full `/<plugin>:<name>` and the `<name>` segment after `:` using prefix, substring, and fuzzy matching. Pressing <kbd>Enter</kbd> while the `/` completion popup is open executes the highlighted command, while <kbd>Tab</kbd> inserts it into the composer for adding arguments.
- **Dispatch**: Exact matches against built-in commands, built-in aliases, and canonical `/<plugin>:<name>` commands (including `user-invocable` skills exposed by `ox-plugin-skills`) resolve first, except `/palette` (and <kbd>Ctrl+Shift+P</kbd> / <kbd>Cmd+Shift+P</kbd>), which checks for a unique plugin command ending in `:palette` first and falls back to the built-in command palette on absence, ambiguity, error, or timeout. Otherwise, a bare `/<name>` with no `:` dispatches directly when exactly one plugin command ends in `:<name>`, and reports the sorted matching `/<plugin>:<name>` names when multiple plugins match.
- **Output presentation**: Plugin commands returning a [structured view][Plugin UI] open in the `PluginView` dock pane (expanding to the full frame when terminal height cannot fit the bottom dock), while Markdown outputs open in a scrollable inline info overlay titled `/<plugin>:<name>` without modifying the transcript.

Usage statistics (`/ox-plugin-stats:stats`, or `/stats` when unambiguous) are provided by the official [`ox-plugin-stats`][ox-plugin-stats] plugin when installed.

### Command Palette

Open the searchable command palette with `/palette` (or <kbd>Ctrl+Shift+P</kbd> / <kbd>Cmd+Shift+P</kbd>) to filter commands and inspect their keybinding hints.

![Command palette filtering commands and keybinding hints](../../assets/tui/command-palette.webp)

### Session Modes

Run `/mode` (or cycle with <kbd>Shift+Tab</kbd>) to switch between `auto`, `plan`, `manual`, and `yolo` approval modes and check Auto-mode permission classifier status. Run `/doctor` to inspect active hooks and guard rules.

![Inline /mode picker showing session modes and Auto classifier status](../../assets/tui/mode-picker.webp)

### Session Recap

Run `/recap` to generate a read-only session recap card without modifying history or invalidating the prompt cache (see [`[tui.recap]`][tui-recap] for optional idle return recaps).

![Inline /recap session recap card](../../assets/tui/recap-card.webp)

### Side Chat

Run `/side [topic]` (or <kbd>Alt+S</kbd>) to open a read-only side-chat pane forked from the active conversation without modifying main session history.

![Right-hand /side chat pane forked from the main transcript](../../assets/tui/side-chat.webp)

### Session Picker

Open the searchable session picker in its configured dock pane (expanding to the full frame when terminal height cannot fit the bottom dock) with `/resume`. See [Session Picker][keybindings-session-picker] for navigation, folding, fork, rename, archive, and delete shortcuts.

- **Tree view**: Browse saved sessions, nested forks and side chats, and archived pre-compaction epochs across the current folder or all projects.
- **Live daemon sessions**: In daemon mode, `/resume` also fetches live hosted sessions from `ox daemon` (including ephemeral sessions not yet in SQLite) with live running, permission, and active badges.

![Docked searchable session picker beside the primary canvas](../../assets/tui/resume-picker.webp)

### Transcript Rewind

Open fullscreen transcript rewind mode with `/rewind [--no-prefill]` (or <kbd>Esc</kbd> <kbd>Esc</kbd>) to browse earlier user turns and rewind or fork from any point. See [Rewind Mode] for navigation shortcuts and [Sessions][sessions-rewind] for snapshot, drift, and rewind semantics.

- **File badges**: Turns that modified files via `edit` or `write` display a `[N files]` badge, and the footer shows the cumulative file count to restore for the selected turn.
- **Restore modes**: Confirming a turn with recorded file snapshots opens a picker to choose between `Rewind chat + restore files`, `Rewind chat only`, and `Restore files only`, prompting to skip or force-restore if external drift is detected.

![Fullscreen transcript rewind mode selecting an earlier user turn](../../assets/tui/rewind-picker.webp)

## Input Triggers and Local Shell

Trigger prefixes are configurable under `[tui.input.triggers]` in `config.toml` (see [TUI]).

![Inline trigger completion popup showing filtered file candidates](../../assets/tui/trigger-completion.webp)

| Prefix  | Scope      | Behavior                                                                                                                            |
| ------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `/cmd`  | Line-start | Execute a slash command (completion popup shows matching slash commands)                                                            |
| `!cmd`  | Line-start | Execute `sh -c <cmd>` locally in `cwd` (bounded to 64 KiB) and inject output into context when `shell_inject_default = true`        |
| `!!cmd` | Line-start | Execute `sh -c <cmd>` locally and invert `shell_inject_default` (local-only by default)                                             |
| `@path` | Inline     | Workspace file completion (skips `.git`, `target`, and `node_modules`)                                                              |
| `$name` | Inline     | [Skill][Skills] completion and submit-time expansion for known `user-invocable` skills (unknown tokens like `$HOME` stay untouched) |

Trigger scope follows each `[tui.input.triggers]` key: `command` and local `shell` triggers apply only at line start, while inline `file` and `skill` triggers activate at the start of input or after whitespace, CJK and other wide characters, or boundary punctuation. Inline triggers are suppressed when the input starts with the local shell trigger.

When `skill` and `command` share the same prefix, line-start completion merges command and skill candidates into one popup (commands win exact name collisions) and displays `[cmd]` / `[skill]` source tags only when candidates come from multiple sources. Mid-prompt completion shows only skill candidates without source tags.

See [Overlays and Completion] for completion popup navigation keys.

[^osc52]: OSC 52 clipboard writes work out of the box in Ghostty, Kitty, WezTerm, Alacritty, and VS Code local terminals, require enabling clipboard write in iTerm2 and `allow-passthrough on` in `tmux`, and are unsupported in Apple Terminal.app. Outside SSH sessions, `ox` also performs a best-effort local OS clipboard write using the platform clipboard utility so local terminals and multiplexers without OSC 52 passthrough still copy cleanly.

[^export]: `/export [path]` writes user messages, assistant replies, collapsible `<details>` tool calls, and local shell commands as GitHub Flavored Markdown, skipping thinking blocks, system notices, and session recap cards. Relative paths resolve against the active working directory, and missing parent directories are created automatically.

[cli-doctor]: ../core/cli.md#ox-doctor
[Compaction]: ../core/compaction.md
[Keybindings]: keybindings.md
[keybindings-session-picker]: keybindings.md#session-picker
[Models]: ../core/models.md#reasoning-effort-clamping
[mouse]: keybindings.md#mouse
[Official Plugins]: ../plugins/index.md
[Overlays and Completion]: keybindings.md#overlays-and-completion
[ox-plugin-stats]: ../../../plugins/ox-plugin-stats/README.md
[Permissions]: ../core/permissions.md#session-modes
[Plugin UI]: ../plugins/ui.md#plugin-view-shell
[profiles]: ../core/configuration.md#profiles
[Rewind Mode]: keybindings.md#rewind-mode
[Sessions]: ../core/sessions.md
[sessions-rewind]: ../core/sessions.md#rewind-semantics
[Skills]: ../extensions/skills.md
[Subagents]: ../extensions/subagents.md
[themes]: themes.md#selecting-a-theme
[TUI]: tui.md#tuiinputtriggers
[tui-layout]: tui.md#tuilayout
[tui-recap]: tui.md#tuirecap
