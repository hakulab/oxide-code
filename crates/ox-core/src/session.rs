//! SQLite-backed persistence for conversation sessions and messages.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::fs;
use crate::message::{AttachmentSource, ContentBlock, Message, Role};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CURRENT_SCHEMA_VERSION: u32 = 2;

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    /// Requested message does not exist in the target session.
    #[error("message {message_id} not found in session {session_id}")]
    MessageNotFound {
        /// Identifier of the target session.
        session_id: String,
        /// Row identifier of the missing message.
        message_id: i64,
    },
    /// Requested user turn index is out of bounds for the session.
    #[error(
        "invalid rewind target turn {user_turn_index} for session {session_id} \
         (available turns: {available_turns})"
    )]
    InvalidRewindTarget {
        /// Identifier of the target session.
        session_id: String,
        /// Zero-based user turn index requested by the caller.
        user_turn_index: usize,
        /// Total number of user turns present in the session.
        available_turns: usize,
    },
    /// Stored message row contained an unrecognized role string.
    #[error("invalid stored message role: {role}")]
    InvalidRole {
        /// Raw role value read from SQLite.
        role: String,
    },
    /// Referenced content-addressed blob does not exist in the store.
    #[error("blob not found: {sha256}")]
    BlobNotFound {
        /// Lowercase hex SHA-256 digest of the missing blob.
        sha256: String,
    },
    /// Attachment payload contained invalid base64 data.
    #[error("invalid base64 attachment payload: {0}")]
    InvalidBase64(#[from] base64::DecodeError),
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
    /// Identifier of the parent session when this session was created by forking.
    pub parent_session_id: Option<String>,
    /// Inclusive sequence number in the parent session from which this session was forked.
    pub forked_from_seq: Option<i64>,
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

/// A persisted conversation compaction summary boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRecord {
    /// Auto-incrementing row identifier.
    pub id: i64,
    /// Identifier of the owning session.
    pub session_id: String,
    /// Inclusive `messages.seq` boundary summarized by this record.
    pub up_to_seq: i64,
    /// Persisted compaction summary message text.
    pub summary: String,
    /// Compaction trigger (`"manual"` or `"auto"`).
    pub trigger: String,
    /// Creation timestamp in Unix epoch milliseconds.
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
        fs::ensure_parent_dir(path).map_err(|source| SessionError::CreateDir {
            path: path.parent().unwrap_or(path).to_path_buf(),
            source,
        })?;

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
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now,
            updated_at: now,
        })
    }

    /// Fetches a single session by identifier, returning `None` when it does not exist.
    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, SessionError> {
        self.conn
            .query_row(
                "SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                        created_at, updated_at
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
            "SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                    created_at, updated_at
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

    /// Appends a message to an existing session, assigning the next sequence number and bumping the
    /// session's `updated_at` timestamp.
    ///
    /// Inline base64 attachments are decoded, deduplicated into the `blobs` table by SHA-256, and
    /// persisted as [`AttachmentSource::BlobRef`] blocks.
    pub fn append_message(
        &self,
        session_id: &str,
        message: &Message,
    ) -> Result<StoredMessage, SessionError> {
        let role = role_to_str(message.role);
        let now = now_millis();

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let persisted_content = store_message_blobs(&tx, &message.content, now)?;
        let content_json = serde_json::to_string(&persisted_content)?;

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
            message: Message {
                role: message.role,
                content: persisted_content,
            },
            created_at: now,
        })
    }

    /// Fetches raw bytes for a content-addressed blob by its lowercase hex SHA-256 digest.
    pub fn get_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>, SessionError> {
        self.conn
            .query_row(
                "SELECT data FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |row| row.get(0),
            )
            .optional()
            .map_err(SessionError::from)
    }

    /// Returns a copy of `message` with any [`AttachmentSource::BlobRef`] attachments resolved to
    /// inline [`AttachmentSource::Base64`] payloads.
    pub fn hydrate_message(&self, message: &Message) -> Result<Message, SessionError> {
        let mut content = Vec::with_capacity(message.content.len());
        for block in &message.content {
            match block {
                ContentBlock::Attachment {
                    media_type,
                    filename,
                    source: AttachmentSource::BlobRef { sha256, .. },
                } => {
                    let Some(bytes) = self.get_blob(sha256)? else {
                        return Err(SessionError::BlobNotFound {
                            sha256: sha256.clone(),
                        });
                    };
                    content.push(ContentBlock::Attachment {
                        media_type: media_type.clone(),
                        filename: filename.clone(),
                        source: AttachmentSource::Base64 {
                            data: BASE64_STANDARD.encode(bytes),
                        },
                    });
                }

                other => content.push(other.clone()),
            }
        }
        Ok(Message {
            role: message.role,
            content,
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

    /// Records a non-destructive compaction summary covering messages up to and including
    /// `up_to_seq`, bumping the session's `updated_at` timestamp.
    pub fn record_compaction(
        &self,
        session_id: &str,
        up_to_seq: i64,
        summary: &str,
        trigger: &str,
    ) -> Result<CompactionRecord, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        touch_session(&tx, session_id, now)?;

        tx.execute(
            "INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, up_to_seq, summary, trigger, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(CompactionRecord {
            id,
            session_id: session_id.to_owned(),
            up_to_seq,
            summary: summary.to_owned(),
            trigger: trigger.to_owned(),
            created_at: now,
        })
    }

    /// Returns the most recent compaction record for `session_id`, if any.
    pub fn latest_compaction(
        &self,
        session_id: &str,
    ) -> Result<Option<CompactionRecord>, SessionError> {
        self.conn
            .query_row(
                "SELECT id, session_id, up_to_seq, summary, trigger, created_at
                 FROM compactions
                 WHERE session_id = ?1
                 ORDER BY up_to_seq DESC, id DESC
                 LIMIT 1",
                params![session_id],
                |row| {
                    Ok(CompactionRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        up_to_seq: row.get(2)?,
                        summary: row.get(3)?,
                        trigger: row.get(4)?,
                        created_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(SessionError::from)
    }

    /// Loads the active conversation history for `session_id`, applying the latest compaction
    /// summary boundary when present.
    pub fn load_active_messages(&self, session_id: &str) -> Result<Vec<Message>, SessionError> {
        let Some(compaction) = self.latest_compaction(session_id)? else {
            return Ok(self
                .load_messages(session_id)?
                .into_iter()
                .map(|stored| stored.message)
                .collect());
        };

        let mut stmt = self.conn.prepare(
            "SELECT role, content
             FROM messages
             WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![session_id, compaction.up_to_seq], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;

        let mut active = vec![Message::user(compaction.summary)];
        for row in rows {
            let (role_raw, content_raw) = row?;
            let role = role_from_str(&role_raw)?;
            let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
            active.push(Message { role, content });
        }

        Ok(active)
    }

    /// Rewinds `session_id` to `message_id`, deleting all messages with a greater `seq` and
    /// bumping the session's `updated_at` timestamp. Returns the number of deleted rows.
    pub fn rewind_to_message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<usize, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let target_seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM messages WHERE session_id = ?1 AND id = ?2",
                params![session_id, message_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(target_seq) = target_seq else {
            return Err(SessionError::MessageNotFound {
                session_id: session_id.to_owned(),
                message_id,
            });
        };

        let deleted = tx.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
            params![session_id, target_seq],
        )?;
        tx.execute(
            "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq >= ?2",
            params![session_id, target_seq],
        )?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Rewinds `session_id` to the zero-based `user_turn_index`, deleting all messages after that
    /// user turn and bumping the session's `updated_at` timestamp. Tool-result-only user messages
    /// are excluded from the turn count. Returns the number of deleted rows.
    pub fn rewind_to_user_turn(
        &self,
        session_id: &str,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_turn_inner(session_id, user_turn_index, false)
    }

    /// Rewinds `session_id` to before the zero-based `user_turn_index`, deleting that user turn
    /// and all subsequent messages and bumping the session's `updated_at` timestamp. Tool-result-
    /// only user messages are excluded from the turn count. Returns the number of deleted rows.
    pub fn rewind_before_user_turn(
        &self,
        session_id: &str,
        user_turn_index: usize,
    ) -> Result<usize, SessionError> {
        self.rewind_user_turn_inner(session_id, user_turn_index, true)
    }

    fn rewind_user_turn_inner(
        &self,
        session_id: &str,
        user_turn_index: usize,
        delete_target: bool,
    ) -> Result<usize, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        touch_session(&tx, session_id, now)?;

        let target_seq = resolve_user_turn_seq(&tx, session_id, user_turn_index)?;

        let sql = if delete_target {
            "DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2"
        } else {
            "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2"
        };
        let deleted = tx.execute(sql, params![session_id, target_seq])?;
        tx.execute(
            "DELETE FROM compactions WHERE session_id = ?1 AND up_to_seq >= ?2",
            params![session_id, target_seq],
        )?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Creates a new session forked from `source_id`, copying metadata and all messages up to and
    /// including `up_to_seq` (or all messages when `up_to_seq` is `None`).
    ///
    /// Content-addressed blob references are preserved without duplicating rows in `blobs`.
    /// Returns the newly created session identifier.
    pub fn fork_session(
        &self,
        source_id: &str,
        up_to_seq: Option<i64>,
    ) -> Result<String, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let new_id = fork_session_in_tx(&tx, source_id, up_to_seq, now)?;
        tx.commit()?;
        Ok(new_id)
    }

    /// Creates a new session forked from `source_id` at the zero-based human `user_turn_index`.
    ///
    /// Tool-result-only user messages are excluded from the turn count. Returns the newly created
    /// session identifier.
    pub fn fork_session_at_user_turn(
        &self,
        source_id: &str,
        user_turn_index: usize,
    ) -> Result<String, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            params![source_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(SessionError::NotFound {
                id: source_id.to_owned(),
            });
        }
        let target_seq = resolve_user_turn_seq(&tx, source_id, user_turn_index)?;
        let new_id = fork_session_in_tx(&tx, source_id, Some(target_seq), now)?;
        tx.commit()?;
        Ok(new_id)
    }

    fn initialize(mut conn: Connection) -> Result<Self, SessionError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }
}

/// Generates a unique, human-readable session identifier.
pub fn generate_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let pid = std::process::id();
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:013x}-{pid:04x}-{seq:04x}")
}

