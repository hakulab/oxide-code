# ox-plugin-statusline

`ox-plugin-statusline` is the official statusline renderer for the `ox` TUI. Discovered and launched automatically under `[statusline]`, it renders ANSI SGR-styled status bars in `pill`, `plain`, or `powerline` layouts via a shared Unix-socket daemon, private stdio RPC, or one-shot `--once` mode. See [Statusline] for host configuration, one-shot command usage, and the statusline JSON payload schema.

## Building

```bash
cargo build --release -p ox-plugin-statusline
nix build '.#ox-plugin-statusline'
```

## Configuration

By default, `ox-plugin-statusline` renders a single-row `pill` layout with `dir`, `git`, `model`, `context`, and `cost` on the left and `expanded` on the right. The `context` segment switches to the warning color at `context_thresholds.warn_pct` (default `50`) and the error color at `context_thresholds.error_pct` (default `80`).

For multi-row layouts, configure up to 4 `[[statusline.rows]]` entries, each with its own `left`, `right`, and optional `style` override (defaulting to the top-level `statusline.style`). Any row that produces zero visible segments collapses automatically.

The optional `mode` segment renders the active [session mode][Permissions], and `status` shows current agent activity. Both are omitted from the default layout because the TUI already displays the mode badge on the composer border and an activity spinner above the composer.

All fields under `[statusline]` other than `enabled` and `command` are forwarded verbatim by the `ox` TUI inside the statusline JSON payload.

```toml title="config.toml"
[statusline]
enabled = true
style = "pill"

# Optional multi-row layout (mutually exclusive with top-level `left` / `right`):
[[statusline.rows]]
style = "plain" # optional per-row override, defaulting to statusline.style
left = ["dir", "git"]

[[statusline.rows]]
left = [
  # Inline tables accept optional style overrides and priority:
  { segment = "model", fg = "#1e1e2e", bg = "#cba6f7", bold = true },
  "context",
  "cost",
]
right = ["expanded"]

[statusline.dir]
style = "basename" # "basename" | "fish" | "relative_to_git" | "full"
# max_depth = 3

[statusline.git]
show_status = true
show_counts = true
show_ahead_behind = true
show_untracked = true
show_worktree = true
# max_branch_len = 24

[statusline.context_thresholds]
warn_pct = 50
error_pct = 80

[statusline.cost]
mode = "session" # "session" | "today" | "session_and_today"

[statusline.expanded]
show_hint = true
```

Top-level `left` and `right` provide a single-row shorthand and are mutually exclusive with `[[statusline.rows]]`. To move turn status into the statusline, add `"status"` to a row's `left` or `right` list (for example `right = ["status", "expanded"]`) and set `activity_indicator = false` under [`[tui.chrome]`][TUI Chrome].

### Layout Styles (`statusline.style`)

![Comparison of pill, plain, and powerline statusline styles](../../docs/assets/plugins/statusline-styles.webp)

| Style       | Description                                                                                                                                                                                        |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pill`      | Default. Badge chips with theme-derived backgrounds and 1-cell Unicode icons (rounded caps with the `nerd` preset, padded chips on plain Unicode, `[` / `]` in ASCII)                              |
| `plain`     | Minimal transparent-background segments aligned flush with the terminal edges, using an accent model label, 1-cell context usage icons (`Ctx: <pct>%` in ASCII), and configured `status_separator` |
| `powerline` | Semantic segment backgrounds with 1-cell context usage icons (`Ctx: <pct>%` in ASCII), joined by chevron transitions with the `nerd` preset (`>` / `<` on plain Unicode and ASCII)                 |

### Segments

| Segment    | Default priority        | Description                                                                                                                                                                                                             |
| ---------- | ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `model`    | `100`                   | Active model display name or wire model identifier (clickable in the TUI to open `/model`, pairing with an `/effort` indicator across `pill`, `plain`, and `powerline` when reasoning effort is set)                    |
| `mode`     | `80` (`110` for `YOLO`) | Active session mode (alias `session_mode`, hidden when omitted)                                                                                                                                                         |
| `dir`      | `80`                    | Working directory formatted per `[statusline.dir]` (clickable in the TUI to open `/resume`)                                                                                                                             |
| `git`      | `70`                    | Git branch, worktree indicator, ahead / behind counts, and status markers (`+`, `!`, `?`, `=`, with numeric counts when `show_counts = true`) via cached `git status` (clickable in the TUI to open `/diff`)            |
| `status`   | `60`                    | Current agent activity (hidden when idle)                                                                                                                                                                               |
| `context`  | `50`                    | Context token usage with configurable color thresholds (clickable in the TUI to open `/context`)                                                                                                                        |
| `cost`     | `45`                    | Estimated spend in USD formatted per `[statusline.cost].mode` (`$0.42`, `Today: $1.28`, or `$0.42 · Today: $1.28`, clickable in the TUI to open `/stats`)                                                               |
| `command`  | `40`                    | First stdout line from an external command as one segment                                                                                                                                                               |
| `expanded` | `10`                    | Shown as `EXPANDED` when tool call details are expanded, `FOCUS` when focus transcript view is active, or a plain muted shortcut hint (`Ctrl+O expand · Alt+O focus`) in `normal` view when `expanded.show_hint = true` |

Each entry in `left` or `right` (at top level or inside `[[statusline.rows]]`) is either a built-in name string (`"model"`) or an inline table specifying `segment = "<name>"` or `command = ["..."]` with optional style overrides and a signed integer `priority`.

The `git` segment skips non-repositories without spawning a subprocess, resolves linked worktrees and relative `gitdir:` files directly, and caches `git status --porcelain=v2 --branch` with a 2-second fresh TTL, 30-second stale-while-revalidate window, and immediate invalidation when `HEAD` or `index` modification times change.

The `cost` segment supports these `[statusline.cost].mode` values (clicking `cost` always opens `/stats`):

| `mode`                | Rendered output                                           | When hidden                                   |
| --------------------- | --------------------------------------------------------- | --------------------------------------------- |
| `"session"` (default) | `$0.42`                                                   | Session cost is under `$0.005`                |
| `"today"`             | `Today: $1.28` (renders `Today: $0.00` when zero)         | `today_cost_usd` is unavailable               |
| `"session_and_today"` | `$0.42 · Today: $1.28` (`$0.42 \| Today: $1.28` in ASCII) | Both session and today values are unavailable |

### Segment Colors and Styling

Segment styles resolve from highest to lowest priority:

1. **Per-segment overrides**: Inline style fields on `{ segment = "..." }` or `{ command = ["..."] }` entries, using the same `#RRGGBB` hex, named ANSI colors, 256-color palette indices (`"0"`..`"255"`), and explicit `"reset"` overrides as [Themes].
2. **Theme `[statusline]` defaults**: Optional `[statusline.model]`, `[statusline.expanded]`, and `[statusline.command]` slots in a custom theme file.
3. **Layout defaults**: Derived from the active theme's `overlay.selected`, `chrome.border`, `chrome.muted`, `chrome.status_bar`, `diff.added` (falling back to `code.string`), and `tool.*` slots.

