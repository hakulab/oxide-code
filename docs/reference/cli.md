# CLI Reference

This page documents the shipped `ox` subcommands, flags, session storage, and interactive TUI keybindings.

## Shared Provider Flags

Model-backed commands (`chat`, `run`, and `complete`) accept these flags:

| Flag                       | Description                                                                    |
| -------------------------- | ------------------------------------------------------------------------------ |
| `-c`, `--config <path>`    | Path to a TOML configuration file (also read from `OX_CONFIG`)                 |
| `-m`, `--model <name>`     | Model key in the config file, or a wire model ID when no config file is loaded |
| `-s`, `--system <text>`    | Optional system instruction                                                    |
| `--base-url <url>`         | Override the provider base URL                                                 |
| `--api-key <key>`          | Override the API key when no credential is set in config                       |
| `--reasoning-effort <lvl>` | Reasoning effort: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |

When `--config` and `OX_CONFIG` are unset, `ox` checks `$XDG_CONFIG_HOME/ox/config.toml` and then `~/.config/ox/config.toml`. If no configuration file is found, `ox` requires `--model <id>` and defaults to the `google` wire. An explicit `--config` or `OX_CONFIG` path that does not exist returns an error.

## Subcommands

### `ox` / `ox chat`

Launches the interactive terminal UI with built-in tools. Running `ox` with no subcommand is equivalent to `ox chat`.

| Flag                  | Description                                                 |
| --------------------- | ----------------------------------------------------------- |
| `-C`, `--cwd <path>`  | Working directory for built-in tools (defaults to current)  |
| `--max-turns <count>` | Maximum number of model turns per prompt (defaults to `32`) |

### `ox run`

Runs the multi-turn agent loop non-interactively with built-in tools and streams output to stdout.

| Flag                    | Description                                                |
| ----------------------- | ---------------------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required)                |
| `-C`, `--cwd <path>`    | Working directory for built-in tools (defaults to current) |
| `--max-turns <count>`   | Maximum number of model turns (defaults to `32`)           |
| `--session <id>`        | Resume an existing session by identifier                   |
| `--continue`            | Resume the most recently updated session                   |
| `--no-session`          | Run without reading or persisting session state            |
| `--session-db <path>`   | Override the SQLite session database path                  |

`--session`, `--continue`, and `--no-session` are mutually exclusive.

### `ox complete`

Sends a single prompt directly to the configured provider without tools and streams the response.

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

## Session Database Path

By default, `ox run` and `ox sessions` resolve the SQLite database path in this order:

1. `--session-db <path>`
2. `$XDG_DATA_HOME/ox/sessions.db`
3. `$HOME/.local/share/ox/sessions.db`

## TUI Keybindings

| Key                        | Action                            |
| -------------------------- | --------------------------------- |
| `Enter`                    | Submit prompt or slash command    |
| `Shift+Enter`, `Alt+Enter` | Insert newline                    |
| `Left`, `Right`            | Move cursor left or right         |
| `Home`, `End`              | Jump to start or end of input     |
| `Backspace`, `Delete`      | Delete character                  |
| `Up`, `Down`               | Scroll transcript by 1 line       |
| `PageUp`, `PageDown`       | Scroll transcript by 5 lines      |
| `Ctrl+O`                   | Toggle expanded tool call details |
| `Esc`                      | Dismiss active overlay            |
| `Ctrl+C`                   | Quit                              |
| `Ctrl+D`                   | Quit when input is empty          |

## TUI Slash Commands

| Command                | Action                                     |
| ---------------------- | ------------------------------------------ |
| `/help`                | Show available slash commands and bindings |
| `/clear`               | Clear transcript and conversation history  |
| `/quit`, `/exit`, `/q` | Exit the TUI                               |
