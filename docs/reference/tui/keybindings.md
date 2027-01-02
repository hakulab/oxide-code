---
title: Keybindings
description: Default keyboard shortcuts for the interactive TUI and custom keybindings overrides.
sidebar:
  order: 3
---

Default keyboard shortcuts for the interactive TUI, inline overlays, fullscreen modes, and `[keybindings]` overrides in `config.toml`. See [Commands] for slash commands and input triggers.

## Essential Shortcuts

| Key                                                   | Action                                                                      |
| ----------------------------------------------------- | --------------------------------------------------------------------------- |
| <kbd>Ctrl+Shift+P</kbd>, <kbd>Cmd+Shift+P</kbd>       | Open the searchable command palette                                         |
| <kbd>?</kbd>                                          | Open the searchable help overlay (when input is empty or on non-text panes) |
| <kbd>Alt+M</kbd>                                      | Open the filterable model picker                                            |
| <kbd>Alt+T</kbd>                                      | Cycle reasoning effort for the active model                                 |
| <kbd>Shift+Tab</kbd>                                  | Cycle the active [session mode][Permissions]                                |
| <kbd>Shift+Enter</kbd>, <kbd>Ctrl+J</kbd>             | Insert a newline in the composer                                            |
| <kbd>Ctrl+Enter</kbd>, <kbd>Alt+Enter</kbd>           | Interrupt the active turn and inject [steering][Steering]                   |
| <kbd>Ctrl+O</kbd>                                     | Expand or collapse all thinking blocks and tool output                      |
| <kbd>Alt+A</kbd>, <kbd>Ctrl+X</kbd> <kbd>Ctrl+A</kbd> | Toggle the `Agents` dock pane                                               |
| <kbd>Alt+[</kbd>, <kbd>Alt+]</kbd>                    | Cycle focus across visible dock panes and primary canvas                    |
| <kbd>Alt+S</kbd>                                      | Toggle the concurrent side-chat pane                                        |
| <kbd>Ctrl+X</kbd> <kbd>Ctrl+D</kbd>                   | Toggle the Git diff dock pane                                               |
| <kbd>Esc</kbd> <kbd>Esc</kbd>                         | Open fullscreen transcript rewind mode                                      |
| <kbd>Ctrl+C</kbd>                                     | Dismiss overlay, clear input, or interrupt the active turn                  |

## Global and Session

