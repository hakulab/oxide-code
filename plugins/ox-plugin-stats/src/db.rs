//! Read-only SQLite state database path resolution and usage report queries.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use indoc::{formatdoc, indoc};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

const OX_STATE_DB_ENV: &str = "OX_STATE_DB";
pub(crate) const MS_PER_DAY: i64 = 86_400_000;
/// Number of calendar days included in the 24-week activity heatmap.
pub const HEATMAP_DAYS: usize = 168;

/// Supported time windows for `/stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsRange {
    /// Last 24 hours.
    Day,
    /// Last 7 days.
    Week,
    /// Last 30 days.
    Month,
    /// All recorded usage events.
    All,
}

impl StatsRange {
    /// Parses a `/stats` range token into a [`StatsRange`].
    ///
    /// An empty string defaults to [`StatsRange::Month`] (`30d`). Legacy aliases (`day`, `today`,
    /// `week`, `month`, `all`) are accepted alongside `7d` and `30d`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" | "today" | "1d" | "24h" => Ok(Self::Day),
            "week" | "7d" => Ok(Self::Week),
            "" | "month" | "30d" => Ok(Self::Month),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid range {other:?}: expected one of 7d, 30d, all (or aliases day, today, week, month)"
            )),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Day => "Last 24 Hours",
            Self::Week => "Last 7 Days",
            Self::Month => "Last 30 Days",
            Self::All => "All Time",
        }
    }

    pub(crate) fn filter_id(self) -> Option<&'static str> {
        match self {
            Self::Day => None,
            Self::Week => Some("7d"),
            Self::Month => Some("30d"),
            Self::All => Some("all"),
        }
    }

    pub(crate) fn since_ms(self, now_ms: i64) -> Option<i64> {
        match self {
            Self::Day => Some(now_ms.saturating_sub(MS_PER_DAY)),
            Self::Week => Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            Self::Month => Some(now_ms.saturating_sub(30 * MS_PER_DAY)),
            Self::All => None,
        }
    }
}

/// Aggregated usage statistics for a single model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsageSummary {
    /// Wire model identifier.
    pub model: String,
    /// Provider name recorded for this model.
    pub provider: String,
    /// Number of recorded turns.
    pub turns: u64,
    /// Share of total tokens (or turns when tokens are zero) as a percentage (`0.0..=100.0`).
    pub share_pct: f64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total reasoning tokens generated.
    pub reasoning_tokens: u64,
    /// Cache hit rate percentage (`cache_read / (input + cache_read + cache_write) * 100`).
    pub cache_hit_pct: Option<f64>,
    /// Mean turn duration in milliseconds, when duration telemetry is recorded.
    pub avg_duration_ms: Option<f64>,
    /// Output throughput in tokens per second (`output_tokens / (total_duration_ms / 1000.0)`).
    pub output_tps: Option<f64>,
    /// Total estimated cost in microdollars, when at least one turn was priced.
    pub cost_micros: Option<i64>,
}

impl ModelUsageSummary {
    /// Returns total tokens across input, output, cache read, and cache write buckets.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }
}

/// Aggregated usage statistics across all models for a time window.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct UsageSummary {
    /// Distinct non-null sessions observed in the window.
    pub sessions: u64,
    /// Total number of recorded turns.
    pub turns: u64,
    /// Number of recorded turns that ended in an error.
    pub error_turns: u64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total reasoning tokens generated.
    pub reasoning_tokens: u64,
    /// Total estimated cost in microdollars, when at least one turn was priced.
    pub cost_micros: Option<i64>,
    /// Mean turn duration in milliseconds, when duration telemetry is recorded.
    pub avg_duration_ms: Option<f64>,
    /// Mean time to first token in milliseconds, when TTFT telemetry is recorded.
    pub avg_ttft_ms: Option<f64>,
    /// Output throughput in tokens per second across the window.
    pub output_tps: Option<f64>,
    /// Cache hit rate percentage (`cache_read / (input + cache_read + cache_write) * 100`).
    pub cache_hit_pct: Option<f64>,
    /// Per-model breakdown sorted by total tokens desc, turns desc, and model asc.
    pub by_model: Vec<ModelUsageSummary>,
}

impl UsageSummary {
    /// Returns total tokens across input, output, cache read, and cache write buckets.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }
}

