# `ox-plugin-statusline`

Out-of-process statusline renderer for `oxide-code` (`ox-tui`). Unlike the `ox-core` plugins configured under `[[plugins]]`, `ox-plugin-statusline` is discovered and launched directly by `ox-tui` under `[statusline]`. It renders ANSI SGR-styled status bars in `pill`, `plain`, or `powerline` layouts with built-in and command-backed segments.

## Building

Build the binary with Cargo or Nix:

```bash
cargo build --release -p ox-plugin-statusline
nix build .#ox-plugin-statusline
```

## CLI Modes and Flags

Running `ox-plugin-statusline` with no arguments starts a private stdio NDJSON-RPC 2.0 server loop.

| Flag              | Value  | Description                                                                        |
| ----------------- | ------ | ---------------------------------------------------------------------------------- |
| `--once`          | None   | Read one `StatusLineInput` JSON object from stdin, write rendered lines, and exit. |
| `--socket`        | `PATH` | Run as a shared Unix-socket NDJSON-RPC 2.0 daemon at `PATH`.                       |
| `--idle-timeout`  | `SECS` | Idle exit timeout in seconds for `--socket` mode (default `30`).                   |
| `-V`, `--version` | None   | Print the plugin name and version, then exit.                                      |

`--once` and `--socket` are mutually exclusive, and `--idle-timeout` requires `--socket`.

## Shared Unix-Socket Daemon

`ox-tui` resolves the daemon socket path in precedence order:

1. `$OX_STATUSLINE_SOCK`
2. `$XDG_RUNTIME_DIR/ox/statusline.sock`
3. `${TMPDIR:-/tmp}/ox-<uid>/statusline.sock`

Daemon lifecycle and runtime behavior:

- **Permissions and stale sockets**: Creates missing parent directories with `0o700` permissions and sets the bound socket to `0o600`. If a live daemon already owns the socket, a newly launched daemon exits cleanly. Stale socket files are removed before binding, while non-socket paths fail with an error.
- **Idle exit**: Tracks active client connections and exits automatically after `--idle-timeout` seconds with zero connected clients, unlinking the socket file on exit.
- **Command segment cache**: Caches `{ command = [...] }` stdout outputs per `(cwd, argv)` across all connected TUI sessions with a `2`-second TTL and a `500`-millisecond per-command timeout.
- **Stdio fallback**: If connecting to or starting the Unix-socket daemon fails, `ox-tui` falls back to a private stdio `ox-plugin-statusline` child process.

## JSON-RPC Methods

`ox-plugin-statusline` does not use an `initialize` handshake.

| Method     | Description                                                                                              |
| ---------- | -------------------------------------------------------------------------------------------------------- |
| `render`   | Accepts a `StatusLineInput` payload and returns `{ lines }` containing ANSI SGR-styled status bar lines. |
| `shutdown` | Replies `{}` and exits cleanly over stdio. Returns `-32600` (`Invalid Request`) over `--socket`.         |

## `StatusLineInput.config` Schema

All fields under `[statusline]` in `config.toml` other than `enabled` and `command` are forwarded in `StatusLineInput.config`:

| Field                | Type     | Default                           | Description                                                       |
| -------------------- | -------- | --------------------------------- | ----------------------------------------------------------------- |
| `style`              | `string` | `"pill"`                          | Layout style: `"pill"`, `"plain"`, or `"powerline"`.              |
| `left`               | `array`  | `["model", "context"]`            | Left-aligned segment entries.                                     |
| `right`              | `array`  | `["expanded"]`                    | Right-aligned segment entries.                                    |
| `context_thresholds` | `object` | `{ warn_pct: 50, error_pct: 80 }` | Percentage thresholds for context usage warning and error styles. |

Each entry in `left` or `right` accepts a bare built-in name (`"model"`, `"context"`, `"expanded"`, `"status"`), a command object (`{ "command": ["..."] }`), or a styled object (`{ "segment": "..." }` or `{ "command": ["..."] }`) with optional `fg`, `bg`, `bold`, `dim`, `italic`, and `underlined` overrides.

## Documentation

- [Statusline Reference](../../docs/reference/tui/statusline.md)