| Key                                                        | Action Name            | Description                                                                                                                                                                                                                    |
| ---------------------------------------------------------- | ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| <kbd>Shift+Up</kbd>                                        | `scroll-up`            | Scroll transcript up by 1 line                                                                                                                                                                                                 |
| <kbd>Shift+Down</kbd>                                      | `scroll-down`          | Scroll transcript down by 1 line                                                                                                                                                                                               |
| <kbd>PageUp</kbd>                                          | `page-up`              | Scroll transcript up by one page                                                                                                                                                                                               |
| <kbd>PageDown</kbd>                                        | `page-down`            | Scroll transcript down by one page                                                                                                                                                                                             |
| <kbd>Ctrl+Shift+P</kbd>, <kbd>Cmd+Shift+P</kbd>            | `open-palette`         | Open searchable command palette                                                                                                                                                                                                |
| <kbd>?</kbd>                                               | _(contextual)_         | Open the searchable inline help overlay when composer, side-chat, or session-picker input is empty, or when a non-text pane is focused                                                                                         |
| <kbd>Ctrl+G</kbd>, <kbd>Ctrl+X</kbd> <kbd>Ctrl+E</kbd>     | `open-editor`          | Open the current input buffer in `$VISUAL` / `$EDITOR` (default `vi`)                                                                                                                                                          |
| <kbd>Esc</kbd> <kbd>Esc</kbd>                              | `open-rewind`          | Open fullscreen transcript rewind mode                                                                                                                                                                                         |
| <kbd>Ctrl+L</kbd>                                          | `clear-screen`         | Redraw the terminal and hide earlier turns while keeping recent turns and history                                                                                                                                              |
| <kbd>Ctrl+O</kbd>                                          | `toggle-expand`        | Expand or collapse all thinking blocks, tool details, shell output, and compaction cards, resetting per-entry click overrides                                                                                                  |
| <kbd>Ctrl+Shift+O</kbd>, <kbd>Alt+O</kbd>                  | `toggle-focus`         | Toggle focus transcript view, collapsing contiguous completed tool calls and thinking blocks into clickable summary rows                                                                                                       |
| <kbd>Alt+A</kbd>, <kbd>Ctrl+X</kbd> <kbd>Ctrl+A</kbd>      | `toggle-agents-pane`   | Toggle the `Agents` dock pane listing active subagents and background tasks                                                                                                                                                    |
| <kbd>Alt+[</kbd>, <kbd>Ctrl+X</kbd> <kbd>[</kbd>           | `focus-prev-pane`      | Move focus to the previous visible dock pane or the primary canvas                                                                                                                                                             |
| <kbd>Alt+]</kbd>, <kbd>Ctrl+X</kbd> <kbd>]</kbd>           | `focus-next-pane`      | Move focus to the next visible dock pane or the primary canvas                                                                                                                                                                 |
| <kbd>Alt+Shift+Left</kbd>, <kbd>Ctrl+X</kbd> <kbd><</kbd>  | `resize-dock-shrink`   | Shrink the focused dock pane (or preferred open dock) by one step                                                                                                                                                              |
| <kbd>Alt+Shift+Right</kbd>, <kbd>Ctrl+X</kbd> <kbd>></kbd> | `resize-dock-grow`     | Grow the focused dock pane (or preferred open dock) by one step                                                                                                                                                                |
| <kbd>Alt+S</kbd>                                           | `toggle-side-chat`     | Open the concurrent side-chat pane or switch focus between it and main                                                                                                                                                         |
| <kbd>Ctrl+X</kbd> <kbd>Ctrl+D</kbd>                        | `toggle-diff-pane`     | Toggle the Git diff dock pane                                                                                                                                                                                                  |
| _(unbound)_                                                | `toggle-mouse-capture` | Toggle terminal mouse capture for native text selection (also via `/mouse`, palette, or `[keybindings]`)                                                                                                                       |
| <kbd>Alt+M</kbd>                                           | `select-model`         | Open the filterable model picker for the current session                                                                                                                                                                       |
| <kbd>Alt+T</kbd>                                           | `cycle-effort`         | Cycle the active model's supported reasoning effort levels for the current session                                                                                                                                             |
| <kbd>Shift+Tab</kbd>                                       | `cycle-session-mode`   | Cycle the active [session mode][Permissions] (`Manual → Plan → YOLO → Manual`, or `Auto → Plan → Manual → YOLO → Auto` with a classifier)                                                                                      |
| <kbd>Ctrl+B</kbd> <kbd>Ctrl+B</kbd>                        | `detach-task`          | Move a running foreground `bash` command or [subagent][Subagents] to the background (press twice within 2s, or rebind under `[keybindings]`)                                                                                   |
| <kbd>Esc</kbd>                                             | `dismiss-overlay`      | Dismiss overlay, popup, inline ghost text, or hint, return empty focused subagent composer to `Root`, promote queued steering when busy and empty, or return focus to main (hiding narrow drawer without cancelling side chat) |
| <kbd>Ctrl+Z</kbd>                                          | `suspend`              | Suspend the TUI to the background (`SIGTSTP`)                                                                                                                                                                                  |
| <kbd>Ctrl+C</kbd>                                          | `interrupt`            | Dismiss overlay or popup, cancel focused side-chat stream, clear input, cancel focused subagent (empty composer), hide pane, or interrupt main turn / double-press exit                                                        |
| <kbd>Ctrl+D</kbd>                                          | `delete-or-eof`        | Delete character or inline token at cursor, or double-press within 2s when idle and empty to exit (warns on unfinished work)                                                                                                   |
| _(unbound)_                                                | `quit`                 | Exit the TUI, prompting when unfinished work is active (also via `/quit`, palette, or `[keybindings]`)                                                                                                                         |

## Composer

Cursor movement, word navigation, word kills, <kbd>Backspace</kbd>, and <kbd>Delete</kbd> treat inline attachment tokens, including large pasted text attachments, as atomic units. See [Inline Attachments and Large Pastes][tui-inline-tokens].

### Cursor Movement

| Key                                                     | Action Name         | Description                                  |
| ------------------------------------------------------- | ------------------- | -------------------------------------------- |
| <kbd>Left</kbd>                                         | `move-cursor-left`  | Move cursor left by one character            |
| <kbd>Right</kbd>                                        | `move-cursor-right` | Move cursor right by one character           |
| <kbd>Ctrl+Left</kbd>, <kbd>Alt+Left</kbd>               | `move-word-left`    | Move cursor left by one word                 |
| <kbd>Ctrl+Right</kbd>, <kbd>Alt+Right</kbd>             | `move-word-right`   | Move cursor right by one word                |
| <kbd>Home</kbd>, <kbd>Ctrl+A</kbd>, <kbd>Cmd+Left</kbd> | `move-line-start`   | Move cursor to the start of the current line |
| <kbd>End</kbd>, <kbd>Ctrl+E</kbd>, <kbd>Cmd+Right</kbd> | `move-line-end`     | Move cursor to the end of the current line   |
| <kbd>Ctrl+Home</kbd>, <kbd>Cmd+Up</kbd>                 | `move-cursor-home`  | Move cursor to the start of the input buffer |
| <kbd>Ctrl+End</kbd>, <kbd>Cmd+Down</kbd>                | `move-cursor-end`   | Move cursor to the end of the input buffer   |

### Editing, Undo, and Clipboard

