//! SQLite-backed persistence for conversation sessions and messages.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use thiserror::Error;

use crate::message::{ContentBlock, Message, Role};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Errors produced while opening or querying a [`SessionStore`].
#[derive(Debug, Error)]
pub enum SessionError {
    /// Failed to create parent directories for the database file.
    #[error("failed to create session store directory {path}: {source}")]
    CreateDir {
        /// Directory path that could not be created.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Database schema version is newer than this binary supports.
    #[error("unsupported session schema version {version} (max supported: {max_supported})")]
    UnsupportedSchemaVersion {
        /// Schema version read from `PRAGMA user_version`.
        version: u32,
        /// Highest schema version supported by this build.
        max_supported: u32,
    },
    /// Requested session does not exist.
    #[error("session not found: {id}")]
    NotFound {
        /// Identifier of the missing session.
        id: String,
    },
    /// Stored message row contained an unrecognized role string.
    #[error("invalid stored message role: {role}")]
    InvalidRole {
        /// Raw role value read from SQLite.
        role: String,
    },
    /// Failed to serialize or deserialize message content JSON.
    #[error("failed to encode or decode message content: {0}")]
    Json(#[from] serde_json::Error),
    /// Underlying SQLite error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Metadata for a persisted conversation session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// Unique session identifier.
    pub id: String,
    /// Human-readable session title.
    pub title: String,
    /// Model alias or identifier associated with the session.
    pub model: String,
    /// Working directory where the session was created.
    pub working_dir: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at: i64,
}

/// A persisted conversation message with its storage metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    /// Auto-incrementing row identifier.
    pub id: i64,
    /// Identifier of the owning session.
    pub session_id: String,
    /// Zero-based sequence number within the session.
    pub seq: i64,
    /// Decoded wire-neutral conversation message.
    pub message: Message,
    /// Insertion timestamp in Unix epoch milliseconds.
    pub created_at: i64,
}

/// SQLite-backed store for sessions and ordered conversation messages.
#[derive(Debug)]
pub struct SessionStore {
    conn: Connection,
}

impl SessionStore {
    /// Opens or creates a SQLite session store at `path`, creating missing parent directories,
    /// enabling WAL mode and foreign keys, and applying pending schema migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| SessionError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::initialize(conn)
    }

    /// Opens an ephemeral in-memory SQLite session store with foreign keys enabled and schema
    /// migrations applied.
    pub fn open_in_memory() -> Result<Self, SessionError> {
        let conn = Connection::open_in_memory()?;
        Self::initialize(conn)
    }

    /// Creates a new session record and returns it.
    pub fn create_session(
        &self,
        id: &str,
        title: &str,
        model: &str,
        working_dir: &str,
    ) -> Result<SessionRecord, SessionError> {
        let now = now_millis();
        self.conn.execute(
            "INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, title, model, working_dir, now, now],
        )?;

        Ok(SessionRecord {
            id: id.to_owned(),
            title: title.to_owned(),
            model: model.to_owned(),
            working_dir: working_dir.to_owned(),
            created_at: now,
            updated_at: now,
        })
    }

    /// Fetches a single session by identifier, returning `None` when it does not exist.
    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, SessionError> {
        self.conn
            .query_row(
                "SELECT id, title, model, working_dir, created_at, updated_at
                 FROM sessions
                 WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()
            .map_err(SessionError::from)
    }

    /// Lists all sessions ordered by `updated_at` descending, breaking ties by `id` ascending.
    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, SessionError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, model, working_dir, created_at, updated_at
             FROM sessions
             ORDER BY updated_at DESC, id ASC",
        )?;

        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Deletes a session and its cascaded messages, returning `true` if a session was removed.
    pub fn delete_session(&self, id: &str) -> Result<bool, SessionError> {
        let affected = self
            .conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    /// Updates a session's title and bumps its `updated_at` timestamp.
    pub fn update_title(&self, id: &str, title: &str) -> Result<(), SessionError> {
        let now = now_millis();
        let affected = self.conn.execute(
            "UPDATE sessions
             SET title = ?1, updated_at = ?2
             WHERE id = ?3",
            params![title, now, id],
        )?;

        if affected == 0 {
            return Err(SessionError::NotFound { id: id.to_owned() });
        }

        Ok(())
    }

    /// Appends a message to an existing session, assigning the next sequence number and bumping
    /// the session's `updated_at` timestamp.
    pub fn append_message(
        &self,
        session_id: &str,
        message: &Message,
    ) -> Result<StoredMessage, SessionError> {
        let content_json = serde_json::to_string(&message.content)?;
        let role = role_to_str(message.role);
        let now = now_millis();

        let tx = self.conn.unchecked_transaction()?;

        let updated = tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?;
        if updated == 0 {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            });
        }

        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;

