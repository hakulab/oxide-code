# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It subscribes to `TurnEnd` and `PostToolUse` lifecycle hooks over the [Plugin Protocol] to record turn usage and tool execution telemetry into `$XDG_STATE_HOME/ox/stats.db`, and provides the `/stats` slash command rendering a 4-tab ANSI fullscreen view (`Overview`, `Models`, `Tools`, `Context`) for the [Plugin UI] shell alongside a Markdown fallback and a static `stats_command` contextual TUI hint.

![/stats Overview tab rendered in the TUI](../../docs/assets/plugins/stats-command.webp)

![/stats Context tab rendered in the TUI](../../docs/assets/plugins/stats-context.webp)

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build '.#ox-plugin-stats'
```

## Usage

Run `/stats [24h|7d|30d|all] [--plain]` in the TUI to view usage for the last 24 hours, 7 days, 30 days (default), or all time. Range shortcuts (`day`, `today`, `1d`, `week`, `month`) are also accepted. Pass `--plain` to omit the interactive ANSI view and render only the Markdown summary table.

Inside the fullscreen view:

- **Switch tabs**: Press `Tab` or `1`-`4`, or click a tab header.
- **Cycle timeframe filters**: On `Overview`, `Models`, and `Tools`, press `[` / `]`, press `f` / `t`, or click a filter pill to switch between `24h`, `7d`, `30d`, and `All`.

When `/stats` runs, `ox-plugin-stats`:

- Opens its SQLite stats database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`), returning an empty report when the database file does not exist.
- Aggregates `usage_events` and `tool_events` into overall KPIs (sessions, turns, tokens, cache hit rate, latency, output throughput, and estimated cost), a 24-week daily activity heatmap with streaks and peak day, per-model breakdowns, and per-tool breakdowns.
- Renders pre-formatted ANSI SGR lines with `ratatui` widgets and `ox-tui-ansi` sized to `context.render`'s viewport width, glyph capabilities, and theme slots, returning a 4-tab view payload alongside a Markdown fallback table with per-model and total `Cache Hit` ratios for non-interactive hosts.
- Populates the `Context` tab from `context.session_context` with a context window meter showing the health status badge, auto-compaction threshold marker, and session prompt-cache hit ratio. Below the meter, it renders a token breakdown table covering system instructions, skills, the MCP index, and compaction summary details, along with an actionable compaction notice.

## Stats Database Resolution

`ox-plugin-stats` lazily creates its SQLite database on the first recorded `TurnEnd` or `PostToolUse` hook event using WAL mode (`0o700` parent directory, `0o600` database file). It resolves the database path in precedence order (highest to lowest):

1. `config.db_path` configured under `[[plugins]].config`
2. The `OX_STATS_DB` environment variable
3. `$XDG_STATE_HOME/ox/stats.db` (falling back to `$HOME/.local/state/ox/stats.db`)

## Configuration

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. Override the database path via `[[plugins]].config`:

```toml
[[plugins]]
name = "stats"
config = { db_path = "/path/to/stats.db" }
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads optional `config.db_path` and returns a `PluginManifest` advertising the `/stats` command, `TurnEnd` and `PostToolUse` hook subscriptions, and the `stats_command` TUI hint.
- **`hook/invoke`**: Lazily opens `stats.db` and records `TurnEnd` telemetry into `usage_events` and `PostToolUse` telemetry into `tool_events`.
- **`command/list`**: Returns `{ commands }` listing `/stats`.
- **`command/invoke`**: Parses `/stats` arguments, resolves and queries the SQLite stats database, and returns `{ content, description, mode }` alongside an interactive `view` payload unless `--plain` is passed.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/extensions/plugin-protocol.md
[Plugin UI]: ../../docs/reference/extensions/plugin-ui.md