| Key                                                                            | Action Name          | Description                                        |
| ------------------------------------------------------------------------------ | -------------------- | -------------------------------------------------- |
| <kbd>Backspace</kbd>                                                           | `backspace`          | Delete character before the cursor                 |
| <kbd>Delete</kbd>                                                              | `delete`             | Delete character at the cursor                     |
| <kbd>Ctrl+Backspace</kbd>, <kbd>Ctrl+W</kbd>, <kbd>Alt+Backspace</kbd>         | `kill-word-left`     | Kill the word before the cursor                    |
| <kbd>Ctrl+Delete</kbd>, <kbd>Alt+Delete</kbd>                                  | `kill-word-right`    | Kill the word after the cursor                     |
| <kbd>Ctrl+U</kbd>, <kbd>Cmd+Backspace</kbd>                                    | `kill-to-line-start` | Kill text to the start of the current line         |
| <kbd>Ctrl+K</kbd>                                                              | `kill-to-line-end`   | Kill text to the end of the current line           |
| <kbd>Alt+U</kbd>                                                               | `clear-input`        | Clear the entire input buffer                      |
| <kbd>Ctrl+Y</kbd>                                                              | `yank`               | Yank the most recently killed text at the cursor   |
| <kbd>Ctrl+_</kbd>, <kbd>Ctrl+Shift+-</kbd>, <kbd>Alt+Z</kbd>, <kbd>Cmd+Z</kbd> | `undo`               | Undo last input edit                               |
| <kbd>Alt+Shift+Z</kbd>, <kbd>Cmd+Shift+Z</kbd>                                 | `redo`               | Redo last undone input edit                        |
| <kbd>Shift+Insert</kbd>, <kbd>Ctrl+V</kbd>, <kbd>Alt+V</kbd>                   | `paste-clipboard`    | Paste an image or text from the local OS clipboard |

### History and Submission

| Key                                         | Action Name       | Description                                                                                                                                                          |
| ------------------------------------------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>, <kbd>Ctrl+P</kbd>            | `history-prev`    | Recall the latest queued steering message when the composer is empty, move up a line in multi-line input, or navigate to the previous prompt in persistent history   |
| <kbd>Down</kbd>, <kbd>Ctrl+N</kbd>          | `history-next`    | Move down a line in multi-line input, navigate to the next prompt in persistent history, or focus the background task strip when on the last line with tasks present |
| <kbd>Ctrl+R</kbd>                           | `reverse-search`  | Open interactive reverse search over persistent prompt history (<kbd>Tab</kbd> toggles current project / all projects)                                               |
| <kbd>Tab</kbd>, <kbd>Right</kbd>            | _(contextual)_    | Accept the highlighted completion popup candidate (<kbd>Tab</kbd>) when a popup is open, or accept inline ghost text when at the end of input with no popup open     |
| <kbd>Enter</kbd>                            | `submit`          | Submit prompt or slash command (or queue steering when the agent is busy)                                                                                            |
| <kbd>Ctrl+Enter</kbd>, <kbd>Alt+Enter</kbd> | `steer-interrupt` | Interrupt the active turn and inject the current input as [steering][Steering], or promote queued user messages immediately when the composer is empty               |
| <kbd>Shift+Enter</kbd>, <kbd>Ctrl+J</kbd>   | `insert-newline`  | Insert a literal newline in the input buffer                                                                                                                         |

## Overlays and Completion

Inline overlays and trigger completion popups handle their own navigation keys while open and dismiss on <kbd>Esc</kbd> (or <kbd>q</kbd> in read-only and non-filterable overlays). The command palette, help overlay, selection list, and text input overlays also support standard readline editing chords:

- **Cursor movement**: <kbd>Ctrl+A</kbd>, <kbd>Ctrl+E</kbd>, <kbd>Ctrl+B</kbd>, <kbd>Ctrl+F</kbd>, <kbd>Alt+B</kbd>, <kbd>Alt+F</kbd>, <kbd>Ctrl+Left</kbd>, <kbd>Ctrl+Right</kbd>.
- **Character and word deletion**: <kbd>Ctrl+H</kbd>, <kbd>Ctrl+D</kbd>, <kbd>Ctrl+W</kbd>, <kbd>Alt+Backspace</kbd>, <kbd>Ctrl+Backspace</kbd>, <kbd>Alt+D</kbd>, <kbd>Ctrl+Delete</kbd>.
- **Line kill**: <kbd>Ctrl+U</kbd>, <kbd>Ctrl+K</kbd>.

### Completion Popup

Overflowing completion lists scroll with a top-border position indicator.

| Key              | Description                                                                |
| ---------------- | -------------------------------------------------------------------------- |
| <kbd>Up</kbd>    | Select the previous candidate                                              |
| <kbd>Down</kbd>  | Select the next candidate                                                  |
| <kbd>Tab</kbd>   | Insert the highlighted candidate into the composer                         |
| <kbd>Enter</kbd> | Insert the highlighted candidate, or execute the highlighted slash command |
| <kbd>Esc</kbd>   | Dismiss the completion popup                                               |

