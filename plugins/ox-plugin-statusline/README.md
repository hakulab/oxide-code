# ox-plugin-statusline

`ox-plugin-statusline` is the official statusline renderer for the `ox` TUI. Discovered and launched automatically under `[statusline]`, it renders ANSI SGR-styled status bars in `pill`, `plain`, or `powerline` layouts via a shared Unix-socket daemon, private stdio RPC, or one-shot `--once` mode. See [Statusline] for host configuration, one-shot command usage, and the statusline JSON payload schema.

## Building

```bash
cargo build --release -p ox-plugin-statusline
nix build '.#ox-plugin-statusline'
```

## Configuration

By default, `ox-plugin-statusline` renders pill badges split into left and right groups:

- **Left**: Active model display name (falling back to the wire model ID), active session mode (`Auto`, `Plan`, `Manual`, or `⚠ YOLO` / `! YOLO` in ASCII, omitted when suppressed during startup), and context usage as `<pct>%` when the window size is known or `<used>k` otherwise (both prefixed with `Ctx:` in `plain` and `powerline` styles). The context badge uses the warning color at `context_thresholds.warn_pct` (default `50`) and the error color at `context_thresholds.error_pct` (default `80`).
- **Right**: `expanded` when tool details are expanded (`Ctrl+O`). The optional `status` segment shows current agent activity. It is off by default because the TUI already shows a live activity spinner above the composer.

All fields under `[statusline]` other than `enabled` and `command` are forwarded verbatim by the `ox` TUI inside the statusline JSON payload.

```toml title="config.toml"
[statusline]
enabled = true
style = "pill"
left = [
  # Inline tables accept optional style overrides and priority:
  { segment = "model", fg = "#1e1e2e", bg = "#cba6f7", bold = true },
  "mode",
  "context",
  {
    command = ["git", "branch", "--show-current"],
    bg = "#a6e3a1",
    priority = 80,
  },
]
right = ["expanded"]

[statusline.context_thresholds]
warn_pct = 50
error_pct = 80
```

To show turn status in the statusline instead of the inline spinner, add `"status"` to `left` or `right` (for example `right = ["status", "expanded"]`) and set `activity_indicator = false` under [`[tui.chrome]`][TUI Chrome].

### Layout Styles (`statusline.style`)

![Comparison of pill, plain, and powerline statusline styles](../../docs/assets/plugins/statusline-styles.webp)

| Style       | Description                                                                                                                                                           |
| ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pill`      | Default. Badge chips with theme-derived backgrounds and 1-cell Unicode icons (rounded caps with the `nerd` preset, padded chips on plain Unicode, `[` / `]` in ASCII) |
| `plain`     | Minimal flush-left segments with an accent model label, configured `status_separator`, and `Ctx: <pct>%` labels                                                       |
| `powerline` | Alternating pill backgrounds joined by chevron transitions with the `nerd` preset (falling back to `>` / `<` on plain Unicode and ASCII)                              |

### Segments

| Segment    | Default priority        | Description                                                                                                                                                                                                                                                                                                     |
| ---------- | ----------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `model`    | `100`                   | Active model display name (or wire model identifier)                                                                                                                                                                                                                                                            |
| `mode`     | `80` (`110` for `YOLO`) | Active session mode (`Auto`, `Plan`, `Manual`, or `⚠ YOLO` / `! YOLO` in ASCII, alias `session_mode`). Styled neutrally for `Auto`, accented for `Plan`, warning for `Manual`, and bold error for `YOLO` (with an error pill background in `pill` and `powerline` styles). Hidden when omitted from the payload |
| `status`   | `60`                    | Current agent activity (hidden when idle)                                                                                                                                                                                                                                                                       |
| `context`  | `50`                    | Context token usage with configurable color thresholds (clickable in the TUI to open `/context`)                                                                                                                                                                                                                |
| `command`  | `40`                    | First stdout line from an external command as one segment                                                                                                                                                                                                                                                       |
| `expanded` | `10`                    | Shown as `expanded` when tool call details are expanded                                                                                                                                                                                                                                                         |

Each entry in `left` or `right` is either a built-in name string (`"model"`) or an inline table specifying `segment = "<name>"` or `command = ["..."]` with optional style overrides and a signed integer `priority`.

### Segment Colors and Styling

Segment styles resolve from highest to lowest priority:

1. **Per-segment overrides**: Inline style fields on `{ segment = "..." }` or `{ command = ["..."] }` entries, using the same `#RRGGBB` hex and ANSI color names as [Themes].
2. **Theme `[statusline]` defaults**: Optional `[statusline.model]`, `[statusline.expanded]`, and `[statusline.command]` slots in a custom theme file.
3. **Layout defaults**: Derived from the active theme's `overlay.selected`, `chrome.border`, `chrome.muted`, `chrome.status_bar`, and `tool.*` slots.

In `pill` and `powerline` styles, setting `bg` without `fg` automatically picks a contrasting foreground color, and `powerline` updates adjacent chevron transitions to match the custom background. Command segments without an explicit `fg` or `bg` override parse ANSI SGR escape sequences from their first stdout line.

### Narrow-Terminal Priority

When a row overflows the available width, whole segments drop from lowest to highest `priority` (breaking ties by dropping `right` before `left`, rightmost first). If only one segment remains and still overflows, it is truncated with an ellipsis, or hidden if its chrome does not fit.

## Shared Daemon Architecture

The `ox` TUI connects to a single shared `ox-plugin-statusline` daemon over a Unix domain socket across all terminals:

- **One process across sessions**: 100 concurrent `ox` TUIs share 1 `ox-plugin-statusline` process over NDJSON JSON-RPC 2.0, with a shared 2-second TTL cache (and 500-millisecond per-command timeout) for command segments.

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

[Statusline]: ../../docs/reference/tui/statusline.md
[Themes]: ../../docs/reference/tui/themes.md#color-values
[TUI Chrome]: ../../docs/reference/tui/tui.md#tuichrome