/// Returns `true` when `message` is a human user turn rather than tool-result feedback.
pub fn is_user_turn(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .any(|block| !matches!(block, ContentBlock::ToolResult { .. }))
}

fn resolve_user_turn_seq(
    tx: &Transaction<'_>,
    session_id: &str,
    user_turn_index: usize,
) -> Result<i64, SessionError> {
    let mut stmt = tx.prepare(
        "SELECT seq, role, content
         FROM messages
         WHERE session_id = ?1
         ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut sequences = Vec::new();
    for row in rows {
        let (seq, role_raw, content_raw) = row?;
        let role = role_from_str(&role_raw)?;
        let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
        if is_user_turn(&Message { role, content }) {
            sequences.push(seq);
        }
    }

    sequences
        .get(user_turn_index)
        .copied()
        .ok_or_else(|| SessionError::InvalidRewindTarget {
            session_id: session_id.to_owned(),
            user_turn_index,
            available_turns: sequences.len(),
        })
}

fn fork_session_in_tx(
    tx: &Transaction<'_>,
    source_id: &str,
    up_to_seq: Option<i64>,
    now: i64,
) -> Result<String, SessionError> {
    let source: Option<(String, String, String)> = tx
        .query_row(
            "SELECT title, model, working_dir FROM sessions WHERE id = ?1",
            params![source_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((title, model, working_dir)) = source else {
        return Err(SessionError::NotFound {
            id: source_id.to_owned(),
        });
    };

    let effective_seq: Option<i64> = match up_to_seq {
        Some(limit) => tx.query_row(
            "SELECT MAX(seq) FROM messages WHERE session_id = ?1 AND seq <= ?2",
            params![source_id, limit],
            |row| row.get(0),
        )?,

        None => tx.query_row(
            "SELECT MAX(seq) FROM messages WHERE session_id = ?1",
            params![source_id],
            |row| row.get(0),
        )?,
    };

    let new_id = generate_session_id();
    tx.execute(
        "INSERT INTO sessions (
             id, title, model, working_dir, parent_session_id, forked_from_seq,
             created_at, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            new_id,
            title,
            model,
            working_dir,
            source_id,
            effective_seq,
            now,
            now
        ],
    )?;

    match up_to_seq {
        Some(limit) => {
            tx.execute(
                "INSERT INTO messages (session_id, seq, role, content, created_at)
                 SELECT ?1, seq, role, content, created_at
                 FROM messages
                 WHERE session_id = ?2 AND seq <= ?3
                 ORDER BY seq ASC",
                params![new_id, source_id, limit],
            )?;
        }

        None => {
            tx.execute(
                "INSERT INTO messages (session_id, seq, role, content, created_at)
                 SELECT ?1, seq, role, content, created_at
                 FROM messages
                 WHERE session_id = ?2
                 ORDER BY seq ASC",
                params![new_id, source_id],
            )?;
        }
    }

    if let Some(limit) = effective_seq {
        tx.execute(
            "INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
             SELECT ?1, up_to_seq, summary, trigger, created_at
             FROM compactions
             WHERE session_id = ?2 AND up_to_seq <= ?3
             ORDER BY id ASC",
            params![new_id, source_id, limit],
        )?;
    }

    Ok(new_id)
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
                 parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
                 forked_from_seq INTEGER,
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

             CREATE TABLE IF NOT EXISTS blobs (
                 sha256 TEXT PRIMARY KEY,
                 media_type TEXT NOT NULL,
                 size_bytes INTEGER NOT NULL,
                 data BLOB NOT NULL,
                 created_at INTEGER NOT NULL
             );

             PRAGMA user_version = 1;",
        )?;
    }

    if version < 2 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS compactions (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 up_to_seq INTEGER NOT NULL,
                 summary TEXT NOT NULL,
                 trigger TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_compactions_session_seq
                 ON compactions (session_id, up_to_seq DESC, id DESC);

             PRAGMA user_version = 2;",
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn store_message_blobs(
    tx: &Transaction<'_>,
    blocks: &[ContentBlock],
    now: i64,
) -> Result<Vec<ContentBlock>, SessionError> {
    let mut persisted = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Attachment {
                media_type,
                filename,
                source: AttachmentSource::Base64 { data },
            } => {
                let raw = BASE64_STANDARD.decode(data)?;
                let sha256 = sha256_hex(&raw);
                let size_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
                let size_bytes_i64 = i64::try_from(raw.len()).unwrap_or(i64::MAX);
                tx.execute(
                    "INSERT OR IGNORE INTO blobs (sha256, media_type, size_bytes, data, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![sha256, media_type, size_bytes_i64, raw, now],
                )?;
                persisted.push(ContentBlock::Attachment {
                    media_type: media_type.clone(),
                    filename: filename.clone(),
                    source: AttachmentSource::BlobRef { sha256, size_bytes },
                });
            }

            other => persisted.push(other.clone()),
        }
    }
    Ok(persisted)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn touch_session(tx: &Transaction<'_>, session_id: &str, now: i64) -> Result<(), SessionError> {
    let updated = tx.execute(
        "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
        params![now, session_id],
    )?;
    if updated == 0 {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        });
    }
    Ok(())
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        model: row.get(2)?,
        working_dir: row.get(3)?,
        parent_session_id: row.get(4)?,
        forked_from_seq: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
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
        std::fs::write(&blocker, b"file").expect("create blocking file");

        let db_path = blocker.join("sessions.db");
        let err = SessionStore::open(&db_path).expect_err("parent is a regular file");
        assert!(matches!(err, SessionError::CreateDir { .. }));
    }

    #[test]
    fn is_user_turn_excludes_tool_result_only_and_assistant_messages() {
        assert!(is_user_turn(&Message::user("hello")));
        assert!(!is_user_turn(&Message::assistant("hi")));
        assert!(!is_user_turn(&Message {
            role: Role::User,
            content: Vec::new(),
        }));
        assert!(!is_user_turn(&Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "call-1".into(),
                content: "ok".into(),
                is_error: false,
            }],
        }));
        assert!(is_user_turn(&Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "call-1".into(),
                    content: "ok".into(),
                    is_error: false,
                },
                ContentBlock::Text {
                    text: "follow up".into(),
                },
            ],
        }));
    }

    #[test]
    fn rewind_to_message_deletes_subsequent_rows_and_preserves_seq_order() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session-1");
        store
            .create_session("session-2", "Other", "model-a", "/work")
            .expect("create session-2");

        let m0 = store
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append m0");
        let m1 = store
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append m1");
        let _m2 = store
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append m2");
        let other = store
            .append_message("session-2", &Message::user("other"))
            .expect("append other");

        let deleted = store
            .rewind_to_message("session-1", m1.id)
            .expect("rewind to m1");
        assert_eq!(deleted, 1);

        let remaining = store.load_messages("session-1").expect("load messages");
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, m0.id);
        assert_eq!(remaining[1].id, m1.id);

        let next = store
            .append_message("session-1", &Message::user("new turn 1"))
            .expect("append after rewind");
        assert_eq!(next.seq, 2);

        let missing_session = store
            .rewind_to_message("missing", m0.id)
            .expect_err("missing session");
        assert!(matches!(missing_session, SessionError::NotFound { id } if id == "missing"));

        let wrong_session = store
            .rewind_to_message("session-1", other.id)
            .expect_err("message belongs to another session");
        assert!(matches!(
            wrong_session,
            SessionError::MessageNotFound {
                session_id,
                message_id,
            } if session_id == "session-1" && message_id == other.id
        ));
    }

    #[test]
    fn rewind_to_user_turn_skips_tool_results_and_validates_bounds() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session-1");

        store
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append turn 0");
        store
            .append_message("session-1", &Message::assistant("tool call"))
            .expect("append tool call");
        store
            .append_message(
                "session-1",
                &Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        call_id: "call-1".into(),
                        content: "tool output".into(),
                        is_error: false,
                    }],
                },
            )
            .expect("append tool result");
        store
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append reply 0");
        store
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append turn 1");
        store
            .append_message("session-1", &Message::assistant("reply 1"))
            .expect("append reply 1");

        let oob = store
            .rewind_to_user_turn("session-1", 2)
            .expect_err("turn index out of bounds");
        assert!(matches!(
            oob,
            SessionError::InvalidRewindTarget {
                session_id,
                user_turn_index: 2,
                available_turns: 2,
            } if session_id == "session-1"
        ));

        let deleted = store
            .rewind_to_user_turn("session-1", 1)
            .expect("rewind to turn 1");
        assert_eq!(deleted, 1);
        let after_turn_1 = store.load_messages("session-1").expect("load messages");
        assert_eq!(after_turn_1.len(), 5);
        assert_eq!(after_turn_1[4].message, Message::user("turn 1"));

        let deleted_zero = store
            .rewind_to_user_turn("session-1", 0)
            .expect("rewind to turn 0");
        assert_eq!(deleted_zero, 4);
        let after_turn_0 = store.load_messages("session-1").expect("load messages");
        assert_eq!(after_turn_0.len(), 1);
        assert_eq!(after_turn_0[0].message, Message::user("turn 0"));

        let missing = store
            .rewind_to_user_turn("missing", 0)
            .expect_err("missing session");
        assert!(matches!(missing, SessionError::NotFound { id } if id == "missing"));
    }

    #[test]
    fn rewind_to_last_message_is_noop_and_preserves_seq_contiguity() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session-1");

        let m0 = store
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append m0");
        let m1 = store
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append m1");

        let deleted = store
            .rewind_to_message("session-1", m1.id)
            .expect("rewind to last message");
        assert_eq!(deleted, 0);

        let remaining = store.load_messages("session-1").expect("load messages");
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, m0.id);
        assert_eq!(remaining[1].id, m1.id);

        let m2 = store
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append m2 after noop rewind");
        assert_eq!(m2.seq, 2);
    }

    #[test]
    fn rewind_to_user_turn_preserves_seq_contiguity_on_append() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session-1");

        store
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append turn 0");
        store
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append reply 0");
        store
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append turn 1");

        let deleted = store
            .rewind_to_user_turn("session-1", 0)
            .expect("rewind to turn 0");
        assert_eq!(deleted, 2);

        let next = store
            .append_message("session-1", &Message::assistant("new reply 0"))
            .expect("append after rewind");
        assert_eq!(next.seq, 1);

        let loaded = store.load_messages("session-1").expect("load messages");
        let sequences: Vec<i64> = loaded.iter().map(|msg| msg.seq).collect();
        assert_eq!(sequences, vec![0, 1]);
    }

    #[test]
    fn rewind_before_user_turn_preserves_prior_reply_and_clears_on_zero() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Chat", "model-a", "/work")
            .expect("create session-1");

        store
            .append_message("session-1", &Message::user("turn 0"))
            .expect("append turn 0");
        store
            .append_message("session-1", &Message::assistant("reply 0"))
            .expect("append reply 0");
        store
            .append_message("session-1", &Message::user("turn 1"))
            .expect("append turn 1");
        store
            .append_message("session-1", &Message::assistant("reply 1"))
            .expect("append reply 1");

        let deleted = store
            .rewind_before_user_turn("session-1", 1)
            .expect("rewind before turn 1");
        assert_eq!(deleted, 2);
        let remaining: Vec<Message> = store
            .load_messages("session-1")
            .expect("load after turn 1 rewind")
            .into_iter()
            .map(|msg| msg.message)
            .collect();
        assert_eq!(
            remaining,
            vec![Message::user("turn 0"), Message::assistant("reply 0")]
        );

        let cleared = store
            .rewind_before_user_turn("session-1", 0)
            .expect("rewind before turn 0");
        assert_eq!(cleared, 2);
        assert_eq!(
            store
                .load_messages("session-1")
                .expect("load after turn 0 rewind")
                .len(),
            0
        );
    }

    #[test]
    fn append_message_deduplicates_blobs_and_hydrates_round_trip() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Images", "model-a", "/work")
            .expect("create session-1");

        let raw_bytes = b"\x89PNG\r\n\x1a\nhello-image";
        let encoded = BASE64_STANDARD.encode(raw_bytes);
        let expected_sha = sha256_hex(raw_bytes);

        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "Describe this".into(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: Some("shot.png".into()),
                    source: AttachmentSource::Base64 {
                        data: encoded.clone(),
                    },
                },
            ],
        };

        let first = store
            .append_message("session-1", &msg)
            .expect("append first attachment");
        let second = store
            .append_message("session-1", &msg)
            .expect("append duplicate attachment");

        let expected_block = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("shot.png".into()),
            source: AttachmentSource::BlobRef {
                sha256: expected_sha.clone(),
                size_bytes: u64::try_from(raw_bytes.len()).expect("len fits u64"),
            },
        };
        assert_eq!(first.message.content[1], expected_block);
        assert_eq!(second.message.content[1], expected_block);

        let blob_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .expect("count blobs");
        assert_eq!(blob_count, 1);

        assert_eq!(
            store.get_blob(&expected_sha).expect("get existing blob"),
            Some(raw_bytes.to_vec())
        );
        assert_eq!(store.get_blob("missing").expect("get missing blob"), None);

        let loaded = store.load_messages("session-1").expect("load messages");
        assert_eq!(loaded[0].message.content[1], expected_block);

        let hydrated = store
            .hydrate_message(&loaded[0].message)
            .expect("hydrate message");
        assert_eq!(hydrated, msg);
    }

    #[test]
    fn hydrate_message_errors_on_missing_blob() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        let msg = Message {
            role: Role::User,
            content: vec![ContentBlock::Attachment {
                media_type: "application/pdf".into(),
                filename: None,
                source: AttachmentSource::BlobRef {
                    sha256: "deadbeef".into(),
                    size_bytes: 12,
                },
            }],
        };

        let err = store
            .hydrate_message(&msg)
            .expect_err("missing blob should fail");
        assert!(matches!(err, SessionError::BlobNotFound { sha256 } if sha256 == "deadbeef"));
    }

    #[test]
    fn append_message_rejects_invalid_base64_attachment() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("session-1", "Bad base64", "model-a", "/work")
            .expect("create session-1");

        let msg = Message {
            role: Role::User,
            content: vec![ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: None,
                source: AttachmentSource::Base64 {
                    data: "not valid base64!!!".into(),
                },
            }],
        };

        let err = store
            .append_message("session-1", &msg)
            .expect_err("invalid base64 should fail");
        assert!(matches!(err, SessionError::InvalidBase64(_)));
        assert_eq!(
            store.load_messages("session-1").expect("load messages"),
            Vec::new()
        );
    }

    #[test]
    fn fork_session_copies_metadata_messages_and_shares_blobs() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("parent-1", "Original", "claude-sonnet", "/work")
            .expect("create parent");

        let raw_bytes = b"\x89PNG\r\n\x1a\nfork-blob";
        let payload = BASE64_STANDARD.encode(raw_bytes);
        let msg_0 = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "turn 0".into(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: Some("img.png".into()),
                    source: AttachmentSource::Base64 { data: payload },
                },
            ],
        };
        let msg_1 = Message::assistant("reply 0");
        let msg_2 = Message::user("turn 1");

        store.append_message("parent-1", &msg_0).expect("append m0");
        store.append_message("parent-1", &msg_1).expect("append m1");
        store.append_message("parent-1", &msg_2).expect("append m2");

        let full_fork_id = store.fork_session("parent-1", None).expect("full fork");
        assert_ne!(full_fork_id, "parent-1");
        let full_meta = store
            .get_session(&full_fork_id)
            .expect("get full fork")
            .expect("full fork exists");
        assert_eq!(full_meta.title, "Original");
        assert_eq!(full_meta.model, "claude-sonnet");
        assert_eq!(full_meta.working_dir, "/work");
        assert_eq!(full_meta.parent_session_id.as_deref(), Some("parent-1"));
        assert_eq!(full_meta.forked_from_seq, Some(2));

        let full_msgs = store
            .load_messages(&full_fork_id)
            .expect("load full fork messages");
        assert_eq!(full_msgs.len(), 3);
        assert_eq!(full_msgs[0].seq, 0);
        assert_eq!(full_msgs[1].seq, 1);
        assert_eq!(full_msgs[2].seq, 2);
        let hydrated = store
            .hydrate_message(&full_msgs[0].message)
            .expect("hydrate forked attachment");
        assert_eq!(hydrated, msg_0);

        let blob_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
            .expect("count blobs");
        assert_eq!(blob_count, 1);

        let partial_fork_id = store
            .fork_session("parent-1", Some(1))
            .expect("partial fork at seq 1");
        let partial_meta = store
            .get_session(&partial_fork_id)
            .expect("get partial fork")
            .expect("partial fork exists");
        assert_eq!(partial_meta.parent_session_id.as_deref(), Some("parent-1"));
        assert_eq!(partial_meta.forked_from_seq, Some(1));
        let partial_msgs = store
            .load_messages(&partial_fork_id)
            .expect("load partial fork messages");
        assert_eq!(partial_msgs.len(), 2);
        assert_eq!(partial_msgs[1].message, msg_1);

        // Appending to the fork does not affect the parent.
        store
            .append_message(&partial_fork_id, &Message::user("diverged"))
            .expect("append to fork");
        assert_eq!(
            store.load_messages("parent-1").expect("load parent").len(),
            3
        );
        assert_eq!(
            store
                .load_messages(&partial_fork_id)
                .expect("load fork")
                .len(),
            3
        );
    }

    #[test]
    fn fork_session_handles_empty_source_and_missing_source() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("empty-parent", "Empty", "model-a", "/work")
            .expect("create empty parent");

        let forked_id = store
            .fork_session("empty-parent", None)
            .expect("fork empty session");
        let meta = store
            .get_session(&forked_id)
            .expect("get fork")
            .expect("fork exists");
        assert_eq!(meta.parent_session_id.as_deref(), Some("empty-parent"));
        assert_eq!(meta.forked_from_seq, None);
        assert_eq!(
            store.load_messages(&forked_id).expect("load messages"),
            Vec::new()
        );

        let err = store
            .fork_session("nonexistent", None)
            .expect_err("missing source must fail");
        assert!(matches!(err, SessionError::NotFound { id } if id == "nonexistent"));
    }

    #[test]
    fn fork_session_at_user_turn_respects_turn_index_and_errors() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("parent-2", "Turns", "model-a", "/work")
            .expect("create parent");
        store
            .append_message("parent-2", &Message::user("turn 0"))
            .expect("append turn 0");
        store
            .append_message("parent-2", &Message::assistant("reply 0"))
            .expect("append reply 0");
        store
            .append_message("parent-2", &Message::user("turn 1"))
            .expect("append turn 1");

        let forked_id = store
            .fork_session_at_user_turn("parent-2", 0)
            .expect("fork at turn 0");
        let meta = store
            .get_session(&forked_id)
            .expect("get fork")
            .expect("fork exists");
        assert_eq!(meta.parent_session_id.as_deref(), Some("parent-2"));
        assert_eq!(meta.forked_from_seq, Some(0));
        let msgs = store.load_messages(&forked_id).expect("load messages");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].message, Message::user("turn 0"));

        let missing = store
            .fork_session_at_user_turn("missing", 0)
            .expect_err("missing session");
        assert!(matches!(missing, SessionError::NotFound { id } if id == "missing"));

        let oob = store
            .fork_session_at_user_turn("parent-2", 5)
            .expect_err("out of bounds turn");
        assert!(matches!(
            oob,
            SessionError::InvalidRewindTarget {
                user_turn_index: 5,
                available_turns: 2,
                ..
            }
        ));
    }

    #[test]
    fn fork_session_clamps_seq_and_survives_parent_deletion() {
        let store = SessionStore::open_in_memory().expect("open in-memory store");
        store
            .create_session("parent-del", "Parent", "model-a", "/work")
            .expect("create parent");
        store
            .append_message("parent-del", &Message::user("only turn"))
            .expect("append m0");

        let clamped_id = store
            .fork_session("parent-del", Some(99))
            .expect("fork with seq above max");
        let clamped_meta = store
            .get_session(&clamped_id)
            .expect("get clamped fork")
            .expect("fork exists");
        assert_eq!(clamped_meta.forked_from_seq, Some(0));

        assert!(
            store
                .delete_session("parent-del")
                .expect("delete parent session")
        );
        let orphan = store
            .get_session(&clamped_id)
            .expect("get child after parent delete")
            .expect("child fork survives");
        assert_eq!(orphan.parent_session_id, None);
        assert_eq!(orphan.forked_from_seq, Some(0));
        assert_eq!(
            store.load_messages(&clamped_id).expect("load child").len(),
            1
        );
    }

    #[test]
    fn v1_to_v2_migration_and_compaction_persistence_rewind_fork() {
        let dir = tempdir().expect("create tempdir");
        let db_path = dir.path().join("sessions.db");

        // Seed a v1 database manually to verify v1 -> v2 migration.
        {
            let conn = Connection::open(&db_path).expect("open raw sqlite");
            conn.execute_batch(
                "CREATE TABLE sessions (
                     id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     model TEXT NOT NULL,
                     working_dir TEXT NOT NULL,
                     parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
                     forked_from_seq INTEGER,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE messages (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                     seq INTEGER NOT NULL,
                     role TEXT NOT NULL,
                     content TEXT NOT NULL,
                     created_at INTEGER NOT NULL,
                     UNIQUE (session_id, seq)
                 );
                 CREATE TABLE blobs (
                     sha256 TEXT PRIMARY KEY,
                     media_type TEXT NOT NULL,
                     size_bytes INTEGER NOT NULL,
                     data BLOB NOT NULL,
                     created_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 1;",
            )
            .expect("seed v1 schema");
        }

        let store = SessionStore::open(&db_path).expect("migrate v1 to v2");
        store
            .create_session("s1", "Compaction test", "mock-model", "/work")
            .expect("create session");
        store.append_message("s1", &Message::user("u0")).unwrap();
        store
            .append_message("s1", &Message::assistant("a0"))
            .unwrap();
        store.append_message("s1", &Message::user("u1")).unwrap();
        store
            .append_message("s1", &Message::assistant("a1"))
            .unwrap();
        store.append_message("s1", &Message::user("u2")).unwrap();

        let rec = store
            .record_compaction(
                "s1",
                1,
                "<compaction-summary>S1</compaction-summary>",
                "auto",
            )
            .expect("record compaction");
        assert_eq!(rec.up_to_seq, 1);
        assert_eq!(store.latest_compaction("s1").unwrap(), Some(rec.clone()));

        // Active messages replace seq 0..=1 with the summary and keep seq 2, 3, 4.
        let active = store.load_active_messages("s1").expect("load active");
        assert_eq!(active.len(), 4);
        assert_eq!(
            active[0],
            Message::user("<compaction-summary>S1</compaction-summary>")
        );
        assert_eq!(active[1], Message::user("u1"));
        assert_eq!(active[3], Message::user("u2"));
        // Full history remains non-destructively intact.
        assert_eq!(store.load_messages("s1").unwrap().len(), 5);

        // Fork at seq 2 copies the valid compaction (up_to_seq 1 <= 2).
        let fork_ok = store.fork_session("s1", Some(2)).expect("fork at seq 2");
        assert_eq!(
            store
                .latest_compaction(&fork_ok)
                .unwrap()
                .map(|c| c.up_to_seq),
            Some(1)
        );
        // Fork at seq 0 excludes the compaction (up_to_seq 1 > 0).
        let fork_before = store.fork_session("s1", Some(0)).expect("fork at seq 0");
        assert!(store.latest_compaction(&fork_before).unwrap().is_none());

        // Rewind to user turn 0 (seq 0) invalidates compaction (up_to_seq 1 >= 0).
        store.rewind_to_user_turn("s1", 0).expect("rewind to u0");
        assert!(store.latest_compaction("s1").unwrap().is_none());
    }
}
