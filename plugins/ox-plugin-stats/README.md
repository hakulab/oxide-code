# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It provides the `/stats` slash command over the [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md) by querying the host SQLite state database in read-only mode, and advertises a static `stats_command` contextual TUI hint.

![/stats usage summary table rendered in the TUI](../../docs/assets/plugins/stats-command.webp)

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build '.#ox-plugin-stats'
```

## Usage

Run `/stats [day|week|month|all]` in the TUI to view usage for the last 24 hours, 7 days, 30 days, or all time (default: `all`).

When `/stats` runs, `ox-plugin-stats`:

- Opens the host SQLite state database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`), returning an empty summary when the database file does not exist.
- Aggregates rows from `usage_events`, ordered by turns descending, then model name ascending, followed by a total row.
- Renders a Markdown table with per-model turns, input tokens, output tokens, cache read and write tokens, and estimated USD cost.

## State Database Resolution

`ox-plugin-stats` resolves the SQLite database path in precedence order (highest to lowest):

1. `context.state_db_path` passed in `command/invoke`.
2. `state_db_path` passed in `initialize`.
3. The `OX_STATE_DB` environment variable.
4. `$XDG_STATE_HOME/ox/state.db`.
5. `$HOME/.local/state/ox/state.db`.

## Configuration

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. It accepts no CLI flags or `[[plugins]].config` options. To opt out of auto-enablement, set `enabled = false` in `config.toml`:

```toml
[[plugins]]
name = "stats"
enabled = false
```
