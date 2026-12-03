//! SQLite-backed local state and usage telemetry store (`$XDG_STATE_HOME/ox/state.db`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::fs;
use crate::xdg;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Errors produced while opening or querying a [`StateStore`].
#[derive(Debug, Error)]
pub enum StateError {
    /// Could not resolve an XDG state directory from environment variables.
    #[error("could not resolve XDG state directory (neither XDG_STATE_HOME nor HOME is set)")]
    NoStateDir,
    /// Failed to create parent directories for the database file.
    #[error("failed to create state store directory {path}: {source}")]
    CreateDir {
        /// Directory path that could not be created.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Database schema version is newer than this binary supports.
    #[error("unsupported state schema version {version} (max supported: {max_supported})")]
    UnsupportedSchemaVersion {
        /// Schema version read from `PRAGMA user_version`.
        version: u32,
        /// Highest schema version supported by this build.
        max_supported: u32,
    },
    /// Failed to serialize or deserialize a key-value JSON payload.
    #[error("failed to encode or decode state value: {0}")]
    Json(#[from] serde_json::Error),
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
    /// Optional estimated cost in microdollars (`1e-6` USD).
    pub cost_micros: Option<i64>,
    /// Optional turn duration in milliseconds.
    pub duration_ms: Option<i64>,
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

/// Returns the default state database path (`$XDG_STATE_HOME/ox/state.db`).
pub fn default_state_db_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("state.db"))
}

/// Returns the current wall-clock time in Unix epoch milliseconds.
pub fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// SQLite-backed store for local usage statistics and typed key-value state.
#[derive(Debug)]
pub struct StateStore {
    conn: Connection,
    path: Option<PathBuf>,
}

impl StateStore {
    /// Opens or creates a SQLite state store at `path`, creating missing parent directories and
    /// enabling WAL mode.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StateError> {
        let path = path.as_ref();
        fs::ensure_parent_dir(path).map_err(|source| StateError::CreateDir {
            path: path.parent().unwrap_or(path).to_path_buf(),
            source,
        })?;

        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::initialize(conn, Some(path.to_path_buf()))
    }

    /// Opens or creates the default state store at `$XDG_STATE_HOME/ox/state.db`.
    pub fn open_default() -> Result<Self, StateError> {
        let path = default_state_db_path().ok_or(StateError::NoStateDir)?;
        Self::open(path)
    }