In `pill` and `powerline` styles, setting `bg` without `fg` automatically picks a contrasting foreground color, and `powerline` updates adjacent chevron transitions to match the custom background. Command segments without an explicit `fg` or `bg` override parse ANSI SGR escape sequences from their first stdout line.

The `git` segment renders multi-span colors across `pill`, `plain`, and `powerline` styles, styling the branch with `diff.added`, conflicts with `tool.error`, working-tree changes with `tool.running`, and ahead / behind counts with `chrome.border_focused`, on neutral backgrounds in `pill` and `powerline` styles when no explicit color override is configured. The `mode` segment uses calm neutral styling for `Auto`, focused accent styling for `Plan`, warning styling for `Manual`, and bold error styling with `⚠ YOLO` (`! YOLO` in ASCII) for `YOLO`, including an error pill background and matching chevron transitions in `pill` and `powerline` styles.

### Narrow-Terminal Priority

When a row overflows the available width:

- Whole segments drop from lowest to highest `priority`, breaking ties by dropping `right` before `left` (rightmost first).
- If a single segment still overflows, a composite `model` + `effort` segment drops its secondary `effort` indicator before truncating `model`, and a `session_and_today` `cost` segment degrades to the compact session amount (`$0.42`) before truncating.
- Any remaining segment truncates with an ellipsis or hides if its chrome does not fit.

## Shared Daemon Architecture

The `ox` TUI connects to a single shared `ox-plugin-statusline` daemon over a Unix domain socket across all terminals:

- **One process across sessions**: All concurrent `ox` TUIs share a single `ox-plugin-statusline` process over NDJSON JSON-RPC 2.0, with a shared 2-second TTL cache (and 500-millisecond per-command timeout) for command segments.

- **Automatic lifecycle**: The first TUI starts the detached daemon on demand (`--socket <path> --idle-timeout 30`), and the daemon exits automatically after 30 seconds with zero connected clients, unlinking the socket file on exit.

- **Socket path and permissions**: Resolves the socket path from `$OX_STATUSLINE_SOCK`, then `$XDG_RUNTIME_DIR/ox/statusline.sock`, falling back to `${TMPDIR:-/tmp}/ox-<uid>/statusline.sock`:

  - Creates missing parent directories with `0o700` permissions and binds the socket with `0o600`.
  - Exits cleanly if a live daemon already owns the socket.
  - Removes stale socket files before binding, and fails with an error on non-socket paths.

- **Automatic fallback**: If the Unix socket is unavailable, the `ox` TUI falls back to a private stdio `ox-plugin-statusline` child process.

## CLI and RPC

Running `ox-plugin-statusline` with no arguments starts a private stdio NDJSON-RPC 2.0 server loop.

| Flag              | Value     | Description                                                                 |
| ----------------- | --------- | --------------------------------------------------------------------------- |
| `--once`          | None      | Read one statusline JSON payload from stdin, write rendered lines, and exit |
| `--socket`        | `PATH`    | Run as a shared Unix-socket NDJSON-RPC 2.0 daemon at `PATH`                 |
| `--idle-timeout`  | `SECONDS` | Idle exit timeout in seconds for `--socket` mode (default `30`)             |
| `-V`, `--version` | None      | Print the plugin name and version, then exit                                |

`--once` and `--socket` are mutually exclusive, and `--idle-timeout` requires `--socket`.

`ox-plugin-statusline` does not use an `initialize` handshake and handles these JSON-RPC methods:

| Method     | Description                                                                                                          |
| ---------- | -------------------------------------------------------------------------------------------------------------------- |
| `render`   | Accepts a statusline JSON payload and returns `{ lines, regions? }` with ANSI SGR-styled lines and clickable regions |
| `shutdown` | Replies `{}` and exits cleanly over stdio, and returns `-32600` (`Invalid Request`) over `--socket`                  |

[Permissions]: ../../docs/reference/core/permissions.md
[Statusline]: ../../docs/reference/tui/statusline.md
[Themes]: ../../docs/reference/tui/themes.md#color-values
[TUI Chrome]: ../../docs/reference/tui/tui.md#tuichrome