/// Single local calendar day entry in the 24-week activity heatmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyActivity {
    /// ISO-8601 local calendar date (`YYYY-MM-DD`).
    pub date: String,
    /// Total tokens recorded on this date.
    pub value: u64,
    /// Quantized visual intensity level (`0..=4`).
    pub level: u8,
}

/// Aggregated historical execution statistics for a single tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUsageSummary {
    /// Executed tool name.
    pub tool_name: String,
    /// Number of recorded invocations.
    pub calls: u64,
    /// Share of all tool calls as a percentage (`0.0..=100.0`).
    pub share_pct: f64,
    /// Number of invocations that returned an error.
    pub error_count: u64,
    /// Error rate percentage (`0.0..=100.0`).
    pub error_pct: f64,
    /// Mean execution duration in milliseconds, when recorded.
    pub avg_duration_ms: Option<f64>,
    /// Mean UTF-8 output byte size, when recorded.
    pub avg_output_bytes: Option<f64>,
}

/// Full SQLite report backing both the Markdown report and the 4-tab `PluginView`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StatsReport {
    /// Overall and per-model usage aggregates for the selected timeframe.
    pub usage: UsageSummary,
    /// Contiguous 168-day (24-week) daily token activity ending on today's local date.
    pub heatmap: Vec<DailyActivity>,
    /// Current consecutive active-day streak (counting through today or yesterday).
    pub current_streak_days: u64,
    /// Longest consecutive active-day streak recorded in the database.
    pub longest_streak_days: u64,
    /// Busiest local date and total tokens within the selected timeframe.
    pub peak_day: Option<(String, u64)>,
    /// Top model name and its share percentage within the selected timeframe.
    pub favorite_model: Option<(String, f64)>,
    /// Per-tool breakdown ordered by call count descending, then tool name ascending.
    pub tools: Vec<ToolUsageSummary>,
}

pub(crate) fn resolve_db_path(
    context_path: Option<&Path>,
    init_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = context_path {
        return Some(path.to_path_buf());
    }
    if let Some(path) = init_path {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(OX_STATE_DB_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_state_db_path()
}

fn default_state_db_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("ox").join("state.db"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("ox")
            .join("state.db"),
    )
}

/// Queries the SQLite state database at `db_path` for a complete [`StatsReport`] over `range`.
///
/// Missing database files and legacy v1 schemas (without `tool_events`, `reasoning_tokens`,
/// `ttft_ms`, or `is_error`) are handled gracefully without mutating the database.
pub fn query_stats_report(
    db_path: &Path,
    range: StatsRange,
    now_ms: i64,
) -> Result<StatsReport, rusqlite::Error> {
    if !db_path.exists() {
        return Ok(StatsReport::default());
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let since_ms = range.since_ms(now_ms);
    let mut report = StatsReport::default();

    if has_table(&conn, "usage_events")? {
        let cols = table_columns(&conn, "usage_events")?;
        report.usage = query_usage_summary(&conn, since_ms, &cols)?;
        report.favorite_model = report
            .usage
            .by_model
            .first()
            .map(|m| (m.model.clone(), m.share_pct));
        report.peak_day = query_peak_day(&conn, since_ms)?;
        let (heatmap, current_streak, longest_streak) = query_heatmap_and_streaks(&conn, now_ms)?;
        report.heatmap = heatmap;
        report.current_streak_days = current_streak;
        report.longest_streak_days = longest_streak;
    }

    if has_table(&conn, "tool_events")? {
        report.tools = query_tool_summary(&conn, since_ms)?;
    }

    Ok(report)
}

pub(crate) fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display percentages, token shares, and throughput rates tolerate f64 precision"
)]
pub(crate) fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

fn has_table(conn: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for col in rows {
        cols.insert(col?);
    }
    Ok(cols)
}

