//! SQLite-backed local state and usage metrics store (`$XDG_STATE_HOME/ox/state.db`).

use std::path::{Path, PathBuf};

use indoc::indoc;
use ox_sys::xdg;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sqlite;
pub use crate::sqlite::{SqliteInspection, now_millis};

/// Highest SQLite schema version supported by [`StateStore`].
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Default maximum number of rows retained in `hook_traces`.
pub const DEFAULT_MAX_HOOK_TRACES: usize = 1_000;

/// Errors produced while opening or accessing a [`StateStore`].
#[derive(Debug, Error)]
pub enum StateError {
    /// Could not resolve an XDG state directory from environment variables.
    #[error("could not resolve XDG state directory (neither XDG_STATE_HOME nor HOME is set)")]
    NoStateDir,
    /// Failed to prepare the database directory or file permissions.
    #[error("failed to prepare store path {path}: {source}")]
    Io {
        /// Filesystem path involved in the failed operation.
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

/// A single recorded command or plugin hook execution trace entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookTraceEvent {
    /// Event timestamp in Unix epoch milliseconds.
    pub ts_ms: i64,
    /// Optional session identifier associated with the hook invocation.
    pub session_id: Option<String>,
    /// Lifecycle event name (for example `PreToolUse` or `PermissionRequest`).
    pub event: String,
    /// Optional tool name associated with the event.
    pub tool_name: Option<String>,
    /// Optional comma-joined matcher expression configured on the hook.
    pub matcher: Option<String>,
    /// Hook source kind (`"command"` or `"plugin"`).
    pub source_kind: String,
    /// Hook command summary or plugin name.
    pub source: String,
    /// Process exit code for command hooks, when available.
    pub exit_code: Option<i32>,
    /// Error message when hook execution failed.
    pub error: Option<String>,
    /// Wall-clock hook execution duration in milliseconds.
    pub duration_ms: i64,
    /// Configured error policy (`"allow"` or `"block"`).
    pub on_error: String,
    /// Resulting hook decision (`"allow"`, `"block"`, `"error"`, `"deny"`, `"ask"`, or `"none"`).
    pub decision: String,
}

/// Returns the default state database path (`$XDG_STATE_HOME/ox/state.db`).
pub fn default_state_db_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("state.db"))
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
        let conn = sqlite::open_sqlite(path, |path, source| StateError::Io { path, source })?;
        Self::initialize(conn, Some(path.to_path_buf()))
    }

    /// Opens or creates the default state store at `$XDG_STATE_HOME/ox/state.db`.
    pub fn open_default() -> Result<Self, StateError> {
        let path = default_state_db_path().ok_or(StateError::NoStateDir)?;
        Self::open(path)
    }

    /// Opens an ephemeral in-memory SQLite state store.
    pub fn open_in_memory() -> Result<Self, StateError> {
        let conn = sqlite::open_in_memory()?;
        Self::initialize(conn, None)
    }

    /// Performs a read-only health inspection of a state database at `path` without creating
    /// missing files.
    pub fn inspect(path: impl AsRef<Path>) -> SqliteInspection {
        sqlite::inspect_sqlite(path.as_ref(), CURRENT_SCHEMA_VERSION)
    }

    /// Returns the filesystem path backing this store, or `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Records a single usage event and returns its inserted row identifier.
    pub fn record_usage(&self, event: &UsageEvent) -> Result<i64, StateError> {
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
    pub fn record_tool_event(&self, event: &ToolEvent) -> Result<i64, StateError> {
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

    /// Records a single hook execution trace event and returns its inserted row identifier.
    pub fn record_hook_trace(&self, event: &HookTraceEvent) -> Result<i64, StateError> {
        insert_hook_trace(&self.conn, event)
    }

    /// Records a hook execution trace event and prunes older rows past `max_rows` inside a single
    /// `IMMEDIATE` transaction.
    pub fn record_hook_trace_bounded(
        &self,
        event: &HookTraceEvent,
        max_rows: usize,
    ) -> Result<i64, StateError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id = insert_hook_trace(&tx, event)?;
        if max_rows == 0 {
            tx.execute("DELETE FROM hook_traces", [])?;
        } else {
            let keep = i64::try_from(max_rows).unwrap_or(i64::MAX);
            tx.execute(
                indoc! {"
                    DELETE FROM hook_traces
                    WHERE id NOT IN (
                        SELECT id FROM hook_traces
                        ORDER BY id DESC
                        LIMIT ?1
                    )
                "},
                params![keep],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Lists up to `limit` most recent hook execution traces ordered newest first.
    pub fn list_hook_traces(&self, limit: usize) -> Result<Vec<HookTraceEvent>, StateError> {
        list_hook_traces_with(&self.conn, limit)
    }

    /// Returns the total number of stored hook execution trace rows.
    pub fn hook_trace_count(&self) -> Result<usize, StateError> {
        hook_trace_count_with(&self.conn)
    }

    /// Reads and deserializes a JSON value from `state_kv`, returning `None` if `key` is absent.
    pub fn get_kv<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StateError> {
        get_kv_with(&self.conn, key)
    }

    /// Serializes `value` as JSON and inserts or replaces `key` in `state_kv`.
    pub fn set_kv<T: Serialize>(&self, key: &str, value: &T) -> Result<(), StateError> {
        set_kv_with(&self.conn, key, value)
    }

    /// Atomically reads, transforms, and writes `key` inside an `IMMEDIATE` SQLite transaction.
    pub fn update_kv<T, F>(&self, key: &str, update: F) -> Result<T, StateError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(Option<T>) -> T,
    {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current = get_kv_with(&tx, key)?;
        let next = update(current);
        set_kv_with(&tx, key, &next)?;
        tx.commit()?;
        Ok(next)
    }

    fn initialize(mut conn: Connection, path: Option<PathBuf>) -> Result<Self, StateError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version =
            sqlite::check_schema_version(&tx, CURRENT_SCHEMA_VERSION, |version, max_supported| {
                StateError::UnsupportedSchemaVersion {
                    version,
                    max_supported,
                }
            })?;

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
                CREATE TABLE IF NOT EXISTS state_kv (
                    key TEXT PRIMARY KEY,
                    value_json TEXT NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                PRAGMA user_version = 1;
            "})?;
        }

        tx.execute_batch(indoc! {"
            CREATE TABLE IF NOT EXISTS hook_traces (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms INTEGER NOT NULL,
                session_id TEXT,
                event TEXT NOT NULL,
                tool_name TEXT,
                matcher TEXT,
                source_kind TEXT NOT NULL,
                source TEXT NOT NULL,
                exit_code INTEGER,
                error TEXT,
                duration_ms INTEGER NOT NULL,
                on_error TEXT NOT NULL,
                decision TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hook_traces_ts_ms
                ON hook_traces (ts_ms DESC, id DESC);
        "})?;

        tx.commit()?;
        Ok(Self { conn, path })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

/// Reads hook trace count and up to `limit` most recent traces from `path` using a read-only
/// SQLite connection.
///
/// Returns `(0, Vec::new())` when the database file does not exist or does not yet have a
/// `hook_traces` table.
pub fn read_hook_traces_readonly(
    path: &Path,
    limit: usize,
) -> Result<(usize, Vec<HookTraceEvent>), StateError> {
    if std::fs::metadata(path)
        .err()
        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok((0, Vec::new()));
    }

    let conn = sqlite::open_sqlite_readonly(path)?;
    let has_table: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'hook_traces'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if has_table.is_none() {
        return Ok((0, Vec::new()));
    }

    let total = hook_trace_count_with(&conn)?;
    let entries = list_hook_traces_with(&conn, limit)?;
    Ok((total, entries))
}

fn insert_hook_trace(conn: &Connection, event: &HookTraceEvent) -> Result<i64, StateError> {
    conn.execute(
        indoc! {"
            INSERT INTO hook_traces (
                ts_ms, session_id, event, tool_name, matcher,
                source_kind, source, exit_code, error, duration_ms, on_error, decision
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
        "},
        params![
            event.ts_ms,
            event.session_id,
            event.event,
            event.tool_name,
            event.matcher,
            event.source_kind,
            event.source,
            event.exit_code,
            event.error,
            event.duration_ms,
            event.on_error,
            event.decision,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn list_hook_traces_with(
    conn: &Connection,
    limit: usize,
) -> Result<Vec<HookTraceEvent>, StateError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(indoc! {"
        SELECT ts_ms, session_id, event, tool_name, matcher,
               source_kind, source, exit_code, error, duration_ms, on_error, decision
        FROM hook_traces
        ORDER BY ts_ms DESC, id DESC
        LIMIT ?1
    "})?;
    let rows = stmt.query_map(params![sql_limit], |row| {
        Ok(HookTraceEvent {
            ts_ms: row.get(0)?,
            session_id: row.get(1)?,
            event: row.get(2)?,
            tool_name: row.get(3)?,
            matcher: row.get(4)?,
            source_kind: row.get(5)?,
            source: row.get(6)?,
            exit_code: row.get(7)?,
            error: row.get(8)?,
            duration_ms: row.get(9)?,
            on_error: row.get(10)?,
            decision: row.get(11)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StateError::from)
}

fn hook_trace_count_with(conn: &Connection) -> Result<usize, StateError> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM hook_traces", [], |row| row.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn get_kv_with<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>, StateError> {
    let raw: Option<String> = conn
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

fn set_kv_with<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<(), StateError> {
    let json = serde_json::to_string(value)?;
    let now = now_millis();
    conn.execute(
        indoc! {"
            INSERT INTO state_kv (key, value_json, updated_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at
        "},
        params![key, json, now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;

    use super::{
        HookTraceEvent, StateError, StateStore, ToolEvent, UsageEvent, read_hook_traces_readonly,
    };
    use crate::test_support::{
        TEST_MODEL, TEST_MODEL_ALT, TEST_PROVIDER, read_tool_events, read_usage_events,
    };

    #[test]
    fn record_usage_and_tool_events_persist_all_fields() {
        let store = StateStore::open_in_memory().expect("open in-memory state store");
        assert_eq!(store.path(), None);

        let first_usage = UsageEvent {
            ts_ms: 4_000,
            session_id: Some("session-1".into()),
            provider: TEST_PROVIDER.into(),
            model: TEST_MODEL.into(),
            input_tokens: 100,
            output_tokens: 40,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: Some(500),
            ttft_ms: None,
            is_error: false,
        };
        let second_usage = UsageEvent {
            ts_ms: 5_000,
            session_id: Some("session-42".into()),
            provider: TEST_PROVIDER.into(),
            model: TEST_MODEL_ALT.into(),
            input_tokens: 400,
            output_tokens: 150,
            cache_read_tokens: 50,
            cache_write_tokens: 0,
            reasoning_tokens: 90,
            cost_micros: Some(700),
            duration_ms: Some(1_500),
            ttft_ms: Some(210),
            is_error: true,
        };

        let first_usage_id = store
            .record_usage(&first_usage)
            .expect("record first usage");
        let second_usage_id = store
            .record_usage(&second_usage)
            .expect("record second usage");
        assert!(second_usage_id > first_usage_id);
        assert_eq!(read_usage_events(&store), vec![first_usage, second_usage]);

        let first_tool = ToolEvent {
            ts_ms: 4_100,
            session_id: None,
            tool_name: "read".into(),
            is_error: false,
            duration_ms: Some(12),
            output_bytes: Some(256),
        };
        let second_tool = ToolEvent {
            ts_ms: 5_100,
            session_id: Some("session-42".into()),
            tool_name: "bash".into(),
            is_error: true,
            duration_ms: Some(340),
            output_bytes: Some(2_048),
        };

        let first_tool_id = store
            .record_tool_event(&first_tool)
            .expect("record first tool");
        let second_tool_id = store
            .record_tool_event(&second_tool)
            .expect("record second tool");
        assert!(second_tool_id > first_tool_id);
        assert_eq!(read_tool_events(&store), vec![first_tool, second_tool]);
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
            let version: u32 = store
                .conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .expect("read user_version");
            assert_eq!(version, 1);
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

    #[test]
    fn hook_traces_record_prune_and_read_only_handle_missing_and_legacy_dbs() {
        let dir = TempDir::new().expect("create temp dir");
        let missing = dir.path().join("missing-state.db");

        let missing_inspection = StateStore::inspect(&missing);
        assert!(!missing_inspection.exists);
        assert!(missing_inspection.error.is_none());
        assert!(!missing.exists(), "inspect must not create missing db");
        assert_eq!(
            read_hook_traces_readonly(&missing, 10).expect("missing db returns empty"),
            (0, Vec::new())
        );

        let legacy_path = dir.path().join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&legacy_path).expect("create legacy db");
            conn.execute_batch(
                "CREATE TABLE state_kv (key TEXT PRIMARY KEY); PRAGMA user_version = 1;",
            )
            .expect("init legacy db");
        }
        assert_eq!(
            read_hook_traces_readonly(&legacy_path, 10).expect("legacy db without hook_traces"),
            (0, Vec::new())
        );

        let db_path = dir.path().join("state.db");
        let store = StateStore::open(&db_path).expect("open state store");
        for i in 0..4_i64 {
            let trace = HookTraceEvent {
                ts_ms: 1_000 + i,
                session_id: Some("s-1".into()),
                event: "PreToolUse".into(),
                tool_name: Some("bash".into()),
                matcher: Some("bash".into()),
                source_kind: "command".into(),
                source: format!("hook-{i}"),
                exit_code: Some(0),
                error: None,
                duration_ms: 5 + i,
                on_error: "allow".into(),
                decision: "allow".into(),
            };
            store
                .record_hook_trace_bounded(&trace, 2)
                .expect("record bounded trace");
        }

        assert_eq!(store.hook_trace_count().expect("count"), 2);
        let listed = store.list_hook_traces(10).expect("list traces");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].source, "hook-3");
        assert_eq!(listed[1].source, "hook-2");

        let inspection = StateStore::inspect(&db_path);
        assert!(inspection.exists);
        assert!(inspection.integrity_ok);
        assert_eq!(inspection.schema_version, Some(1));
        assert!(inspection.error.is_none());

        let (total, readonly) = read_hook_traces_readonly(&db_path, 1).expect("read only");
        assert_eq!(total, 2);
        assert_eq!(readonly.len(), 1);
        assert_eq!(readonly[0].source, "hook-3");

        let corrupt_path = dir.path().join("corrupt.db");
        std::fs::write(&corrupt_path, b"not a sqlite file").expect("write corrupt db");
        let corrupt = StateStore::inspect(&corrupt_path);
        assert!(corrupt.exists);
        assert!(!corrupt.integrity_ok);
        assert!(corrupt.error.is_some());
    }
}