### Command Palette

| Key                                | Description                                                                               |
| ---------------------------------- | ----------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>, <kbd>Ctrl+P</kbd>   | Move to the previous entry                                                                |
| <kbd>Down</kbd>, <kbd>Ctrl+N</kbd> | Move to the next entry                                                                    |
| <kbd>Enter</kbd>                   | Execute the selected command, or prefill the composer for commands that require arguments |
| _(typing)_                         | Filter entries by name, description, or shortcut                                          |
| <kbd>Esc</kbd>                     | Dismiss the command palette                                                               |

### Help Overlay (`/help`)

Opened with `/help [query]`, or by pressing <kbd>?</kbd> on an empty composer, side-chat, or session-picker search input, or while the task strip, agents pane, diff pane, or a plugin view is focused. Lists slash commands, skills (including non-user-invocable skills with activation metadata), and keybindings with a wrapped detail pane for the highlighted entry and bottom-border hints and position counter.

| Key                                | Description                                                                                                                    |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| <kbd>Up</kbd>, <kbd>Ctrl+P</kbd>   | Move to the previous matching entry                                                                                            |
| <kbd>Down</kbd>, <kbd>Ctrl+N</kbd> | Move to the next matching entry                                                                                                |
| <kbd>Enter</kbd>                   | Run immediate no-arg commands, or prefill the composer for commands with arguments, queued commands, and user-invocable skills |
| _(typing)_                         | Filter entries by name, alias, source or kind keyword (`skill`, `plugin`, `keybinding`), shortcut, usage, or description       |
| <kbd>Esc</kbd>                     | Dismiss the help overlay                                                                                                       |

### Selection List

| Key                                                               | Description                                                                                 |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>, <kbd>Ctrl+P</kbd>, <kbd>k</kbd> (non-filterable)   | Move to the previous match                                                                  |
| <kbd>Down</kbd>, <kbd>Ctrl+N</kbd>, <kbd>j</kbd> (non-filterable) | Move to the next match                                                                      |
| <kbd>Ctrl+R</kbd>                                                 | Cycle through matches                                                                       |
| <kbd>Tab</kbd>                                                    | Toggle current project vs all projects in reverse prompt history search                     |
| <kbd>Enter</kbd>                                                  | Confirm the highlighted selection                                                           |
| _(typing)_                                                        | Filter items by substring (filterable selection lists)                                      |
| <kbd>Esc</kbd>, <kbd>q</kbd> (non-filterable)                     | Dismiss the selection list (<kbd>q</kbd> applies to non-filterable pickers such as `/mode`) |

### Confirmation

| Key                                                                     | Description                                                               |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| <kbd>Left</kbd>, <kbd>Right</kbd>, <kbd>Tab</kbd>, <kbd>Shift+Tab</kbd> | Move between decision buttons                                             |
| <kbd>Up</kbd>, <kbd>Down</kbd>                                          | Scroll the message when it overflows, or move between buttons if it fits  |
| <kbd>PageUp</kbd>, <kbd>PageDown</kbd>                                  | Scroll the message by one page when it overflows                          |
| <kbd>y</kbd>                                                            | Answer Yes or Allow once immediately                                      |
| <kbd>a</kbd>                                                            | Allow in this session immediately on permission prompts with session rule |
| <kbd>n</kbd>                                                            | Answer No or Deny immediately                                             |
| <kbd>d</kbd>                                                            | Deny in this session immediately on permission prompts with session rule  |
| <kbd>Enter</kbd>                                                        | Confirm the highlighted choice                                            |
| <kbd>Esc</kbd>                                                          | Dismiss the confirmation (defaults to No or Deny)                         |

When a permission prompt opens while you are actively typing in the composer, side chat, or fullscreen text inputs, overlay keys are briefly guarded (`keys guarded` in the title) until typing pauses for 500ms. <kbd>Ctrl+C</kbd> and mouse interactions remain immediate.

### Text Input

| Key              | Description            |
| ---------------- | ---------------------- |
| _(typing)_       | Edit single-line text  |
| <kbd>Enter</kbd> | Submit the input       |
| <kbd>Esc</kbd>   | Dismiss the text input |

### Inspector Overlay (`/plugin` and `/doctor`)

| Key                                | Description                                                                                    |
| ---------------------------------- | ---------------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>, <kbd>k</kbd>        | Move selection up by 1 row                                                                     |
| <kbd>Down</kbd>, <kbd>j</kbd>      | Move selection down by 1 row                                                                   |
| <kbd>PageUp</kbd>                  | Scroll up by one page                                                                          |
| <kbd>PageDown</kbd>                | Scroll down by one page                                                                        |
| <kbd>Enter</kbd>, <kbd>Space</kbd> | Toggle expand or collapse on the selected row                                                  |
| <kbd>Right</kbd>, <kbd>l</kbd>     | Expand the selected row                                                                        |
| <kbd>Left</kbd>, <kbd>h</kbd>      | Collapse the selected row, or jump to its parent                                               |
| <kbd>r</kbd>                       | Restart the selected plugin or service when idle (`/plugin`)                                   |
| <kbd>R</kbd>                       | Reload all configured plugins when idle (`/plugin`) or rerun all diagnostic checks (`/doctor`) |
| <kbd>c</kbd>, <kbd>y</kbd>         | Copy the selected item's details to the clipboard                                              |
| <kbd>Esc</kbd>, <kbd>q</kbd>       | Close the inspector overlay                                                                    |