fn query_usage_summary(
    conn: &Connection,
    since_ms: Option<i64>,
    cols: &HashSet<String>,
) -> Result<UsageSummary, rusqlite::Error> {
    let reasoning_sum = if cols.contains("reasoning_tokens") {
        "COALESCE(SUM(reasoning_tokens), 0)"
    } else {
        "0"
    };
    let ttft_avg = if cols.contains("ttft_ms") {
        "AVG(ttft_ms)"
    } else {
        "NULL"
    };
    let error_sum = if cols.contains("is_error") {
        "COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0)"
    } else {
        "0"
    };

    let overall_sql = formatdoc! {"
        SELECT
            COUNT(DISTINCT session_id) AS sessions,
            COUNT(*) AS turns,
            {error_sum} AS error_turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            {reasoning_sum} AS reasoning_tokens,
            SUM(cost_micros) AS cost_micros,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms,
            AVG(duration_ms) AS avg_duration_ms,
            {ttft_avg} AS avg_ttft_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
    "};

    let mut summary = conn.query_row(&overall_sql, params![since_ms], |row| {
        let sessions = non_neg_u64(row.get(0)?);
        let turns = non_neg_u64(row.get(1)?);
        let error_turns = non_neg_u64(row.get(2)?);
        let input_tokens = non_neg_u64(row.get(3)?);
        let output_tokens = non_neg_u64(row.get(4)?);
        let cache_read_tokens = non_neg_u64(row.get(5)?);
        let cache_write_tokens = non_neg_u64(row.get(6)?);
        let reasoning_tokens = non_neg_u64(row.get(7)?);
        let cost_micros: Option<i64> = row.get(8)?;
        let timed_output_tokens = non_neg_u64(row.get(9)?);
        let total_duration_ms = non_neg_u64(row.get(10)?);
        let avg_duration_ms: Option<f64> = row.get(11)?;
        let avg_ttft_ms: Option<f64> = row.get(12)?;

        Ok(UsageSummary {
            sessions,
            turns,
            error_turns,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cost_micros,
            avg_duration_ms,
            avg_ttft_ms,
            output_tps: compute_output_tps(timed_output_tokens, total_duration_ms),
            cache_hit_pct: compute_cache_hit_pct(
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
            by_model: Vec::new(),
        })
    })?;

    if summary.turns > 0 {
        summary.by_model = query_model_summaries(
            conn,
            since_ms,
            reasoning_sum,
            summary.total_tokens(),
            summary.turns,
        )?;
    }

    Ok(summary)
}

fn query_model_summaries(
    conn: &Connection,
    since_ms: Option<i64>,
    reasoning_sum: &str,
    total_tokens: u64,
    total_turns: u64,
) -> Result<Vec<ModelUsageSummary>, rusqlite::Error> {
    let model_sql = formatdoc! {"
        SELECT
            model,
            provider,
            COUNT(*) AS turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            {reasoning_sum} AS reasoning_tokens,
            SUM(cost_micros) AS cost_micros,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms,
            AVG(duration_ms) AS avg_duration_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY model, provider
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            model ASC,
            provider ASC
    "};

    let mut stmt = conn.prepare(&model_sql)?;
    let rows = stmt.query_map(params![since_ms], |row| {
        let model: String = row.get(0)?;
        let provider: String = row.get(1)?;
        let turns = non_neg_u64(row.get(2)?);
        let input_tokens = non_neg_u64(row.get(3)?);
        let output_tokens = non_neg_u64(row.get(4)?);
        let cache_read_tokens = non_neg_u64(row.get(5)?);
        let cache_write_tokens = non_neg_u64(row.get(6)?);
        let reasoning_tokens = non_neg_u64(row.get(7)?);
        let cost_micros: Option<i64> = row.get(8)?;
        let timed_output_tokens = non_neg_u64(row.get(9)?);
        let model_duration_ms = non_neg_u64(row.get(10)?);
        let avg_duration_ms: Option<f64> = row.get(11)?;

        let model_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let share_pct = if total_tokens > 0 {
            (u64_to_f64(model_tokens) / u64_to_f64(total_tokens)) * 100.0
        } else if total_turns > 0 {
            (u64_to_f64(turns) / u64_to_f64(total_turns)) * 100.0
        } else {
            0.0
        };

        Ok(ModelUsageSummary {
            model,
            provider,
            turns,
            share_pct,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cache_hit_pct: compute_cache_hit_pct(
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
            avg_duration_ms,
            output_tps: compute_output_tps(timed_output_tokens, model_duration_ms),
            cost_micros,
        })
    })?;

    let mut models = Vec::new();
    for row in rows {
        models.push(row?);
    }
    Ok(models)
}

fn query_peak_day(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<Option<(String, u64)>, rusqlite::Error> {
    conn.query_row(
        indoc! {"
            SELECT
                date(ts_ms / 1000, 'unixepoch', 'localtime') AS day,
                COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0) AS tokens
            FROM usage_events
            WHERE (?1 IS NULL OR ts_ms >= ?1)
            GROUP BY day
            ORDER BY tokens DESC, day DESC
            LIMIT 1
        "},
        params![since_ms],
        |row| {
            let day: Option<String> = row.get(0)?;
            let tokens = non_neg_u64(row.get(1)?);
            Ok(day.map(|d| (d, tokens)))
        },
    )
    .optional()
    .map(Option::flatten)
}

fn query_heatmap_and_streaks(
    conn: &Connection,
    now_ms: i64,
) -> Result<(Vec<DailyActivity>, u64, u64), rusqlite::Error> {
    let today_str: String = conn.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime')",
        params![now_ms],
        |row| row.get(0),
    )?;
    let Some(today_epoch) = parse_ymd_to_days(&today_str) else {
        return Ok((Vec::new(), 0, 0));
    };

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            date(ts_ms / 1000, 'unixepoch', 'localtime') AS day,
            COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0) AS tokens
        FROM usage_events
        GROUP BY day
        ORDER BY day ASC
    "})?;

    let mut tokens_by_day: HashMap<i64, u64> = HashMap::new();
    let mut active_days: Vec<i64> = Vec::new();
    let rows = stmt.query_map([], |row| {
        let day: Option<String> = row.get(0)?;
        let tokens = non_neg_u64(row.get(1)?);
        Ok((day, tokens))
    })?;

    for row in rows {
        let (day_opt, tokens) = row?;
        if let Some(day_str) = day_opt
            && let Some(epoch_day) = parse_ymd_to_days(&day_str)
        {
            tokens_by_day.insert(epoch_day, tokens);
            active_days.push(epoch_day);
        }
    }

    let (current_streak, longest_streak) = compute_streaks(&active_days, today_epoch);
    let heatmap = build_heatmap(&tokens_by_day, today_epoch);

    Ok((heatmap, current_streak, longest_streak))
}

fn query_tool_summary(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<Vec<ToolUsageSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            tool_name,
            COUNT(*) AS calls,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_count,
            AVG(duration_ms) AS avg_duration_ms,
            AVG(output_bytes) AS avg_output_bytes
        FROM tool_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY tool_name
        ORDER BY calls DESC, tool_name ASC
    "})?;

    let mut raw_rows = Vec::new();
    let mut total_calls: u64 = 0;
    let rows = stmt.query_map(params![since_ms], |row| {
        let tool_name: String = row.get(0)?;
        let calls = non_neg_u64(row.get(1)?);
        let error_count = non_neg_u64(row.get(2)?);
        let avg_duration_ms: Option<f64> = row.get(3)?;
        let avg_output_bytes: Option<f64> = row.get(4)?;
        Ok((
            tool_name,
            calls,
            error_count,
            avg_duration_ms,
            avg_output_bytes,
        ))
    })?;

    for row in rows {
        let entry = row?;
        total_calls = total_calls.saturating_add(entry.1);
        raw_rows.push(entry);
    }

    Ok(raw_rows
        .into_iter()
        .map(
            |(tool_name, calls, error_count, avg_duration_ms, avg_output_bytes)| {
                let share_pct = if total_calls > 0 {
                    (u64_to_f64(calls) / u64_to_f64(total_calls)) * 100.0
                } else {
                    0.0
                };
                let error_pct = if calls > 0 {
                    (u64_to_f64(error_count) / u64_to_f64(calls)) * 100.0
                } else {
                    0.0
                };
                ToolUsageSummary {
                    tool_name,
                    calls,
                    share_pct,
                    error_count,
                    error_pct,
                    avg_duration_ms,
                    avg_output_bytes,
                }
            },
        )
        .collect())
}

fn non_neg_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn compute_cache_hit_pct(
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> Option<f64> {
    let denom = input_tokens
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    if denom == 0 {
        None
    } else {
        Some((u64_to_f64(cache_read_tokens) / u64_to_f64(denom)) * 100.0)
    }
}

fn compute_output_tps(output_tokens: u64, total_duration_ms: u64) -> Option<f64> {
    if total_duration_ms == 0 {
        None
    } else {
        Some(u64_to_f64(output_tokens) / (u64_to_f64(total_duration_ms) / 1000.0))
    }
}

fn build_heatmap(tokens_by_day: &HashMap<i64, u64>, today_epoch: i64) -> Vec<DailyActivity> {
    let span = i64::try_from(HEATMAP_DAYS).expect("HEATMAP_DAYS fits in i64");
    let start_epoch = today_epoch - (span - 1);

    let raw_days: Vec<(i64, u64)> = (start_epoch..=today_epoch)
        .map(|day| (day, tokens_by_day.get(&day).copied().unwrap_or(0)))
        .collect();

    let mut non_zero: Vec<u64> = raw_days
        .iter()
        .map(|&(_, value)| value)
        .filter(|&v| v > 0)
        .collect();
    non_zero.sort_unstable();

    raw_days
        .into_iter()
        .map(|(epoch_day, value)| DailyActivity {
            date: format_days_to_ymd(epoch_day),
            value,
            level: quantize_intensity(value, &non_zero),
        })
        .collect()
}

fn quantize_intensity(value: u64, sorted_non_zero: &[u64]) -> u8 {
    if value == 0 || sorted_non_zero.is_empty() {
        return 0;
    }

    if sorted_non_zero.len() >= 4 {
        let last = sorted_non_zero.len() - 1;
        let p25 = sorted_non_zero[last / 4];
        let p50 = sorted_non_zero[last / 2];
        let p75 = sorted_non_zero[(last * 3) / 4];
        if value <= p25 {
            1
        } else if value <= p50 {
            2
        } else if value <= p75 {
            3
        } else {
            4
        }
    } else {
        let max_val = sorted_non_zero[sorted_non_zero.len() - 1];
        let ratio = u64_to_f64(value) / u64_to_f64(max_val);
        if ratio <= 0.25 {
            1
        } else if ratio <= 0.50 {
            2
        } else if ratio <= 0.75 {
            3
        } else {
            4
        }
    }
}

fn compute_streaks(sorted_active_days: &[i64], today_epoch: i64) -> (u64, u64) {
    if sorted_active_days.is_empty() {
        return (0, 0);
    }

    let mut longest: u64 = 1;
    let mut run: u64 = 1;
    for pair in sorted_active_days.windows(2) {
        if pair[1] == pair[0] + 1 {
            run = run.saturating_add(1);
            longest = longest.max(run);
        } else if pair[1] > pair[0] + 1 {
            run = 1;
        }
    }

    let active_set: HashSet<i64> = sorted_active_days.iter().copied().collect();
    let start = if active_set.contains(&today_epoch) {
        Some(today_epoch)
    } else if active_set.contains(&(today_epoch - 1)) {
        Some(today_epoch - 1)
    } else {
        None
    };

    let mut current: u64 = 0;
    if let Some(mut cursor) = start {
        while active_set.contains(&cursor) {
            current = current.saturating_add(1);
            cursor -= 1;
        }
    }

    (current, longest)
}

fn parse_ymd_to_days(ymd: &str) -> Option<i64> {
    let mut parts = ymd.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (inverse of [`days_from_civil`]).
fn format_days_to_ymd(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_core::state::{StateStore, ToolEvent, UsageEvent};
    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::{
        HEATMAP_DAYS, MS_PER_DAY, StatsRange, StatsReport, compute_streaks, format_days_to_ymd,
        parse_ymd_to_days, quantize_intensity, query_stats_report,
    };

    #[test]
    fn parse_range_accepts_new_and_legacy_values_and_rejects_unknown() {
        assert_eq!(StatsRange::parse(""), Ok(StatsRange::Month));
        assert_eq!(StatsRange::parse("30d"), Ok(StatsRange::Month));
        assert_eq!(StatsRange::parse("month"), Ok(StatsRange::Month));
        assert_eq!(StatsRange::parse("7d"), Ok(StatsRange::Week));
        assert_eq!(StatsRange::parse(" week "), Ok(StatsRange::Week));
        assert_eq!(StatsRange::parse("all"), Ok(StatsRange::All));
        assert_eq!(StatsRange::parse("DAY"), Ok(StatsRange::Day));
        assert_eq!(StatsRange::parse("today"), Ok(StatsRange::Day));
        assert!(StatsRange::parse("year").is_err());
    }

    #[test]
    fn query_stats_report_returns_default_when_db_missing() {
        let dir = TempDir::new().expect("tempdir should be created");
        let missing = dir.path().join("does-not-exist.db");

        let report = query_stats_report(&missing, StatsRange::Month, 1_700_000_000_000)
            .expect("missing DB should return default");
        assert_eq!(report, StatsReport::default());
    }

    #[test]
    fn civil_date_roundtrip_handles_leap_years_and_boundaries() {
        for date in [
            "1970-01-01",
            "2024-02-29",
            "2024-03-01",
            "2025-12-31",
            "2026-01-01",
        ] {
            let days = parse_ymd_to_days(date).expect("valid date should parse");
            assert_eq!(format_days_to_ymd(days), date);
        }
        assert!(parse_ymd_to_days("not-a-date").is_none());
    }

    #[test]
    fn streaks_count_consecutive_days_and_allow_yesterday_anchor() {
        let today = parse_ymd_to_days("2026-06-10").expect("date should parse");
        let days = vec![
            today - 10,
            today - 9,
            today - 8,
            today - 7,
            today - 2,
            today - 1,
        ];
        assert_eq!(compute_streaks(&days, today), (2, 4));

        let broken = vec![today - 5, today - 4];
        assert_eq!(compute_streaks(&broken, today), (0, 2));
        assert_eq!(compute_streaks(&[], today), (0, 0));
    }

    #[test]
    fn quantize_intensity_handles_sparse_and_quartile_distributions() {
        assert_eq!(quantize_intensity(0, &[10, 20, 30, 40]), 0);
        assert_eq!(quantize_intensity(10, &[10, 20, 30, 40]), 1);
        assert_eq!(quantize_intensity(20, &[10, 20, 30, 40]), 2);
        assert_eq!(quantize_intensity(30, &[10, 20, 30, 40]), 3);
        assert_eq!(quantize_intensity(40, &[10, 20, 30, 40]), 4);

        assert_eq!(quantize_intensity(25, &[25, 100]), 1);
        assert_eq!(quantize_intensity(100, &[25, 100]), 4);
    }

    fn seed_v2_store(now_ms: i64) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("state.db");
        let store = StateStore::open(&db_path).expect("state store should open");

        store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - 1_000,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_tokens: 3_000,
                cache_write_tokens: 0,
                reasoning_tokens: 100,
                cost_micros: Some(15_000),
                duration_ms: Some(2_000),
                ttft_ms: Some(200),
                is_error: false,
            })
            .expect("usage event 1 should record");

        store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - MS_PER_DAY,
                session_id: Some("s2".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model-alt".to_owned(),
                input_tokens: 500,
                output_tokens: 500,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: None,
                duration_ms: Some(3_000),
                ttft_ms: Some(400),
                is_error: true,
            })
            .expect("usage event 2 should record");

        for (offset, name, is_error, duration_ms, output_bytes) in [
            (500, "read", false, 20, 1_024),
            (400, "bash", true, 100, 256),
            (300, "read", false, 40, 2_048),
        ] {
            store
                .record_tool_event(&ToolEvent {
                    ts_ms: now_ms - offset,
                    session_id: Some("s1".to_owned()),
                    tool_name: name.to_owned(),
                    is_error,
                    duration_ms: Some(duration_ms),
                    output_bytes: Some(output_bytes),
                })
                .expect("tool event should record");
        }

        (dir, db_path)
    }

    #[test]
    fn query_stats_report_aggregates_v2_usage_and_tool_events() {
        let now_ms = 1_750_000_000_000;
        let (_dir, db_path) = seed_v2_store(now_ms);

        let report = query_stats_report(&db_path, StatsRange::Week, now_ms)
            .expect("report query should succeed");

        assert_eq!(report.usage.sessions, 2);
        assert_eq!(report.usage.turns, 2);
        assert_eq!(report.usage.error_turns, 1);
        assert_eq!(report.usage.input_tokens, 1_500);
        assert_eq!(report.usage.output_tokens, 1_000);
        assert_eq!(report.usage.cache_read_tokens, 3_000);
        assert_eq!(report.usage.reasoning_tokens, 100);
        assert_eq!(report.usage.cost_micros, Some(15_000));
        assert_eq!(report.usage.avg_duration_ms, Some(2_500.0));
        assert_eq!(report.usage.avg_ttft_ms, Some(300.0));
        assert!((report.usage.output_tps.expect("tps should be present") - 200.0).abs() < 1e-6);
        assert!(
            (report
                .usage
                .cache_hit_pct
                .expect("cache hit pct should be present")
                - (3_000.0 / 4_500.0) * 100.0)
                .abs()
                < 1e-6
        );

        assert_eq!(report.usage.by_model.len(), 2);
        assert_eq!(report.usage.by_model[0].model, "test-model");
        assert_eq!(report.usage.by_model[1].model, "test-model-alt");
        assert_eq!(
            report.favorite_model.as_ref().map(|(m, _)| m.as_str()),
            Some("test-model")
        );

        assert_eq!(report.heatmap.len(), HEATMAP_DAYS);
        assert!(report.current_streak_days >= 2);
        assert!(report.longest_streak_days >= 2);
        assert!(report.peak_day.is_some());

        assert_eq!(report.tools.len(), 2);
        assert_eq!(report.tools[0].tool_name, "read");
        assert_eq!(report.tools[0].calls, 2);
        assert_eq!(report.tools[0].error_count, 0);
        assert_eq!(report.tools[0].avg_duration_ms, Some(30.0));
        assert_eq!(report.tools[0].avg_output_bytes, Some(1_536.0));
        assert_eq!(report.tools[1].tool_name, "bash");
        assert_eq!(report.tools[1].calls, 1);
        assert_eq!(report.tools[1].error_count, 1);
        assert!((report.tools[1].error_pct - 100.0).abs() < 1e-6);
    }

    #[test]
    fn query_stats_report_handles_legacy_v1_schema_without_v2_columns_or_tool_events() {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("legacy-v1.db");
        let conn = Connection::open(&db_path).expect("sqlite db should open");
        let now_ms = 1_750_000_000_000_i64;

        conn.execute_batch(indoc! {"
            CREATE TABLE usage_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms INTEGER NOT NULL,
                session_id TEXT,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                cost_micros INTEGER,
                duration_ms INTEGER
            );
            PRAGMA user_version = 1;
        "})
            .expect("v1 schema should initialize");

        conn.execute(
            indoc! {"
                INSERT INTO usage_events (ts_ms, session_id, provider, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_micros, duration_ms)
                VALUES (?1, 's1', 'test-provider', 'test-model', 400, 200, 100, 0, NULL, 1000)
            "},
            [now_ms - 5_000],
        )
        .expect("v1 row should insert");
        drop(conn);

        let report = query_stats_report(&db_path, StatsRange::All, now_ms)
            .expect("v1 report should succeed");

        assert_eq!(report.usage.turns, 1);
        assert_eq!(report.usage.sessions, 1);
        assert_eq!(report.usage.error_turns, 0);
        assert_eq!(report.usage.reasoning_tokens, 0);
        assert_eq!(report.usage.avg_ttft_ms, None);
        assert_eq!(report.usage.cost_micros, None);
        assert_eq!(report.tools, Vec::new());
        assert_eq!(report.heatmap.len(), HEATMAP_DAYS);
    }

    #[test]
    fn query_stats_report_excludes_rows_without_duration_from_output_tps() {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("mixed-timing.db");
        let store = StateStore::open(&db_path).expect("state store should open");
        let now_ms = 1_750_000_000_000;

        store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - 2_000,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens: 100,
                output_tokens: 200,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: None,
                duration_ms: Some(2_000),
                ttft_ms: None,
                is_error: false,
            })
            .expect("timed usage event should record");

        store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - 1_000,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens: 100,
                output_tokens: 10_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: None,
                duration_ms: None,
                ttft_ms: None,
                is_error: false,
            })
            .expect("usage event without duration should record");

        let report = query_stats_report(&db_path, StatsRange::All, now_ms)
            .expect("mixed-timing report should succeed");

        assert_eq!(report.usage.output_tokens, 10_200);
        assert!((report.usage.output_tps.expect("overall tps") - 100.0).abs() < 1e-6);
        assert!((report.usage.by_model[0].output_tps.expect("model tps") - 100.0).abs() < 1e-6);
    }
}
