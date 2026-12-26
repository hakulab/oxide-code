# ox-plugin-stats

`ox-plugin-stats` is the official usage statistics plugin for `oxide-code`. It receives turn and tool usage data over the [Plugin Protocol] and stores it in `$XDG_STATE_HOME/ox/stats.db` by default. The `/stats` command opens a tabbed fullscreen ANSI view in the [Plugin UI] shell with a Markdown fallback.

![/stats Overview tab rendered in the TUI](../../docs/assets/plugins/stats-command.webp)

![/stats Context tab rendered in the TUI](../../docs/assets/plugins/stats-context.webp)

![/stats report HTML analytics preview in light mode](../../docs/assets/plugins/stats-report-light.webp)

![/stats report HTML analytics preview in dark mode](../../docs/assets/plugins/stats-report-dark.webp)

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build '.#ox-plugin-stats'
```

The compiled Tailwind CSS v4 stylesheet (`assets/report.css`) is checked in so Rust builds need no Node or CSS toolchain. After editing `assets/report.input.css` (or adding new utility classes to `@source inline(...)` when updating `src/html.rs` / `src/html/*.rs`), rebuild it with:

```bash
./scripts/build-stats-css.nu
./scripts/build-stats-css.nu --check
```

To regenerate the deterministic light and dark HTML report previews in `docs/assets/plugins/` (requires Linux, Nix, and `python3` with Playwright and Chromium on `PATH`):

```bash
./scripts/render-stats-previews.nu
```

## Usage

Run `/stats [24h|7d|30d|90d|all|YYYY|YYYY-MM|YYYY-MM-DD..YYYY-MM-DD] [--plain]` in the TUI to view usage over rolling windows (24 hours, 7 days, 30 days by default, 90 days, or all time), calendar years, calendar months, or inclusive custom date ranges. Range shortcuts (`day`, `today`, `1d`, `week`, `month`, `quarter`) are also accepted. Pass `--plain` to omit the interactive ANSI view and render only the Markdown summary table.

Run `/stats report [range] [--format html|json|md] [--open]` to export an offline analytics report (`html` by default, with `markdown` accepted as an alias for `md`) and return a clickable `file://` URI. Pass `--open` with HTML reports to open the generated file in the default browser (`open` on macOS, `xdg-open` elsewhere). Launcher failures are reported as a non-fatal warning after the link.

Inside the fullscreen view:

- **Switch tabs**: Press `Tab`, press a tab's number, or click its header.
- **Change the time range**: Press `[` / `]`, press `f` / `t`, or click a filter pill. The `Context` tab always shows the active session.

When `/stats` runs, `ox-plugin-stats`:

- Opens its SQLite stats database in read-only mode, returning an empty report when the database file does not exist.
- Summarizes usage, active time, and estimated cost, breaks down activity by model, provider, project, subagent profile, and tool, and shows a 24-week activity heatmap with streaks, peak day, and local activity rhythm.
- Renders each tab as ANSI SGR lines using the host's viewport width, glyph capabilities, and theme slots. Non-interactive hosts can display the Markdown fallback table with per-model and total `Cache Hit` ratios.
- Populates the `Context` tab from the active session's context breakdown with a context window meter showing the health status badge, auto-compaction threshold marker, and session prompt-cache hit ratio. Below the meter, it renders a token breakdown table covering system instructions, skills, the MCP index, and compaction summary details, along with an actionable compaction notice.

When `/stats report` runs, `ox-plugin-stats`:

- For `--format html` (default), writes a single-file, zero-CDN HTML document with calendar-aware Wrapped (`YYYY`) and monthly (`YYYY-MM`) headers, inline CSS and JavaScript, inline SVG daily trend and local Activity Rhythm charts (hour of day and day of week), a keyboard-navigable 24-week activity heatmap, error and latency highlights, and sortable Model, Provider, Project, Subagent, and Tool tables.
- For `--format json`, writes a pretty-printed JSON document (`schema_version = 1`) containing range metadata, summary KPIs, breakdowns, subagent attribution, activity rhythm buckets, daily trends, heatmap entries, and tool metrics.
- For `--format md`, writes a GitHub Flavored Markdown report with Overview KPIs and Model, Provider, Project, Subagent, and Tool tables.
- Enforces private permissions (`0o700` report directory, `0o600` report file) via atomic writes.

## Stats Database Resolution

`ox-plugin-stats` lazily creates its SQLite database on the first recorded `TurnEnd` or `PostToolUse` hook event using WAL mode (`0o700` parent directory, `0o600` database file). It resolves the database path in precedence order (highest to lowest):

1. `config.db_path` configured under `[[plugins]].config`
2. The `OX_STATS_DB` environment variable
3. `$XDG_STATE_HOME/ox/stats.db` (falling back to `$HOME/.local/state/ox/stats.db`)

## Report Directory Resolution

`/stats report` resolves its output directory in precedence order (highest to lowest):

1. `config.report_dir` configured under `[[plugins]].config`
2. The `OX_STATS_REPORT_DIR` environment variable
3. `$XDG_STATE_HOME/ox/reports` (falling back to `$HOME/.local/state/ox/reports`)

## Configuration

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. Override the database path or HTML report directory via `[[plugins]].config`:

```toml title="config.toml"
[[plugins]]
name = "stats"
config = { db_path = "/path/to/stats.db", report_dir = "/path/to/reports" }
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads optional `config.db_path` and `config.report_dir`, then returns a plugin manifest advertising `capabilities.stats_summary`, the `/stats` command, `TurnEnd` and `PostToolUse` hook subscriptions, and the `stats_command` TUI hint.
- **`hook/invoke`**: Records turn usage on `TurnEnd` and tool execution data on `PostToolUse`.
- **`command/list`**: Returns `{ commands }` listing `/stats`.
- **`command/invoke`**: Parses `/stats` or `/stats report` arguments, resolves and queries the SQLite stats database, and returns `{ content, description, mode }` alongside an interactive `view` payload unless `--plain` or `report` is passed.
- **[`stats/summary`]**: Queries aggregated usage and spend read-only over the requested window and optional `session_id` / `project_root` filters without creating missing or uninitialized database files.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
[Plugin UI]: ../../docs/reference/plugins/ui.md
[`stats/summary`]: ../../docs/reference/plugins/methods.md#statssummary