## Background Task Strip

When background subagents, teammates, or plugin tasks are active, a task strip renders below the composer (configured under [`[tui.tasks]`][tui-tasks]). Press <kbd>Down</kbd> from the bottom line of the composer to focus the first row.

| Key                          | Description                                                                                                             |
| ---------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>                | Move to the previous background task row (or return to composer on the first row)                                       |
| <kbd>Down</kbd>              | Move to the next background task row                                                                                    |
| <kbd>Right</kbd>             | Expand the selected collapsed finished-tasks summary row                                                                |
| <kbd>Left</kbd>              | Collapse the expanded finished-tasks summary row (from the summary row or an expanded finished task)                    |
| <kbd>Enter</kbd>             | Focus a subagent in place, open the fullscreen live preview for a plugin task, or toggle the finished-tasks summary row |
| <kbd>k</kbd>                 | Cancel the selected active background task                                                                              |
| <kbd>x</kbd>                 | Dismiss the selected finished task row, or dismiss all finished tasks from the finished-tasks summary row               |
| <kbd>?</kbd>                 | Open the searchable help overlay                                                                                        |
| <kbd>Esc</kbd>, <kbd>q</kbd> | Return keyboard focus to the composer                                                                                   |

## Dock Panes

### Diff Side Pane

Opened with `/diff` or <kbd>Ctrl+X</kbd> <kbd>Ctrl+D</kbd> (or automatically on wide terminals when `[tui.layout] diff_pane = true`).

| Key                                                  | Description                                                                      |
| ---------------------------------------------------- | -------------------------------------------------------------------------------- |
| <kbd>[</kbd>                                         | Select the previous changed file                                                 |
| <kbd>]</kbd>                                         | Select the next changed file                                                     |
| <kbd>Left</kbd>, <kbd>h</kbd>                        | Scroll the unified diff body left                                                |
| <kbd>Right</kbd>, <kbd>l</kbd>                       | Scroll the unified diff body right                                               |
| <kbd>0</kbd>                                         | Reset horizontal scroll to the left edge                                         |
| <kbd>Up</kbd>, <kbd>Shift+Up</kbd>, <kbd>k</kbd>     | Scroll the unified diff body up by 1 line                                        |
| <kbd>Down</kbd>, <kbd>Shift+Down</kbd>, <kbd>j</kbd> | Scroll the unified diff body down by 1 line                                      |
| <kbd>PageUp</kbd>                                    | Scroll the unified diff body up by one page                                      |
| <kbd>PageDown</kbd>                                  | Scroll the unified diff body down by one page                                    |
| <kbd>Home</kbd>, <kbd>g</kbd>                        | Jump to the top of the selected file's diff                                      |
| <kbd>End</kbd>, <kbd>G</kbd>                         | Jump to the bottom of the selected file's diff                                   |
| <kbd>Tab</kbd>, <kbd>Shift+Tab</kbd>                 | Toggle between working-tree changes and `Branch vs main`                         |
| <kbd>r</kbd>                                         | Trigger an asynchronous Git diff refresh immediately                             |
| <kbd>?</kbd>                                         | Open the searchable help overlay                                                 |
| <kbd>Esc</kbd>                                       | Return focus to the main composer (hiding the fullscreen view on narrow screens) |
| <kbd>q</kbd>, <kbd>Ctrl+X</kbd> <kbd>Ctrl+D</kbd>    | Close the diff side pane                                                         |
| <kbd>Alt+S</kbd>                                     | Switch to the Side Chat pane                                                     |

### Session Picker

Opened with `/resume` in its configured dock pane (expanding to the full frame when terminal height cannot fit the bottom dock).

