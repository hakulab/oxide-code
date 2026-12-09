//! Read-only SQLite state database path resolution and usage queries.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use indoc::indoc;
use rusqlite::{Connection, OpenFlags, params};

const OX_STATE_DB_ENV: &str = "OX_STATE_DB";
pub(crate) const MS_PER_DAY: i64 = 86_400_000;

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
    /// Parses a `/stats` argument string into a [`StatsRange`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            "" | "all" => Ok(Self::All),
            other => Err(format!(
                "invalid range {other:?}: expected one of day, week, month, all"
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageSummary {
    /// Wire model identifier.
    pub model: String,
    /// Number of recorded turns.
    pub turns: u64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total estimated cost in microdollars.
    pub cost_micros: i64,
}

/// Aggregated usage statistics across all models for a time window.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UsageSummary {
    /// Total number of recorded turns.
    pub turns: u64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total estimated cost in microdollars.
    pub cost_micros: i64,
    /// Per-model breakdown ordered by turn count descending, then model name ascending.
    pub by_model: Vec<ModelUsageSummary>,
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

pub(crate) fn query_usage_since(
    db_path: &Path,
    since_ms: Option<i64>,
) -> Result<UsageSummary, rusqlite::Error> {
    if !db_path.exists() {
        return Ok(UsageSummary::default());
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            model,
            COUNT(*) AS turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(cost_micros), 0) AS cost_micros
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY model
        ORDER BY turns DESC, model ASC
    "})?;

    let rows = stmt.query_map(params![since_ms], |row| {
        let turns: i64 = row.get(1)?;
        let input_tokens: i64 = row.get(2)?;
        let output_tokens: i64 = row.get(3)?;
        let cache_read_tokens: i64 = row.get(4)?;
        let cache_write_tokens: i64 = row.get(5)?;
        let cost_micros: i64 = row.get(6)?;
        Ok(ModelUsageSummary {
            model: row.get(0)?,
            turns: u64::try_from(turns).unwrap_or(0),
            input_tokens: u64::try_from(input_tokens).unwrap_or(0),
            output_tokens: u64::try_from(output_tokens).unwrap_or(0),
            cache_read_tokens: u64::try_from(cache_read_tokens).unwrap_or(0),
            cache_write_tokens: u64::try_from(cache_write_tokens).unwrap_or(0),
            cost_micros,
        })
    })?;

    let mut summary = UsageSummary::default();
    for row in rows {
        let model_summary = row?;
        summary.turns = summary.turns.saturating_add(model_summary.turns);
        summary.input_tokens = summary
            .input_tokens
            .saturating_add(model_summary.input_tokens);
        summary.output_tokens = summary
            .output_tokens
            .saturating_add(model_summary.output_tokens);
        summary.cache_read_tokens = summary
            .cache_read_tokens
            .saturating_add(model_summary.cache_read_tokens);
        summary.cache_write_tokens = summary
            .cache_write_tokens
            .saturating_add(model_summary.cache_write_tokens);
        summary.cost_micros = summary
            .cost_micros
            .saturating_add(model_summary.cost_micros);
        summary.by_model.push(model_summary);
    }

    Ok(summary)
}

pub(crate) fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{StatsRange, UsageSummary, query_usage_since};

    #[test]
    fn parse_range_accepts_known_values_and_rejects_unknown() {
        assert_eq!(StatsRange::parse(""), Ok(StatsRange::All));
        assert_eq!(StatsRange::parse("all"), Ok(StatsRange::All));
        assert_eq!(StatsRange::parse("DAY"), Ok(StatsRange::Day));
        assert_eq!(StatsRange::parse(" week "), Ok(StatsRange::Week));
        assert_eq!(StatsRange::parse("month"), Ok(StatsRange::Month));
        assert!(StatsRange::parse("year").is_err());
    }

    #[test]
    fn query_usage_since_returns_default_when_db_missing() {
        let dir = TempDir::new().expect("tempdir should be created");
        let missing = dir.path().join("does-not-exist.db");

        let summary = query_usage_since(&missing, None).expect("missing DB should return default");
        assert_eq!(summary, UsageSummary::default());
    }
}
