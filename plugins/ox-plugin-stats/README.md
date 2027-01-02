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

| Command                                                    | Description                                                                                                              |
| ---------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `/stats [range] [--sort <key>] [--plain]`                  | View usage over a rolling window (`30d` default), calendar year (`YYYY`), month (`YYYY-MM`), or `YYYY-MM-DD..YYYY-MM-DD` |
| `/stats report [range] [--format html\|json\|md] [--open]` | Export an offline analytics report (`html` default, `markdown` alias for `md`) and return a clickable `file://` URI      |

Range shortcuts accept `24h`, `7d`, `30d`, `90d`, `all`, `day`, `today`, `1d`, `week`, `month`, and `quarter`. Pass `--plain` to render only the Markdown summary table without opening the interactive ANSI view. Pass `--open` with HTML reports to open the generated file in the default browser (`open` on macOS, `xdg-open` elsewhere), reporting launcher failures as a non-fatal warning after the link.

Inside the fullscreen view:

- **Switch tabs**: Press `Tab`, press a tab's number, or click its header.
- **Change the time range**: Press `[` / `]`, press `f` / `t`, or click a filter pill. The `Context` tab always shows the active session.
- **Inspect activity days**: Click any cell in the Overview 24-week heatmap to show that date's token, cost, session, and turn summary in the footer notice.
- **Sort breakdown tables**: Click a column header in the Models, Providers, Projects, or Tools table (or pass `--sort <key>` with one of `name`, `tokens`, `turns`, `in`, `out`, `cache`, `tps`, `cost`, `sessions`, `active`, `calls`, `errors`, `duration`, or `output`) to re-invoke `/stats` sorted by that column.

When `/stats` runs, `ox-plugin-stats`:

- Opens its SQLite stats database in read-only mode, returning an empty report when the database file does not exist.
- Summarizes usage, active time, and estimated cost by model, provider, project, subagent profile, and tool, plus a 24-week activity heatmap with streaks, peak day, and local activity rhythm.
- Renders each tab as ANSI SGR lines using the host's viewport width, glyph capabilities, and theme slots, with a Markdown fallback table showing per-model and total `Cache Hit` ratios.
- Populates the `Context` tab from the active session with a context window meter (health badge, auto-compaction threshold marker, and cache hit ratio), a token breakdown table, and an actionable compaction notice.

When `/stats report` runs, `ox-plugin-stats` writes atomically with private permissions (`0o700` directory, `0o600` file):

| Format | Output                                                                                                                                                               |
| ------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `html` | Single-file, zero-CDN HTML with inline CSS / JS, Wrapped (`YYYY`) and monthly (`YYYY-MM`) headers, SVG trend and rhythm charts, 24-week heatmap, and sortable tables |
| `json` | Pretty-printed JSON (`schema_version = 1`) with range metadata, KPIs, breakdowns, subagent attribution, activity rhythm, daily trends, heatmap, and tool metrics     |
| `md`   | GitHub Flavored Markdown report with Overview KPIs and Model, Provider, Project, Subagent, and Tool tables                                                           |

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

`ox` auto-enables `ox-plugin-stats` under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`. Override the database path or report export directory via `[[plugins]].config`:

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
- **[`stats/summary`][stats-summary]**: Queries aggregated usage and spend read-only over the requested window and optional `session_id` / `project_root` filters without creating missing or uninitialized database files.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
[Plugin UI]: ../../docs/reference/plugins/ui.md
[stats-summary]: ../../docs/reference/plugins/methods.md#statssummary