| Key                                  | Description                                                                                                                     |
| ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| <kbd>Up</kbd>                        | Move selection up by 1 row                                                                                                      |
| <kbd>Down</kbd>                      | Move selection down by 1 row                                                                                                    |
| <kbd>Right</kbd>                     | Expand a collapsed session with branches or compacted epochs, or move to its first child                                        |
| <kbd>Left</kbd>                      | Collapse an expanded session, or jump selection to its parent session                                                           |
| <kbd>PageUp</kbd>                    | Jump up by one page                                                                                                             |
| <kbd>PageDown</kbd>                  | Jump down by one page                                                                                                           |
| <kbd>Tab</kbd>                       | Toggle between the current working directory and all projects                                                                   |
| <kbd>Shift+Tab</kbd>                 | Cycle archive filter (`Active`, `Archived`, `All`)                                                                              |
| <kbd>Ctrl+E</kbd>                    | Toggle the conversation preview pane                                                                                            |
| <kbd>Enter</kbd>                     | Switch to the highlighted session, or fork and open a new active session from a highlighted archived epoch                      |
| <kbd>Ctrl+F</kbd>                    | Fork the highlighted session or archived epoch into a new active session                                                        |
| <kbd>Ctrl+R</kbd>                    | Rename the highlighted session inline (<kbd>Enter</kbd> to save, <kbd>Esc</kbd> to cancel)                                      |
| <kbd>Ctrl+A</kbd>                    | Archive the highlighted non-active session, or unarchive an archived session in place                                           |
| <kbd>Ctrl+D</kbd>, <kbd>Delete</kbd> | Delete the highlighted non-active session after confirmation (<kbd>y</kbd> to delete, <kbd>n</kbd> or <kbd>Esc</kbd> to cancel) |
| <kbd>?</kbd>                         | Open the searchable help overlay when the search query is empty                                                                 |
| _(typing)_, <kbd>Backspace</kbd>     | Filter sessions by title, ID, model, or working directory                                                                       |
| <kbd>Esc</kbd>                       | Clear the active search query, or close the picker when the query is empty                                                      |

### Plugin View

Opened in its configured dock pane (expanding to the full frame when terminal height cannot fit the bottom dock) by plugin slash commands that return a [structured view][Plugin UI] such as `/stats`. Copying while a plugin view is focused displays transient confirmation or error feedback directly in the view footer without modifying the inline transcript.

