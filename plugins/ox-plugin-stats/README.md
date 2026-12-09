# `ox-plugin-stats`

Out-of-process `/stats` plugin for `oxide-code` (`ox`). It provides the `/stats` slash command over stdio NDJSON-RPC 2.0 by querying the host SQLite state database in read-only mode and advertises a static `stats_command` contextual TUI hint. `ox` auto-enables it under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`.

![/stats usage summary table rendered in the TUI](../../docs/assets/tui/stats-command.webp)

## Usage

Run `/stats [day|week|month|all]` in the TUI to view usage for the last 24 hours, 7 days, 30 days, or all time (default: `all`). The plugin opens the host SQLite state database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, returning an empty summary when the database file does not exist), aggregates rows from `usage_events`, and renders a Markdown table with per-model turns, input tokens, output tokens, cache read and write tokens, and estimated USD cost (ordered by turns descending, then model name ascending, followed by a total row).

## Configuration and State Database

`ox-plugin-stats` accepts no CLI flags or `[[plugins]].config` options. To opt out of auto-enablement, set `enabled = false` in `config.toml`:

```toml
[[plugins]]
name = "stats"
enabled = false
```

It resolves the SQLite database path in precedence order:

1. `context.state_db_path` passed in `command/invoke`.
2. `state_db_path` passed in `initialize`.
3. The `OX_STATE_DB` environment variable.
4. `$XDG_STATE_HOME/ox/state.db`.
5. `$HOME/.local/state/ox/state.db`.

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build '.#ox-plugin-stats'
```

## Documentation

- [Official Plugins](../../docs/reference/extensions/official-plugins.md)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
