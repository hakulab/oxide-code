# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It receives turn and tool usage data over the [Plugin Protocol] and stores it in `$XDG_STATE_HOME/ox/stats.db` by default. The `/stats` command opens a tabbed fullscreen ANSI view in the [Plugin UI] shell with a Markdown fallback.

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

- **Switch tabs**: Press `Tab`, press a tab's number, or click its header.
- **Change the time range**: Press `[` / `]`, press `f` / `t`, or click a filter pill. The `Context` tab always shows the active session.

When `/stats` runs, `ox-plugin-stats`:

- Opens its SQLite stats database in read-only mode, returning an empty report when the database file does not exist.
- Summarizes usage and estimated cost, breaks down activity by model and tool, and shows a 24-week activity heatmap with streaks and peak day.
- Renders each tab as ANSI SGR lines using the host's viewport width, glyph capabilities, and theme slots. Non-interactive hosts can display the Markdown fallback table with per-model and total `Cache Hit` ratios.
- Populates the `Context` tab from the active session's context breakdown with a context window meter showing the health status badge, auto-compaction threshold marker, and session prompt-cache hit ratio. Below the meter, it renders a token breakdown table covering system instructions, skills, the MCP index, and compaction summary details, along with an actionable compaction notice.

## Stats Database Resolution

`ox-plugin-stats` lazily creates its SQLite database on the first recorded `TurnEnd` or `PostToolUse` hook event using WAL mode (`0o700` parent directory, `0o600` database file). It resolves the database path in precedence order (highest to lowest):

1. `config.db_path` configured under `[[plugins]].config`
2. The `OX_STATS_DB` environment variable
3. `$XDG_STATE_HOME/ox/stats.db` (falling back to `$HOME/.local/state/ox/stats.db`)

## Configuration

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. Override the database path via `[[plugins]].config`:

```toml title="config.toml"
[[plugins]]
name = "stats"
config = { db_path = "/path/to/stats.db" }
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads optional `config.db_path` and returns a plugin manifest advertising the `/stats` command, `TurnEnd` and `PostToolUse` hook subscriptions, and the `stats_command` TUI hint.
- **`hook/invoke`**: Records turn usage on `TurnEnd` and tool execution data on `PostToolUse`.
- **`command/list`**: Returns `{ commands }` listing `/stats`.
- **`command/invoke`**: Parses `/stats` arguments, resolves and queries the SQLite stats database, and returns `{ content, description, mode }` alongside an interactive `view` payload unless `--plain` is passed.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
[Plugin UI]: ../../docs/reference/plugins/ui.md
