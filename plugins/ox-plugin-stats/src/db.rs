//! SQLite stats database (`$XDG_STATE_HOME/ox/stats.db`) store and usage report queries.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indoc::indoc;
use jiff::Span;
use jiff::civil::{Date, date};
use ox_sys::{fs as ox_fs, xdg};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use thiserror::Error;

const OX_STATS_DB_ENV: &str = "OX_STATS_DB";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Highest SQLite schema version supported by [`StatsStore`].
pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub(crate) const MS_PER_DAY: i64 = 86_400_000;
/// Number of calendar days included in the 24-week activity heatmap.
pub const HEATMAP_DAYS: usize = 168;

/// Errors produced while opening or writing to a [`StatsStore`].
#[derive(Debug, Error)]
pub enum StatsDbError {
    /// Failed to prepare the database directory or file permissions.
    #[error("failed to prepare store path {path}: {source}")]
    Io {
        /// Filesystem path involved in the failed operation.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Database schema version is newer than this binary supports.
    #[error("unsupported stats schema version {version} (max supported: {max_supported})")]
    UnsupportedSchemaVersion {
        /// Schema version read from `PRAGMA user_version`.
        version: u32,
        /// Highest schema version supported by this build.
        max_supported: u32,
    },
    /// Underlying SQLite error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// A single recorded model turn usage event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEvent {
    /// Event timestamp in Unix epoch milliseconds.
    pub ts_ms: i64,
    /// Optional session identifier associated with the turn.
    pub session_id: Option<String>,
    /// Provider name (for example `anthropic`, `google`, or `openai`).
    pub provider: String,
    /// Wire model identifier.
    pub model: String,
    /// Input / prompt tokens consumed.
    pub input_tokens: u64,
    /// Output / candidate tokens generated.
    pub output_tokens: u64,
    /// Prompt tokens served from provider cache.
    pub cache_read_tokens: u64,
    /// Prompt tokens written into provider cache.
    pub cache_write_tokens: u64,
    /// Reasoning / thought tokens generated, if reported separately.
    pub reasoning_tokens: u64,
    /// Optional estimated cost in microdollars (`1e-6` USD).
    pub cost_micros: Option<i64>,
    /// Optional turn duration in milliseconds.
    pub duration_ms: Option<i64>,
    /// Optional time to first token in milliseconds.
    pub ttft_ms: Option<i64>,
    /// Whether the turn ended in an error.
    pub is_error: bool,
}

/// A single recorded tool execution event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEvent {
    /// Event timestamp in Unix epoch milliseconds.
    pub ts_ms: i64,
    /// Optional session identifier associated with the tool invocation.
    pub session_id: Option<String>,
    /// Executed tool name.
    pub tool_name: String,
    /// Whether the tool invocation returned an error.
    pub is_error: bool,
    /// Optional tool execution duration in milliseconds.
    pub duration_ms: Option<i64>,
    /// Optional UTF-8 byte length of the tool output.
    pub output_bytes: Option<i64>,
}

/// SQLite-backed telemetry store owned by `ox-plugin-stats`.
#[derive(Debug)]
pub struct StatsStore {
    conn: Connection,
}

impl StatsStore {
    /// Opens or creates a SQLite stats store at `path`, creating missing parent directories with
    /// `0o700` permissions, enabling WAL mode, and enforcing `0o600` permissions on the database
    /// file and sidecars.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StatsDbError> {
        let path = path.as_ref();
        ox_fs::ensure_private_parent_dir(path).map_err(|source| StatsDbError::Io {
            path: path.parent().unwrap_or(path).to_path_buf(),
            source,
        })?;

        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;

        ox_fs::set_private_file_mode(path).map_err(|source| StatsDbError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar_path = PathBuf::from(sidecar);
            if let Err(err) = ox_fs::set_private_file_mode(&sidecar_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(StatsDbError::Io {
                    path: sidecar_path,
                    source: err,
                });
            }
        }

