# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It provides the `/stats` slash command over the [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md) by querying the host SQLite state database in read-only mode, returning a 4-tab interactive `PluginView` (`Overview`, `Models`, `Tools`, `Context`) alongside a Markdown fallback, and advertising a static `stats_command` contextual TUI hint.

![/stats Overview tab rendered in the TUI](../../docs/assets/plugins/stats-command.webp)

![/stats Context tab rendered in the TUI](../../docs/assets/plugins/stats-context.webp)

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build '.#ox-plugin-stats'
```

## Usage

Run `/stats [7d|30d|all] [--plain]` in the TUI to view usage for the last 7 days, 30 days (default), or all time. Legacy aliases (`day`, `today`, `week`, `month`, `all`) are also accepted. Pass `--plain` to omit the interactive `PluginView` and render only the Markdown summary table.

When `/stats` runs, `ox-plugin-stats`:

- Opens the host SQLite state database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`), returning an empty report when the database file does not exist and falling back cleanly on v1 schemas without `tool_events` or v2 usage columns.
- Aggregates `usage_events` and `tool_events` into overall KPIs (sessions, turns, tokens, cache hit rate, latency, output throughput, and estimated cost), a 24-week daily activity heatmap with streaks and peak day, per-model breakdowns, and per-tool breakdowns.
- Builds a 4-tab `PluginView` (`Overview`, `Models`, `Tools`, and `Context` from `context.session_context`) together with a Markdown fallback table for non-interactive hosts.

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