| Key                                                 | Description                                                          |
| --------------------------------------------------- | -------------------------------------------------------------------- |
| <kbd>Tab</kbd>, <kbd>Right</kbd>, <kbd>l</kbd>      | Switch to the next tab                                               |
| <kbd>Shift+Tab</kbd>, <kbd>Left</kbd>, <kbd>h</kbd> | Switch to the previous tab                                           |
| <kbd>1</kbd>–<kbd>9</kbd>                           | Jump directly to a tab by number                                     |
| <kbd>t</kbd>, <kbd>f</kbd>, <kbd>]</kbd>            | Cycle to the next filter preset on filterable tabs                   |
| <kbd>[</kbd>                                        | Cycle to the previous filter preset on filterable tabs               |
| <kbd>Up</kbd>, <kbd>k</kbd>                         | Scroll the view body up by 1 line                                    |
| <kbd>Down</kbd>, <kbd>j</kbd>                       | Scroll the view body down by 1 line                                  |
| <kbd>PageUp</kbd>                                   | Scroll the view body up by one page                                  |
| <kbd>PageDown</kbd>                                 | Scroll the view body down by one page                                |
| <kbd>Home</kbd>                                     | Jump to the top of the view body                                     |
| <kbd>End</kbd>                                      | Jump to the bottom of the view body                                  |
| <kbd>c</kbd>, <kbd>y</kbd>                          | Copy the active tab's plain-text / Markdown content to the clipboard |
| <kbd>r</kbd>                                        | Refresh the plugin view                                              |
| <kbd>?</kbd>                                        | Open the searchable help overlay                                     |
| <kbd>Esc</kbd>, <kbd>q</kbd>                        | Close the plugin view                                                |

## Fullscreen Modes

### Rewind Mode

Opened with `/rewind [--no-prefill]` or <kbd>Esc</kbd> <kbd>Esc</kbd>. Both rewind and fork prefill the composer unless `--no-prefill` is passed. Transcript scrolling and expand toggling follow your configured single-chord global bindings.

| Key                                               | Description                   |
| ------------------------------------------------- | ----------------------------- |
| <kbd>Up</kbd>, <kbd>k</kbd>, <kbd>Shift+Tab</kbd> | Select the previous user turn |
| <kbd>Down</kbd>, <kbd>j</kbd>, <kbd>Tab</kbd>     | Select the next user turn     |
| <kbd>Enter</kbd>                                  | Rewind to the selected turn   |
| <kbd>f</kbd>                                      | Fork from the selected turn   |
| <kbd>Esc</kbd>, <kbd>q</kbd>                      | Exit rewind mode              |

### Task Preview

Open this overlay by clicking a background plugin task row or pressing <kbd>Enter</kbd> on a focused plugin task row to inspect live streamed output alongside task state, elapsed duration, and metadata. Background subagents and teammates focus in place inside the main transcript and composer, with a breadcrumb bar above the transcript (<kbd>Esc</kbd> on an empty composer returns to Root).

Incoming permission confirmation prompts close the preview automatically so approval dialogs stay visible.

| Key                          | Description                                                                                                      |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| <kbd>Left</kbd>              | Switch to the previous plugin task                                                                               |
| <kbd>Right</kbd>             | Switch to the next plugin task                                                                                   |
| <kbd>Up</kbd>                | Scroll the preview output up by 1 line                                                                           |
| <kbd>Down</kbd>              | Scroll the preview output down by 1 line                                                                         |
| <kbd>PageUp</kbd>            | Scroll the preview output up by one page                                                                         |
| <kbd>PageDown</kbd>          | Scroll the preview output down by one page                                                                       |
| <kbd>Home</kbd>              | Jump to the top of the preview output                                                                            |
| <kbd>End</kbd>               | Jump to the bottom (live tail) of the preview output                                                             |
| <kbd>Ctrl+O</kbd>            | Expand or collapse all thinking blocks, tool call details, and shell output, and reset per-entry click overrides |
| <kbd>k</kbd>                 | Cancel the viewed active plugin task                                                                             |
| <kbd>Esc</kbd>, <kbd>q</kbd> | Close the fullscreen preview                                                                                     |

### Entry Viewer

Opened by clicking `[Show all N lines]` on a large expanded tool call, shell output, thinking block, or compaction summary in the transcript, Side Chat, `/rewind`, or Task preview. Closing the viewer returns to the previous fullscreen mode when opened from `/rewind` or Task preview.

| Key                           | Description                                                                   |
| ----------------------------- | ----------------------------------------------------------------------------- |
| <kbd>Up</kbd>, <kbd>k</kbd>   | Scroll up by 1 line                                                           |
| <kbd>Down</kbd>, <kbd>j</kbd> | Scroll down by 1 line                                                         |
| <kbd>PageUp</kbd>             | Scroll up by one page                                                         |
| <kbd>PageDown</kbd>           | Scroll down by one page                                                       |
| <kbd>Home</kbd>, <kbd>g</kbd> | Jump to the top of the entry                                                  |
| <kbd>End</kbd>, <kbd>G</kbd>  | Jump to the bottom of the entry                                               |
| <kbd>c</kbd>, <kbd>y</kbd>    | Copy the entry's full raw content to the clipboard                            |
| <kbd>Esc</kbd>, <kbd>q</kbd>  | Close the entry viewer and return to the transcript or previous fullscreen UI |

## Mouse

When mouse capture is enabled (the default), scrolling, left-button drag-to-select copy, clicking controls (buttons, rows, and footer actions), and clicking outside popups or overlays to dismiss them work across interactive surfaces. Additional interactions:

| Surface                                        | Action                                                                   | Behavior                                                                                                                                                                                         |
| ---------------------------------------------- | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Any content pane, overlay, input, or popup     | Left-button drag and release                                             | Highlight cells in the originating pane, pause auto-follow, and copy on release                                                                                                                  |
| Any active drag selection                      | <kbd>Esc</kbd>, right-click, scroll, resize, or focus loss               | Cancel the active selection without copying (<kbd>Esc</kbd> leaves open overlays and fullscreen modes open)                                                                                      |
| Transcript, Side Chat, `/rewind`, Task preview | Click tool call, shell output, compaction summary, or multi-line thought | Toggle expand or collapse on the clicked entry                                                                                                                                                   |
| Transcript                                     | Click a focus group summary row                                          | Expand or collapse that contiguous group of completed tool calls and thinking blocks                                                                                                             |
| Transcript                                     | Click a session recap card                                               | Toggle the recap body (<kbd>Ctrl+O</kbd> resets the card to expanded)                                                                                                                            |
| Transcript, Side Chat, `/rewind`, Task preview | Click `[Show all N lines]` action                                        | Open the fullscreen entry viewer for that entry                                                                                                                                                  |
| Transcript, Side Chat, Task preview            | Click code block header `copy` button                                    | Copy the fenced code block's raw text to the clipboard                                                                                                                                           |
| Transcript, Side Chat                          | Click jump-to-bottom pill                                                | Scroll to the bottom of the pane and clear unread indicators when scrolled up                                                                                                                    |
| Input border or header                         | Click session mode badge                                                 | Cycle the active [session mode][Permissions] (equivalent to <kbd>Shift+Tab</kbd>)                                                                                                                |
| Welcome screen                                 | Click summary item, entry point, or recent session                       | Open `/model`, `/effort`, `/doctor`, `/plugin`, `/help skill`, `/help`, or `/resume`, cycle mode, prefill `!` when empty, or resume the recent session                                           |
| `/rewind`, `/resume`                           | Double-click turn, session, or epoch                                     | Rewind to the turn, switch to the session, or fork from the archived epoch (single click selects)                                                                                                |
| `/resume`                                      | Click fold chevron                                                       | Expand or collapse a session's child branches and archived epochs                                                                                                                                |
| `/resume`                                      | Click scope or archive badge                                             | Toggle current working directory vs all projects, or cycle `Active` / `Archived` / `All`                                                                                                         |
| Dock frame top bar                             | Click pane tab or `×` close button                                       | Switch the active tab in a multi-pane dock slot, or close the dock slot                                                                                                                          |
| Dock divider                                   | Drag or double-click                                                     | Resize the adjacent dock slot interactively, or double-click to reset its ratio to the `config.toml` default                                                                                     |
| Side Chat pane                                 | Click pane or scroll wheel                                               | Focus the side-chat pane on click (click main to return focus) or scroll its transcript independently                                                                                            |
| Diff side pane                                 | Click file, scope badge, or wheel                                        | Focus the diff pane, select a file, toggle `Working` vs `Branch vs main`, or scroll the unified diff                                                                                             |
| Session breadcrumb bar                         | Click `← Root` or `[Esc back]`                                           | Return focus from an in-place subagent session back to `Root`                                                                                                                                    |
| Header, breadcrumb, or permission banner       | Click unfocused permission badge                                         | Focus the session with a pending permission prompt and display its approval overlay                                                                                                              |
| Background task strip                          | Click task or summary row                                                | Focus a subagent in place, open fullscreen live preview for a plugin task, or toggle the finished-tasks summary row                                                                              |
| Notice bar                                     | Click notice pill                                                        | Open the inline `/plugin` inspector for plugin or MCP notices, or dismiss other notices                                                                                                          |
| [Statusline]                                   | Click `dir`, `git`, `model`, `effort`, `context`, or `cost` segment      | Dispatch `/resume`, `/diff`, `/model`, `/effort`, `/context`, or `/stats`                                                                                                                        |
| Task preview                                   | Scroll wheel or click controls                                           | Scroll the preview output, expand or collapse all entries, or trigger footer actions                                                                                                             |
| Plugin view                                    | Click tabs, filters, body regions, footer, or wheel                      | Switch tabs, cycle filters, trigger plugin-declared body actions (re-invoke, inspect notice, or allowlisted slash command), scroll the view body, or copy, refresh, and close via footer actions |
| Entry viewer                                   | Scroll wheel or click footer actions                                     | Scroll the entry body, copy full raw content (`c copy`), or close the viewer (`Esc/q close`)                                                                                                     |

Mouse capture overrides and native selection:

- **One-off native selection**: Hold <kbd>Shift</kbd> while clicking or dragging (or <kbd>Option</kbd> in macOS Terminal.app) while capture is enabled.
- **Session toggle**: Run `/mouse [on | off | toggle]` (see [Commands]), select `toggle-mouse-capture` from `/palette`, or bind it under [`[keybindings]`][keybindings-config]. Bare `/mouse` toggles capture, while `/mouse on` and `/mouse off` set capture and resynchronize terminal state even when it already matches.
- **Startup default**: Set `capture = false` under [`[tui.input.mouse]`][tui-input-mouse] in `config.toml` to start sessions with mouse capture disabled (allowing native terminal text selection while ignoring TUI mouse clicks and scrolling).
- **Binding scope**: Single-chord `toggle-mouse-capture` bindings work globally across overlays, completion popups, side panes, and fullscreen modes without closing them, while multi-chord bindings trigger from the main composer.

## Customizing Keybindings

Override default global and composer keybindings under [`[keybindings]`][keybindings-config] in `config.toml` by mapping any kebab-case action name from the tables above to a single key string, a list of key strings, or `[]` to unbind the action. Each configured action replaces all default bindings for that action.

```toml title="config.toml"
[keybindings]
quit = "Ctrl+Q"
open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
open-editor = "Ctrl+X Ctrl+E"
toggle-expand = []
```

To invert <kbd>Enter</kbd> for multiline drafting and submit with <kbd>Ctrl+Enter</kbd> or <kbd>Alt+Enter</kbd> (rebind `steer-interrupt` as well to keep interrupt steering on another shortcut):

```toml title="config.toml"
[keybindings]
insert-newline = "Enter"
submit = ["Ctrl+Enter", "Alt+Enter"]
```

Chord syntax and surface scope:

- **Multi-chord sequences**: Separate chords with spaces.
- **Case-insensitive modifiers**: `Ctrl` / `Control`, `Alt` / `Opt` / `Option` / `Meta`, `Shift`, and `Cmd` / `Super` / `Command` / `Win`.
- **Built-in overlay and fullscreen bindings**: Overlay, popup, and fullscreen bindings are built in, while configured single-chord global bindings still apply to `quit`, `interrupt`, `suspend`, and `toggle-mouse-capture` across those surfaces, as well as to rewind-mode transcript scrolling and `toggle-expand` in rewind mode and task preview.

[Commands]: commands.md
[keybindings-config]: ../core/configuration.md#keybindings
[Permissions]: ../core/permissions.md#session-modes
[Plugin UI]: ../plugins/ui.md#plugin-view-shell
[Statusline]: statusline.md
[Steering]: ../core/steering.md
[Subagents]: ../extensions/subagents.md
[tui-inline-tokens]: tui.md#inline-attachments-and-large-pastes
[tui-input-mouse]: tui.md#tuiinputmouse
[tui-tasks]: tui.md#tuitasks