        Self::initialize(conn)
    }

    /// Records a single usage event and returns its inserted row identifier.
    pub fn record_usage(&self, event: &UsageEvent) -> Result<i64, StatsDbError> {
        let input_tokens = i64::try_from(event.input_tokens).unwrap_or(i64::MAX);
        let output_tokens = i64::try_from(event.output_tokens).unwrap_or(i64::MAX);
        let cache_read_tokens = i64::try_from(event.cache_read_tokens).unwrap_or(i64::MAX);
        let cache_write_tokens = i64::try_from(event.cache_write_tokens).unwrap_or(i64::MAX);
        let reasoning_tokens = i64::try_from(event.reasoning_tokens).unwrap_or(i64::MAX);

        self.conn.execute(
            indoc! {"
                INSERT INTO usage_events (
                    ts_ms, session_id, provider, model,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens, cost_micros, duration_ms, ttft_ms, is_error
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            "},
            params![
                event.ts_ms,
                event.session_id,
                event.provider,
                event.model,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                event.cost_micros,
                event.duration_ms,
                event.ttft_ms,
                i64::from(event.is_error),
            ],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Records a single tool execution event and returns its inserted row identifier.
    pub fn record_tool_event(&self, event: &ToolEvent) -> Result<i64, StatsDbError> {
        self.conn.execute(
            indoc! {"
                INSERT INTO tool_events (
                    ts_ms, session_id, tool_name, is_error, duration_ms, output_bytes
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "},
            params![
                event.ts_ms,
                event.session_id,
                event.tool_name,
                i64::from(event.is_error),
                event.duration_ms,
                event.output_bytes,
            ],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    fn initialize(mut conn: Connection) -> Result<Self, StatsDbError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(StatsDbError::UnsupportedSchemaVersion {
                version,
                max_supported: CURRENT_SCHEMA_VERSION,
            });
        }

        if version < 1 {
            tx.execute_batch(indoc! {"
                CREATE TABLE IF NOT EXISTS usage_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    session_id TEXT,
                    provider TEXT NOT NULL,
                    model TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                    cost_micros INTEGER,
                    duration_ms INTEGER,
                    ttft_ms INTEGER,
                    is_error INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS idx_usage_events_ts_ms
                    ON usage_events (ts_ms);
                CREATE INDEX IF NOT EXISTS idx_usage_events_model_ts_ms
                    ON usage_events (model, ts_ms);
                CREATE TABLE IF NOT EXISTS tool_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    session_id TEXT,
                    tool_name TEXT NOT NULL,
                    is_error INTEGER NOT NULL DEFAULT 0,
                    duration_ms INTEGER,
                    output_bytes INTEGER
                );
                CREATE INDEX IF NOT EXISTS idx_tool_events_ts_ms
                    ON tool_events (ts_ms);
                CREATE INDEX IF NOT EXISTS idx_tool_events_name_ts_ms
                    ON tool_events (tool_name, ts_ms);
                PRAGMA user_version = 1;
            "})?;
        }

        tx.commit()?;
        Ok(Self { conn })
    }
}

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
    /// An empty string defaults to [`StatsRange::Month`] (`30d`). Accepts `24h`, `7d`, `30d`,
    /// `all`, and shortcuts (`day`, `today`, `1d`, `week`, `month`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" | "today" | "1d" | "24h" => Ok(Self::Day),
            "week" | "7d" => Ok(Self::Week),
            "" | "month" | "30d" => Ok(Self::Month),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid range {other:?}: expected one of 24h, 7d, 30d, all (or day, today, 1d, week, month)"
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

    pub(crate) fn filter_id(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
            Self::All => "all",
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
    /// Cache hit rate percentage (`cache_read / (input + cache_read + cache_write) * 100`).
    pub cache_hit_pct: Option<f64>,
    /// Output throughput in tokens per second across timed turns.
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
    /// Total estimated cost in microdollars, when at least one turn was priced.
    pub cost_micros: Option<i64>,
    /// Mean turn duration in milliseconds, when turn duration is recorded.
    pub avg_duration_ms: Option<f64>,
    /// Mean time to first token in milliseconds, when TTFT metrics are recorded.
    pub avg_ttft_ms: Option<f64>,
    /// Output throughput in tokens per second across the window.
    pub output_tps: Option<f64>,
    /// Cache hit rate percentage (`cache_read / (input + cache_read + cache_write) * 100`).
    pub cache_hit_pct: Option<f64>,
    /// Per-model breakdown sorted by total tokens descending, turns descending, and model ascending.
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
    /// Number of invocations with a recorded duration.
    pub duration_samples: u64,
    /// Mean UTF-8 output byte size, when recorded.
    pub avg_output_bytes: Option<f64>,
    /// Number of invocations with a recorded output byte size.
    pub output_bytes_samples: u64,
}

/// Full SQLite report backing both the Markdown report and the 4-tab
/// [`StatsView`](crate::view::StatsView).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StatsReport {
    /// Overall and per-model usage aggregates for the selected timeframe.
    pub usage: UsageSummary,
    /// Contiguous [`HEATMAP_DAYS`]-day (24-week) daily token activity ending on today's local date.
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

pub(crate) fn resolve_db_path(config_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = config_path
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(OX_STATS_DB_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_stats_db_path()
}

/// Returns the default stats database path (`$XDG_STATE_HOME/ox/stats.db`).
pub fn default_stats_db_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("stats.db"))
}

/// Queries the SQLite stats database at `db_path` for a complete [`StatsReport`] over `range`.
///
/// Missing or uninitialized (`user_version == 0`) database files return an empty [`StatsReport`]
/// without mutating the filesystem.
pub fn query_stats_report(
    db_path: &Path,
    range: StatsRange,
    now_ms: i64,
) -> Result<StatsReport, StatsDbError> {
    if !db_path.exists() {
        return Ok(StatsReport::default());
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;

    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 {
        return Ok(StatsReport::default());
    }
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StatsDbError::UnsupportedSchemaVersion {
            version,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }

    let since_ms = range.since_ms(now_ms);
    let usage = query_usage_summary(&conn, since_ms)?;
    let favorite_model = usage
        .by_model
        .first()
        .map(|m| (m.model.clone(), m.share_pct));
    let (heatmap, current_streak_days, longest_streak_days, peak_day) =
        query_daily_activity(&conn, since_ms, now_ms)?;
    let tools = query_tool_summary(&conn, since_ms)?;

    Ok(StatsReport {
        usage,
        heatmap,
        current_streak_days,
        longest_streak_days,
        peak_day,
        favorite_model,
        tools,
    })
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

fn query_usage_summary(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<UsageSummary, rusqlite::Error> {
    let mut summary = conn.query_row(
        indoc! {"
            SELECT
                COUNT(DISTINCT session_id) AS sessions,
                COUNT(*) AS turns,
                COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
                COALESCE(SUM(input_tokens), 0) AS input_tokens,
                COALESCE(SUM(output_tokens), 0) AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
                SUM(cost_micros) AS cost_micros,
                COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
                COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms,
                AVG(duration_ms) AS avg_duration_ms,
                AVG(ttft_ms) AS avg_ttft_ms
            FROM usage_events
            WHERE (?1 IS NULL OR ts_ms >= ?1)
        "},
        params![since_ms],
        |row| {
            let sessions = non_neg_u64(row.get(0)?);
            let turns = non_neg_u64(row.get(1)?);
            let error_turns = non_neg_u64(row.get(2)?);
            let input_tokens = non_neg_u64(row.get(3)?);
            let output_tokens = non_neg_u64(row.get(4)?);
            let cache_read_tokens = non_neg_u64(row.get(5)?);
            let cache_write_tokens = non_neg_u64(row.get(6)?);
            let cost_micros: Option<i64> = row.get(7)?;
            let timed_output_tokens = non_neg_u64(row.get(8)?);
            let total_duration_ms = non_neg_u64(row.get(9)?);
            let avg_duration_ms: Option<f64> = row.get(10)?;
            let avg_ttft_ms: Option<f64> = row.get(11)?;

            Ok(UsageSummary {
                sessions,
                turns,
                error_turns,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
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
        },
    )?;

    if summary.turns > 0 {
        summary.by_model =
            query_model_summaries(conn, since_ms, summary.total_tokens(), summary.turns)?;
    }

    Ok(summary)
}

fn query_model_summaries(
    conn: &Connection,
    since_ms: Option<i64>,
    total_tokens: u64,
    total_turns: u64,
) -> Result<Vec<ModelUsageSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            model,
            COUNT(*) AS turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            SUM(cost_micros) AS cost_micros,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY model
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            model ASC
    "})?;
    let rows = stmt.query_map(params![since_ms], |row| {
        let model: String = row.get(0)?;
        let turns = non_neg_u64(row.get(1)?);
        let input_tokens = non_neg_u64(row.get(2)?);
        let output_tokens = non_neg_u64(row.get(3)?);
        let cache_read_tokens = non_neg_u64(row.get(4)?);
        let cache_write_tokens = non_neg_u64(row.get(5)?);
        let cost_micros: Option<i64> = row.get(6)?;
        let timed_output_tokens = non_neg_u64(row.get(7)?);
        let model_duration_ms = non_neg_u64(row.get(8)?);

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
            turns,
            share_pct,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cache_hit_pct: compute_cache_hit_pct(
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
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

type DailyActivityQuery = (Vec<DailyActivity>, u64, u64, Option<(String, u64)>);

fn query_daily_activity(
    conn: &Connection,
    since_ms: Option<i64>,
    now_ms: i64,
) -> Result<DailyActivityQuery, rusqlite::Error> {
    let today_str: String = conn.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime')",
        params![now_ms],
        |row| row.get(0),
    )?;

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            date(ts_ms / 1000, 'unixepoch', 'localtime') AS day,
            COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0) AS all_tokens,
            COALESCE(SUM(CASE WHEN ?1 IS NULL OR ts_ms >= ?1 THEN input_tokens + output_tokens + cache_read_tokens + cache_write_tokens ELSE 0 END), 0) AS range_tokens,
            SUM(CASE WHEN ?1 IS NULL OR ts_ms >= ?1 THEN 1 ELSE 0 END) AS range_events
        FROM usage_events
        GROUP BY day
        ORDER BY day ASC
    "})?;

    let mut tokens_by_day: HashMap<i64, u64> = HashMap::new();
    let mut active_days: Vec<i64> = Vec::new();
    let mut peak_day: Option<(String, u64)> = None;
    let rows = stmt.query_map(params![since_ms], |row| {
        let day: Option<String> = row.get(0)?;
        let all_tokens = non_neg_u64(row.get(1)?);
        let range_tokens = non_neg_u64(row.get(2)?);
        let range_events = non_neg_u64(row.get(3)?);
        Ok((day, all_tokens, range_tokens, range_events))
    })?;

    for row in rows {
        let (day_opt, all_tokens, range_tokens, range_events) = row?;
        let Some(day_str) = day_opt else {
            continue;
        };
        if range_events > 0
            && peak_day
                .as_ref()
                .is_none_or(|(_, best)| range_tokens >= *best)
        {
            peak_day = Some((day_str.clone(), range_tokens));
        }
        if let Some((epoch_day, _)) = parse_ymd(&day_str) {
            tokens_by_day.insert(epoch_day, all_tokens);
            if all_tokens > 0 {
                active_days.push(epoch_day);
            }
        }
    }

    let Some((today_epoch, _)) = parse_ymd(&today_str) else {
        return Ok((Vec::new(), 0, 0, peak_day));
    };
    let (current_streak, longest_streak) = compute_streaks(&active_days, today_epoch);
    let heatmap = build_heatmap(&tokens_by_day, today_epoch);

    Ok((heatmap, current_streak, longest_streak, peak_day))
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
            COUNT(duration_ms) AS duration_samples,
            AVG(output_bytes) AS avg_output_bytes,
            COUNT(output_bytes) AS output_bytes_samples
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
        let duration_samples = non_neg_u64(row.get(4)?);
        let avg_output_bytes: Option<f64> = row.get(5)?;
        let output_bytes_samples = non_neg_u64(row.get(6)?);
        Ok((
            tool_name,
            calls,
            error_count,
            avg_duration_ms,
            duration_samples,
            avg_output_bytes,
            output_bytes_samples,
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
            |(
                tool_name,
                calls,
                error_count,
                avg_duration_ms,
                duration_samples,
                avg_output_bytes,
                output_bytes_samples,
            )| {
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
                    duration_samples,
                    avg_output_bytes,
                    output_bytes_samples,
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

const EPOCH_DATE: Date = date(1970, 1, 1);

pub(crate) fn parse_ymd(ymd: &str) -> Option<(i64, u32)> {
    let parsed: Date = ymd.parse().ok()?;
    let days = i64::from(parsed.since(EPOCH_DATE).ok()?.get_days());
    let month = u32::try_from(parsed.month()).ok()?;
    Some((days, month))
}

fn format_days_to_ymd(days: i64) -> String {
    let resolved = Span::new()
        .try_days(days)
        .ok()
        .and_then(|span| EPOCH_DATE.checked_add(span).ok())
        .unwrap_or(EPOCH_DATE);
    resolved.to_string()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::{
        HEATMAP_DAYS, MS_PER_DAY, StatsDbError, StatsRange, StatsReport, StatsStore, ToolEvent,
        UsageEvent, compute_streaks, format_days_to_ymd, parse_ymd, quantize_intensity,
        query_stats_report, resolve_db_path,
    };

    #[test]
    fn parse_range_accepts_supported_tokens_and_rejects_unknown() {
        let valid_cases = [
            ("", StatsRange::Month),
            ("30d", StatsRange::Month),
            ("month", StatsRange::Month),
            ("7d", StatsRange::Week),
            (" week ", StatsRange::Week),
            ("all", StatsRange::All),
            ("DAY", StatsRange::Day),
            ("today", StatsRange::Day),
            ("1d", StatsRange::Day),
            ("24h", StatsRange::Day),
        ];

        for (raw, expected) in valid_cases {
            assert_eq!(StatsRange::parse(raw), Ok(expected), "raw `{raw}`");
        }
        assert!(StatsRange::parse("year").is_err());
    }

    #[test]
    fn resolve_db_path_prefers_config_path_and_ignores_empty() {
        let config = Path::new("/tmp/config-stats.db");

        assert_eq!(resolve_db_path(Some(config)).as_deref(), Some(config));
        assert_eq!(resolve_db_path(Some(Path::new(""))), resolve_db_path(None));
    }

    #[test]
    fn stats_store_rejects_future_schema_version() {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("future.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.pragma_update(None, "user_version", 99)
            .expect("set future user_version");
        drop(conn);

        let err = StatsStore::open(&db_path).expect_err("future schema version should fail");
        assert!(matches!(
            err,
            StatsDbError::UnsupportedSchemaVersion { version: 99, .. }
        ));

        let query_err = query_stats_report(&db_path, StatsRange::All, 0)
            .expect_err("query_stats_report should reject future schema version");
        assert!(matches!(
            query_err,
            StatsDbError::UnsupportedSchemaVersion { version: 99, .. }
        ));

        let uninit_path = dir.path().join("uninitialized.db");
        let conn = rusqlite::Connection::open(&uninit_path).expect("open empty sqlite");
        drop(conn);
        let empty = query_stats_report(&uninit_path, StatsRange::All, 0)
            .expect("uninitialized db should return default report");
        assert_eq!(empty, StatsReport::default());
    }

    #[test]
    fn query_stats_report_aggregates_usage_and_tool_events() {
        let now_ms = 1_750_000_000_000;
        let (_dir, db_path) = seed_state_store(now_ms);

        let report = query_stats_report(&db_path, StatsRange::Week, now_ms)
            .expect("report query should succeed");

        assert_eq!(report.usage.sessions, 2);
        assert_eq!(report.usage.turns, 2);
        assert_eq!(report.usage.error_turns, 1);
        assert_eq!(report.usage.input_tokens, 1_500);
        assert_eq!(report.usage.output_tokens, 1_000);
        assert_eq!(report.usage.cache_read_tokens, 3_000);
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
    fn query_stats_report_excludes_rows_without_duration_from_output_tps() {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("mixed-timing.db");
        let store = StatsStore::open(&db_path).expect("stats store should open");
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

    #[test]
    fn query_stats_report_returns_default_when_db_missing() {
        let dir = TempDir::new().expect("tempdir should be created");
        let missing = dir.path().join("does-not-exist.db");

        let report = query_stats_report(&missing, StatsRange::Month, 1_700_000_000_000)
            .expect("missing DB should return default");
        assert_eq!(report, StatsReport::default());
    }

    #[test]
    fn quantize_intensity_handles_sparse_and_quartile_distributions() {
        let cases: &[(&str, u64, &[u64], u8)] = &[
            ("zero", 0, &[10, 20, 30, 40], 0),
            ("q1", 10, &[10, 20, 30, 40], 1),
            ("q2", 20, &[10, 20, 30, 40], 2),
            ("q3", 30, &[10, 20, 30, 40], 3),
            ("q4", 40, &[10, 20, 30, 40], 4),
            ("sparse_low", 25, &[25, 100], 1),
            ("sparse_high", 100, &[25, 100], 4),
        ];

        for &(name, value, dist, expected) in cases {
            assert_eq!(quantize_intensity(value, dist), expected, "case `{name}`");
        }
    }

    #[test]
    fn streaks_count_consecutive_days_and_allow_yesterday_anchor() {
        let (today, _) = parse_ymd("2026-06-10").expect("date should parse");
        let yesterday_anchored = [
            today - 10,
            today - 9,
            today - 8,
            today - 7,
            today - 2,
            today - 1,
        ];
        let broken = [today - 5, today - 4];

        let cases: &[(&str, &[i64], (u64, u64))] = &[
            ("yesterday_anchored", &yesterday_anchored, (2, 4)),
            ("broken", &broken, (0, 2)),
            ("empty", &[], (0, 0)),
        ];

        for &(name, days, expected) in cases {
            assert_eq!(compute_streaks(days, today), expected, "case `{name}`");
        }
    }

    #[test]
    fn zero_token_days_are_excluded_from_streaks() {
        let now_ms = 1_767_225_600_000_i64;
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("stats.db");
        let store = StatsStore::open(&db_path).expect("open store");

        store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - 1_000,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: None,
                duration_ms: Some(100),
                ttft_ms: None,
                is_error: true,
            })
            .expect("record zero-token event");

        let report = query_stats_report(&db_path, StatsRange::Month, now_ms).expect("query report");
        assert_eq!(report.current_streak_days, 0);
        assert_eq!(report.longest_streak_days, 0);
        assert!(report.heatmap.iter().all(|d| d.value == 0));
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
            let (days, _) = parse_ymd(date).expect("valid date should parse");
            assert_eq!(format_days_to_ymd(days), date);
        }
        for invalid in [
            "not-a-date",
            "2026-02-31",
            "2025-02-29",
            "2026-04-31",
            "2026-13-01",
        ] {
            assert!(
                parse_ymd(invalid).is_none(),
                "impossible date `{invalid}` must be rejected"
            );
        }
    }

    fn seed_state_store(now_ms: i64) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("stats.db");
        let store = StatsStore::open(&db_path).expect("stats store should open");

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
}
