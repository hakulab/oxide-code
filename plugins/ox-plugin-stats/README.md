# `ox-plugin-stats`

Out-of-process `/stats` plugin for `oxide-code` (`ox`). It overrides the built-in `/stats` slash command over stdio NDJSON-RPC 2.0 by querying the host SQLite state database in read-only mode, and it advertises a static `stats_command` contextual TUI hint.

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`.

## Building

Build the binary with Cargo or Nix:

```bash
cargo build --release -p ox-plugin-stats
nix build .#ox-plugin-stats
```

## Runtime and Database Resolution

`ox-plugin-stats` accepts no CLI flags and no `[[plugins]].config` options. It opens the SQLite database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`) and returns an empty summary when the database file does not exist.

It resolves the database path in precedence order:

1. `context.state_db_path` passed in `command/invoke`.
2. `state_db_path` passed in `initialize`.
3. The `OX_STATE_DB` environment variable.
4. `$XDG_STATE_HOME/ox/state.db`.
5. `$HOME/.local/state/ox/state.db`.

## JSON-RPC Methods

| Method           | Description                                                                                      |
| ---------------- | ------------------------------------------------------------------------------------------------ |
| `initialize`     | Stores optional `state_db_path` and returns a manifest advertising the `stats` command and hint. |
| `command/list`   | Returns `{ commands }` containing the `stats` command definition.                                |
| `command/invoke` | Parses `[day\|week\|month\|all]` (default `all`), queries `usage_events`, and returns Markdown.  |
| `shutdown`       | Replies `{}` and exits cleanly.                                                                  |

## `/stats` Output

Running `/stats [day|week|month|all]` aggregates rows from `usage_events` over the last 24 hours (`day`), 7 days (`week`), 30 days (`month`), or all recorded history (`all`). The plugin returns `mode: "markdown"` with a table listing per-model turns, input tokens, output tokens, cache read tokens, cache write tokens, and estimated USD cost (ordered by turns descending, then model name ascending), followed by a total row.

## Documentation

- [Official Plugins](../../docs/reference/extensions/official-plugins.md)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
