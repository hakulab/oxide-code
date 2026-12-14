# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It provides the `/stats` slash command over the [Plugin Protocol] by querying the host SQLite state database in read-only mode, rendering a 4-tab ANSI fullscreen view (`Overview`, `Models`, `Tools`, `Context`) for the [Plugin UI] shell alongside a Markdown fallback, and advertising a static `stats_command` contextual TUI hint.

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

- Opens the host SQLite state database in read-only mode (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`), returning an empty report when the database file does not exist.
- Aggregates `usage_events` and `tool_events` into overall KPIs (sessions, turns, tokens, cache hit rate, latency, output throughput, and estimated cost), a 24-week daily activity heatmap with streaks and peak day, per-model breakdowns, and per-tool breakdowns.
- Renders pre-formatted ANSI SGR lines with `ratatui` widgets and `ox-tui-ansi` sized to `context.render`'s viewport width, glyph capabilities, and theme slots, returning a 4-tab view payload alongside a Markdown fallback table with per-model and total `Cache Hit` ratios for non-interactive hosts.
- Populates the `Context` tab from `context.session_context` with a context window meter showing the health status badge, auto-compaction threshold marker, and session prompt-cache hit ratio. Below the meter, it renders a token breakdown table covering system instructions, skills, the MCP index, and compaction summary details, along with an actionable compaction notice.

## State Database Resolution

`ox-plugin-stats` resolves the SQLite database path in precedence order (highest to lowest):

1. `context.state_db_path` passed in `command/invoke`
2. `state_db_path` passed in `initialize`
3. The `OX_STATE_DB` environment variable
4. `$XDG_STATE_HOME/ox/state.db`
5. `$HOME/.local/state/ox/state.db`

## Configuration

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. It accepts no CLI flags or `[[plugins]].config` options. See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Records any host-provided `state_db_path` and returns a `PluginManifest` advertising the `/stats` command and the `stats_command` TUI hint.
- **`command/list`**: Returns `{ commands }` listing `/stats`.
- **`command/invoke`**: Parses `/stats` arguments, resolves and queries the SQLite state database, and returns `{ content, description, mode }` alongside an interactive `view` payload unless `--plain` is passed.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/extensions/plugin-protocol.md
[Plugin UI]: ../../docs/reference/extensions/plugin-ui.md
