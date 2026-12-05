---
title: CLI
description: Shipped ox subcommands, shared flags, and session storage paths.
---

This page documents the shipped `ox` subcommands, flags, and session storage.

## Shared Flags

### Provider Flags

Model-backed commands (`acp`, `chat`, `complete`, and `run`) accept these flags:

| Flag                       | Description                                                                    |
| -------------------------- | ------------------------------------------------------------------------------ |
| `--api-key <key>`          | Override the API key when no credential is set in config                       |
| `--base-url <url>`         | Override the provider base URL                                                 |
| `-c`, `--config <path>`    | Path to a TOML configuration file (also read from `OX_CONFIG`)                 |
| `-m`, `--model <name>`     | Model key in the config file, or a wire model ID when no config file is loaded |
| `--profile <name>`         | Named profile from `[profiles]` in config (falls back to `default_model`)      |
| `--reasoning-effort <lvl>` | Reasoning effort: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |
| `-s`, `--system <text>`    | Optional system instruction                                                    |

When `--config` and `OX_CONFIG` are unset, `ox` checks `$XDG_CONFIG_HOME/ox/config.toml` and then `~/.config/ox/config.toml`. If no configuration file is found, `ox` requires `--model <id>` and defaults to the `google` wire. An explicit `--config` or `OX_CONFIG` path that does not exist returns an error.

### Workspace Flags

Agent-loop commands (`acp`, `chat`, and `run`) accept these flags:

| Flag                  | Description                                                                             |
| --------------------- | --------------------------------------------------------------------------------------- |
| `-C`, `--cwd <path>`  | Working directory for built-in tools (defaults to current)                              |
| `--max-turns <count>` | Maximum number of model turns per prompt (defaults to `32`)                             |
| `--trust`             | Trust the working directory (enables project-local skills, memory, models, and prompts) |

### Session Flags

Session-backed commands (`chat` and `run`) accept these flags:

| Flag                  | Description                                                |
| --------------------- | ---------------------------------------------------------- |
| `--continue`          | Resume the most recently updated session                   |
| `--fork`              | Fork the resumed or most recent session into a new session |
| `--no-session`        | Run without reading or persisting session state            |
| `--session <id>`      | Resume an existing session by identifier                   |
| `--session-db <path>` | Override the SQLite session database path                  |

## Subcommands

### `ox` / `ox chat`

Launches the interactive terminal UI with built-in tools. Running `ox` with no subcommand is equivalent to `ox chat`. Accepts [Provider](#provider-flags), [Workspace](#workspace-flags), and [Session](#session-flags) flags. See [Commands](../tui/commands.md) and [Keybindings](../tui/keybindings.md) for interactive slash commands and keyboard shortcuts.

### `ox acp`

Serves Agent Client Protocol (ACP) clients over newline-delimited JSON-RPC 2.0 on stdin and stdout. Accepts [Provider](#provider-flags) and [Workspace](#workspace-flags) flags. See the [ACP](../extensions/acp.md) reference for supported methods and streaming notifications.

### `ox run`

Runs the multi-turn agent loop non-interactively with built-in tools and streams output to stdout. Accepts [Provider](#provider-flags), [Workspace](#workspace-flags), and [Session](#session-flags) flags.

| Flag                    | Description                                         |
| ----------------------- | --------------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required)         |
| `-a`, `--attach <path>` | File path to attach to the user prompt (repeatable) |

### `ox complete`

Sends a single prompt directly to the configured provider without tools and streams the response. Accepts [Provider](#provider-flags) flags.

| Flag                    | Description                                 |
| ----------------------- | ------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required) |

### `ox sessions`

Manages persisted SQLite conversation sessions. Accepts `--session-db <path>` globally.

- `ox sessions list`: List persisted sessions ordered by last update time.
- `ox sessions delete <id>`: Delete a persisted session and its messages.

### `ox mcp`

Calls and inspects MCP tools exposed by `ox-plugin-mcp --listen <path>` over a local Unix domain socket. Accepts `--socket <path>` (also read from `OX_MCP_SOCK`) globally.

- `ox mcp list [--json]`: List available MCP tools as tab-separated `<name>\t<description>` lines, or as formatted JSON with `--json`.
- `ox mcp call <tool> [json]`: Call `<server>__<tool>` with a JSON object of arguments. When `[json]` is omitted or `-`, `ox` reads the JSON arguments from stdin (defaulting to `{}` when stdin is empty). Writes tool output to stdout and exits with a non-zero status on RPC or tool errors.

### `ox clip-serve`

Serves the local workstation OS clipboard (images and plain text) over a `0600` Unix domain socket so remote SSH sessions can paste images and text with `Ctrl+V` / `Alt+V` when `OX_CLIPBOARD_SOCK` points to the forwarded socket.

| Flag              | Description                                                                                                                                   |
| ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `--socket <path>` | Path to bind the Unix domain socket (defaults to `$XDG_RUNTIME_DIR/ox-clip.sock`, `$XDG_CACHE_HOME/ox/clip.sock`, or `~/.cache/ox/clip.sock`) |

Forward the socket over SSH using an explicit remote path (OpenSSH `-R` does not expand `~`): `ssh -R /run/user/<uid>/ox-clip.sock:/path/to/local/clip.sock <host>` (or `/home/<user>/.cache/ox/clip.sock:...`), then export `OX_CLIPBOARD_SOCK=/run/user/<uid>/ox-clip.sock` on the remote host.

## Session Database Path

By default, `ox chat`, `ox run`, and `ox sessions` resolve the SQLite database path in this order:

1. `--session-db <path>`
2. `$XDG_DATA_HOME/ox/sessions.db`
3. `~/.local/share/ox/sessions.db`

## Logging

`ox` writes structured diagnostic logs to `$XDG_STATE_HOME/ox/logs/ox.log` (falling back to `~/.local/state/ox/logs/ox.log`), rotating at 5 MiB and retaining 3 backups (`ox.log.1`..`ox.log.3`). Common credential patterns (`sk-...`, `AIza...`, `Bearer ...`, `Authorization`, `x-api-key`, `x-goog-api-key`) are redacted before log lines are written.

| Variable        | Default                                                             | Description                                                                                        |
| --------------- | ------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `OX_LOG`        | `warn,ox=info,ox_core=info,ox_tui=info,ox_acp=info,ox_jsonrpc=info` | Log filter directive (takes precedence over `RUST_LOG`)                                            |
| `OX_LOG_STDERR` | Unset                                                               | Mirror scrubbed logs to stderr in non-TUI modes (`1`, `true`, `yes`, or `on`); ignored in TUI mode |