        tx.execute(
            "INSERT INTO messages (session_id, seq, role, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, seq, role, content_json, now],
        )?;
        let id = tx.last_insert_rowid();

        tx.commit()?;

        Ok(StoredMessage {
            id,
            session_id: session_id.to_owned(),
            seq,
            message: message.clone(),
            created_at: now,
        })
    }

    /// Loads all messages for `session_id` ordered by `seq` ascending.
    pub fn load_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, SessionError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, seq, role, content, created_at
             FROM messages
             WHERE session_id = ?1
             ORDER BY seq ASC",
        )?;

        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        let mut messages = Vec::new();
        for row in rows {
            let (id, session_id, seq, role_raw, content_raw, created_at) = row?;
            let role = role_from_str(&role_raw)?;
            let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
            messages.push(StoredMessage {
                id,
                session_id,
                seq,
                message: Message { role, content },
                created_at,
            });
        }

        Ok(messages)
    }

    fn initialize(mut conn: Connection) -> Result<Self, SessionError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }
}

fn migrate(conn: &mut Connection) -> Result<(), SessionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(SessionError::UnsupportedSchemaVersion {
            version,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }

    if version < 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                 id TEXT PRIMARY KEY,
                 title TEXT NOT NULL,
                 model TEXT NOT NULL,
                 working_dir TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
                 ON sessions (updated_at DESC, id ASC);

             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 seq INTEGER NOT NULL,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 UNIQUE (session_id, seq)
             );

             PRAGMA user_version = 1;",
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        model: row.get(2)?,
        working_dir: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn role_from_str(raw: &str) -> Result<Role, SessionError> {
    match raw {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),

        other => Err(SessionError::InvalidRole {
            role: other.to_owned(),
        }),
    }
}

fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn create_get_and_update_session() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let created = store
            .create_session("session-1", "Initial title", "claude-sonnet", "/tmp/work")
            .expect("create session");

        assert_eq!(created.id, "session-1");
        assert_eq!(created.title, "Initial title");
        assert_eq!(created.model, "claude-sonnet");
        assert_eq!(created.working_dir, "/tmp/work");

        let fetched = store
            .get_session("session-1")
            .expect("get session")
            .expect("session exists");
        assert_eq!(fetched, created);

        store
            .update_title("session-1", "Renamed title")
            .expect("update title");
        let updated = store
            .get_session("session-1")
            .expect("get updated session")
            .expect("session exists");
        assert_eq!(updated.title, "Renamed title");
        assert!(updated.updated_at >= created.updated_at);
    }

    #[test]
    fn list_sessions_orders_by_updated_at_desc() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-a", "First", "model-a", "/work")
            .expect("create session-a");
        store
            .create_session("session-b", "Second", "model-b", "/work")
            .expect("create session-b");

        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at = 100 WHERE id = 'session-a'",
                [],
            )
            .expect("set session-a updated_at");
        store
            .conn
            .execute(
                "UPDATE sessions SET updated_at = 200 WHERE id = 'session-b'",
                [],
            )
            .expect("set session-b updated_at");

        let sessions = store.list_sessions().expect("list sessions");
        let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["session-b", "session-a"]);
    }

    #[test]
    fn append_and_load_messages_preserves_order_and_blocks() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session");

        let msg_0 = Message::user("Read Cargo.toml");
        let msg_1 = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    text: "Inspecting manifest".into(),
                    signature: Some("sig-1".into()),
                },
                ContentBlock::ToolCall {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": "Cargo.toml" }),
                    thought_signature: None,
                },
            ],
        };
        let msg_2 = Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "call-1".into(),
                content: "[workspace]".into(),
                is_error: false,
            }],
        };

        let s0 = store
            .append_message("session-1", &msg_0)
            .expect("append msg 0");
        let s1 = store
            .append_message("session-1", &msg_1)
            .expect("append msg 1");
        let s2 = store
            .append_message("session-1", &msg_2)
            .expect("append msg 2");

        assert_eq!(s0.seq, 0);
        assert_eq!(s1.seq, 1);
        assert_eq!(s2.seq, 2);

        let loaded = store.load_messages("session-1").expect("load messages");
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].message, msg_0);
        assert_eq!(loaded[1].message, msg_1);
        assert_eq!(loaded[2].message, msg_2);
    }

    #[test]
    fn delete_session_cascades_messages() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Temp", "model-a", "/work")
            .expect("create session");
        store
            .append_message("session-1", &Message::user("hello"))
            .expect("append message");

        assert!(store.delete_session("session-1").expect("delete session"));
        assert!(!store.delete_session("session-1").expect("delete missing"));
        assert!(
            store
                .get_session("session-1")
                .expect("get session")
                .is_none()
        );
        assert_eq!(
            store.load_messages("session-1").expect("load messages"),
            Vec::new()
        );
    }

    #[test]
    fn missing_session_returns_not_found() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");

        assert!(store.get_session("missing").expect("get missing").is_none());

        let title_err = store
            .update_title("missing", "New")
            .expect_err("update missing title");
        assert!(matches!(title_err, SessionError::NotFound { id } if id == "missing"));

        let append_err = store
            .append_message("missing", &Message::user("hi"))
            .expect_err("append to missing session");
        assert!(matches!(append_err, SessionError::NotFound { id } if id == "missing"));
    }

    #[test]
    fn file_store_persists_across_reopen_and_migrations_are_idempotent() {
        let dir = tempdir().expect("create tempdir");
        let db_path = dir.path().join("nested").join("sessions.db");

        {
            let store = SessionStore::open(&db_path).expect("open file store");
            store
                .create_session("session-1", "Persistent", "model-a", "/work")
                .expect("create session");
            store
                .append_message("session-1", &Message::user("persisted message"))
                .expect("append message");
        }

        let reopened = SessionStore::open(&db_path).expect("reopen file store");
        let journal_mode: String = reopened
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("read journal_mode");
        assert_eq!(journal_mode, "wal");

        let version: u32 = reopened
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        let session = reopened
            .get_session("session-1")
            .expect("get session")
            .expect("session persisted");
        assert_eq!(session.title, "Persistent");

        let messages = reopened.load_messages("session-1").expect("load messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message, Message::user("persisted message"));
    }

    #[test]
    fn rejects_newer_schema_version() {
        let mut store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .conn
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .expect("bump user_version");

        let err = migrate(&mut store.conn).expect_err("reject future schema version");
        assert!(matches!(
            err,
            SessionError::UnsupportedSchemaVersion {
                version,
                max_supported,
            } if version == CURRENT_SCHEMA_VERSION + 1 && max_supported == CURRENT_SCHEMA_VERSION
        ));
    }

    #[test]
    fn load_messages_rejects_corrupt_role_and_json() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Corrupt role", "model-a", "/work")
            .expect("create session-1");
        store
            .conn
            .execute(
                "INSERT INTO messages (session_id, seq, role, content, created_at)
                 VALUES ('session-1', 0, 'system', '[]', 1)",
                [],
            )
            .expect("insert invalid role");

        let role_err = store
            .load_messages("session-1")
            .expect_err("reject unknown role");
        assert!(matches!(role_err, SessionError::InvalidRole { role } if role == "system"));

        store
            .create_session("session-2", "Corrupt json", "model-a", "/work")
            .expect("create session-2");
        store
            .conn
            .execute(
                "INSERT INTO messages (session_id, seq, role, content, created_at)
                 VALUES ('session-2', 0, 'user', '{not-json', 1)",
                [],
            )
            .expect("insert invalid json");

        let json_err = store
            .load_messages("session-2")
            .expect_err("reject corrupt json");
        assert!(matches!(json_err, SessionError::Json(_)));
    }

    #[test]
    fn open_errors_when_parent_cannot_be_created() {
        let dir = tempdir().expect("create tempdir");
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, b"file").expect("create blocking file");

        let db_path = blocker.join("sessions.db");
        let err = SessionStore::open(&db_path).expect_err("parent is a regular file");
        assert!(matches!(err, SessionError::CreateDir { .. }));
    }
}
