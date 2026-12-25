//! SQLite stats database (`$XDG_STATE_HOME/ox/stats.db`) store and usage report queries.

mod queries;

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indoc::indoc;
use ox_sys::{fs as ox_fs, xdg};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use thiserror::Error;

pub use self::queries::query_stats_report;
pub(crate) use self::queries::{compute_cache_hit_pct, parse_ymd, u64_to_f64};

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
    /// Optional resolved project root directory associated with the turn.
    pub project_root: Option<String>,
    /// Whether the turn ran inside a spawned subagent or teammate.
    pub is_subagent: bool,
    /// Optional active agent profile name for the turn.
    pub agent_profile: Option<String>,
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
                    reasoning_tokens, cost_micros, duration_ms, ttft_ms, is_error,
                    project_root, is_subagent, agent_profile
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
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
                event.project_root,
                i64::from(event.is_subagent),
                event.agent_profile,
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
                    is_error INTEGER NOT NULL DEFAULT 0,
                    project_root TEXT,
                    is_subagent INTEGER NOT NULL DEFAULT 0,
                    agent_profile TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_usage_events_ts_ms
                    ON usage_events (ts_ms);
                CREATE INDEX IF NOT EXISTS idx_usage_events_model_ts_ms
                    ON usage_events (model, ts_ms);
                CREATE INDEX IF NOT EXISTS idx_usage_events_project_root_ts_ms
                    ON usage_events (project_root, ts_ms);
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
        } else {
            ensure_usage_event_columns(&tx)?;
        }

        tx.commit()?;
        Ok(Self { conn })
    }
}

fn ensure_usage_event_columns(tx: &Transaction<'_>) -> Result<(), StatsDbError> {
    let mut stmt = tx.prepare("PRAGMA table_info(usage_events)")?;
    let existing: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    drop(stmt);

    for (column, ddl) in [
        (
            "project_root",
            "ALTER TABLE usage_events ADD COLUMN project_root TEXT",
        ),
        (
            "is_subagent",
            "ALTER TABLE usage_events ADD COLUMN is_subagent INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "agent_profile",
            "ALTER TABLE usage_events ADD COLUMN agent_profile TEXT",
        ),
    ] {
        if !existing.contains(column) {
            tx.execute(ddl, [])?;
        }
    }

    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_usage_events_project_root_ts_ms ON usage_events (project_root, ts_ms)",
        [],
    )?;
    Ok(())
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

/// Pricing coverage across recorded turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostCoverage {
    /// No turns had a recorded cost.
    None,
    /// Only a subset of turns had a recorded cost.
    Partial {
        /// Sum of recorded costs in microdollars.
        cost_micros: i64,
        /// Number of turns with a recorded cost.
        priced_turns: u64,
        /// Total number of recorded turns.
        total_turns: u64,
    },
    /// Every recorded turn had a recorded cost, with the total in microdollars.
    Complete(i64),
}

/// Aggregated usage statistics for a single model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsageSummary {
    /// Wire model identifier.
    pub model: String,
    /// Number of recorded turns.
    pub turns: u64,
    /// Number of recorded turns that ended in an error.
    pub error_turns: u64,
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
    /// Mean turn duration in milliseconds, when turn duration is recorded.
    pub avg_duration_ms: Option<f64>,
    /// Mean time to first token in milliseconds, when TTFT metrics are recorded.
    pub avg_ttft_ms: Option<f64>,
    /// Total estimated cost in microdollars, when at least one turn was priced.
    pub cost_micros: Option<i64>,
    /// Number of recorded turns with a recorded cost.
    pub priced_turns: u64,
}

impl ModelUsageSummary {
    /// Returns total tokens across input, output, cache read, and cache write buckets.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// Returns whether recorded costs cover none, part, or all of this model's turns.
    pub fn cost_coverage(&self) -> CostCoverage {
        resolve_cost_coverage(self.cost_micros, self.priced_turns, self.turns)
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
    /// Number of recorded turns with a recorded cost.
    pub priced_turns: u64,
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

    /// Returns whether recorded costs cover none, part, or all of the window's turns.
    pub fn cost_coverage(&self) -> CostCoverage {
        resolve_cost_coverage(self.cost_micros, self.priced_turns, self.turns)
    }
}

fn resolve_cost_coverage(
    cost_micros: Option<i64>,
    priced_turns: u64,
    total_turns: u64,
) -> CostCoverage {
    let Some(cost_micros) = cost_micros else {
        return CostCoverage::None;
    };
    if priced_turns == 0 {
        CostCoverage::None
    } else if priced_turns < total_turns {
        CostCoverage::Partial {
            cost_micros,
            priced_turns,
            total_turns,
        }
    } else {
        CostCoverage::Complete(cost_micros)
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

/// Aggregated daily usage metrics for a local calendar date within the selected timeframe.
#[derive(Debug, Clone, PartialEq)]
pub struct DailyTrendPoint {
    /// ISO-8601 local calendar date (`YYYY-MM-DD`).
    pub date: String,
    /// Total recorded turns on this date.
    pub turns: u64,
    /// Number of turns that ended in an error on this date.
    pub error_turns: u64,
    /// Distinct non-null sessions observed on this date.
    pub sessions: u64,
    /// Total input tokens consumed on this date.
    pub input_tokens: u64,
    /// Total output tokens generated on this date.
    pub output_tokens: u64,
    /// Total cache-read tokens on this date.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens on this date.
    pub cache_write_tokens: u64,
    /// Total reasoning tokens generated on this date.
    pub reasoning_tokens: u64,
    /// Total estimated cost in microdollars, when at least one turn was priced.
    pub cost_micros: Option<i64>,
    /// Cache hit rate percentage (`cache_read / (input + cache_read + cache_write) * 100`).
    pub cache_hit_pct: Option<f64>,
    /// Mean turn duration in milliseconds, when turn duration is recorded.
    pub avg_duration_ms: Option<f64>,
}

impl DailyTrendPoint {
    /// Returns total tokens across input, output, cache read, and cache write buckets.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }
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
    /// Maximum execution duration in milliseconds, when recorded.
    pub max_duration_ms: Option<i64>,
    /// Number of invocations with a recorded duration.
    pub duration_samples: u64,
    /// Mean UTF-8 output byte size, when recorded.
    pub avg_output_bytes: Option<f64>,
    /// Number of invocations with a recorded output byte size.
    pub output_bytes_samples: u64,
}

/// SQLite query results used by the Markdown report, HTML report, and
/// [`StatsView`](crate::view::StatsView).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StatsReport {
    /// Overall and per-model usage aggregates for the selected timeframe.
    pub usage: UsageSummary,
    /// Contiguous [`HEATMAP_DAYS`]-day (24-week) daily token activity ending on today's local date.
    pub heatmap: Vec<DailyActivity>,
    /// Daily token, cost, cache, and latency trend series within the selected timeframe.
    pub daily_trends: Vec<DailyTrendPoint>,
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

pub(crate) fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