    /// Opens an ephemeral in-memory SQLite state store.
    pub fn open_in_memory() -> Result<Self, StateError> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Self::initialize(conn, None)
    }

    /// Returns the filesystem path backing this store, or `None` for an in-memory store.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Records a single usage event and returns its inserted row identifier.
    pub fn record_usage(&self, event: &UsageEvent) -> Result<i64, StateError> {
        let input_tokens = i64::try_from(event.input_tokens).unwrap_or(i64::MAX);
        let output_tokens = i64::try_from(event.output_tokens).unwrap_or(i64::MAX);
        let cache_read_tokens = i64::try_from(event.cache_read_tokens).unwrap_or(i64::MAX);
        let cache_write_tokens = i64::try_from(event.cache_write_tokens).unwrap_or(i64::MAX);

        self.conn.execute(
            "INSERT INTO usage_events (
                 ts_ms, session_id, provider, model,
                 input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                 cost_micros, duration_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                event.ts_ms,
                event.session_id,
                event.provider,
                event.model,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                event.cost_micros,
                event.duration_ms,
            ],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Queries aggregated usage statistics for events with `ts_ms >= since_ms`, or all events when
    /// `since_ms` is `None`.
    pub fn query_usage_since(&self, since_ms: Option<i64>) -> Result<UsageSummary, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT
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
             ORDER BY turns DESC, model ASC",
        )?;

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

    /// Reads and deserializes a JSON value from `state_kv`, returning `None` if `key` is absent.
    pub fn get_kv<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StateError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM state_kv WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;

        raw.map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(StateError::from)
    }

    /// Serializes `value` as JSON and inserts or replaces `key` in `state_kv`.
    pub fn set_kv<T: Serialize>(&self, key: &str, value: &T) -> Result<(), StateError> {
        let json = serde_json::to_string(value)?;
        let now = now_millis();
        self.conn.execute(
            "INSERT INTO state_kv (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![key, json, now],
        )?;
        Ok(())
    }

    /// Atomically reads, transforms, and writes `key` inside an `IMMEDIATE` SQLite transaction.
    pub fn update_kv<T, F>(&self, key: &str, update: F) -> Result<T, StateError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(Option<T>) -> T,
    {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT value_json FROM state_kv WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        let current = raw.map(|json| serde_json::from_str(&json)).transpose()?;

        let next = update(current);
        let json = serde_json::to_string(&next)?;
        let now = now_millis();
        tx.execute(
            "INSERT INTO state_kv (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![key, json, now],
        )?;
        tx.commit()?;
        Ok(next)
    }

    fn initialize(conn: Connection, path: Option<PathBuf>) -> Result<Self, StateError> {
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(StateError::UnsupportedSchemaVersion {
                version,
                max_supported: CURRENT_SCHEMA_VERSION,
            });
        }

        if version == 0 {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS usage_events (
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
                 CREATE INDEX IF NOT EXISTS idx_usage_events_ts_ms
                     ON usage_events (ts_ms);
                 CREATE INDEX IF NOT EXISTS idx_usage_events_model_ts_ms
                     ON usage_events (model, ts_ms);
                 CREATE TABLE IF NOT EXISTS state_kv (
                     key TEXT PRIMARY KEY,
                     value_json TEXT NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 1;",
            )?;
        }

        Ok(Self { conn, path })
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;

    use super::{ModelUsageSummary, StateError, StateStore, UsageEvent, UsageSummary};

    fn sample_event(ts_ms: i64, model: &str, input: u64, output: u64) -> UsageEvent {
        UsageEvent {
            ts_ms,
            session_id: Some("session-1".into()),
            provider: "anthropic".into(),
            model: model.into(),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            cost_micros: Some(250),
            duration_ms: Some(1200),
        }
    }

    #[test]
    fn record_usage_and_query_usage_since_aggregate_and_filter() {
        let store = StateStore::open_in_memory().expect("open in-memory state store");

        let empty = store.query_usage_since(None).expect("query empty");
        assert_eq!(empty, UsageSummary::default());

        store
            .record_usage(&sample_event(1_000, "claude-opus", 100, 50))
            .expect("record first");
        store
            .record_usage(&sample_event(2_000, "claude-opus", 200, 80))
            .expect("record second");
        store
            .record_usage(&sample_event(3_000, "gemini-pro", 300, 120))
            .expect("record third");

        let all = store.query_usage_since(None).expect("query all");
        assert_eq!(all.turns, 3);
        assert_eq!(all.input_tokens, 600);
        assert_eq!(all.output_tokens, 250);
        assert_eq!(all.cache_read_tokens, 30);
        assert_eq!(all.cache_write_tokens, 15);
        assert_eq!(all.cost_micros, 750);
        assert_eq!(
            all.by_model,
            vec![
                ModelUsageSummary {
                    model: "claude-opus".into(),
                    turns: 2,
                    input_tokens: 300,
                    output_tokens: 130,
                    cache_read_tokens: 20,
                    cache_write_tokens: 10,
                    cost_micros: 500,
                },
                ModelUsageSummary {
                    model: "gemini-pro".into(),
                    turns: 1,
                    input_tokens: 300,
                    output_tokens: 120,
                    cache_read_tokens: 10,
                    cache_write_tokens: 5,
                    cost_micros: 250,
                },
            ]
        );

        let recent = store
            .query_usage_since(Some(2_000))
            .expect("query since 2000");
        assert_eq!(recent.turns, 2);
        assert_eq!(recent.input_tokens, 500);
        assert_eq!(recent.output_tokens, 200);
        assert_eq!(recent.by_model.len(), 2);
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Counter {
        count: u64,
    }

    #[test]
    fn kv_get_set_and_update_round_trip() {
        let store = StateStore::open_in_memory().expect("open in-memory state store");

        assert_eq!(
            store.get_kv::<Counter>("counter").expect("get missing"),
            None
        );

        store
            .set_kv("counter", &Counter { count: 1 })
            .expect("set initial");
        assert_eq!(
            store.get_kv::<Counter>("counter").expect("get after set"),
            Some(Counter { count: 1 })
        );

        let updated = store
            .update_kv("counter", |prev: Option<Counter>| Counter {
                count: prev.map_or(0, |c| c.count) + 5,
            })
            .expect("update existing");
        assert_eq!(updated, Counter { count: 6 });

        let created = store
            .update_kv("fresh", |prev: Option<Counter>| Counter {
                count: prev.map_or(42, |c| c.count),
            })
            .expect("update missing");
        assert_eq!(created, Counter { count: 42 });
        assert_eq!(
            store.get_kv::<Counter>("fresh").expect("get fresh"),
            Some(Counter { count: 42 })
        );
    }

    #[test]
    fn open_persists_to_disk_and_rejects_future_schema_version() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("nested").join("state.db");

        {
            let store = StateStore::open(&db_path).expect("open disk store");
            let mode: String = store
                .conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .expect("query journal_mode");
            assert!(
                mode.eq_ignore_ascii_case("wal"),
                "expected WAL journal mode, got {mode}"
            );
            store.set_kv("k", &"v").expect("set value");
        }

        {
            let reopened = StateStore::open(&db_path).expect("reopen disk store");
            assert_eq!(
                reopened.get_kv::<String>("k").expect("get value"),
                Some("v".into())
            );
            reopened
                .conn
                .pragma_update(None, "user_version", 99)
                .expect("bump user_version");
        }

        let err = StateStore::open(&db_path).expect_err("future schema version should fail");
        assert!(matches!(
            err,
            StateError::UnsupportedSchemaVersion {
                version: 99,
                max_supported: 1
            }
        ));
    }
}
