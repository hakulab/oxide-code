//! SQLite-backed persistence for conversation sessions and messages.

mod schema;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use indoc::indoc;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use thiserror::Error;

use self::schema::{migrate, store_message_blobs};
use crate::compaction::parse_compaction_summary;
use crate::message::{AttachmentSource, ContentBlock, Message, Role};
use crate::sqlite::{self, now_millis};

const MAX_PREVIEW_CHARS: usize = 80;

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

/// Summary metadata, message count, and compaction count for a persisted conversation session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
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
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at: i64,
    /// Total number of persisted messages in this session.
    pub message_count: usize,
    /// Total number of persisted compaction records in this session.
    pub compaction_count: usize,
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

/// A contiguous conversation epoch within a persisted session, bounded by compaction records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEpoch {
    /// One-based chronological epoch index.
    pub epoch_index: usize,
    /// First inclusive `messages.seq` covered by this epoch.
    pub start_seq: i64,
    /// Last inclusive `messages.seq` covered by this epoch.
    pub end_seq: i64,
    /// Whether this epoch is the active post-compaction tail or sole history without compaction.
    pub is_current: bool,
    /// Number of persisted messages in this epoch.
    pub message_count: usize,
    /// Timestamp in Unix epoch milliseconds (compaction time for archived epochs, or last message
    /// time for the current epoch).
    pub created_at: i64,
    /// Single-line preview of the first human user turn in this epoch, if any.
    pub first_user_preview: Option<String>,
    /// Single-line preview of the compaction summary for archived epochs, or `None` for the
    /// current epoch.
    pub summary_preview: Option<String>,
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
        let conn = sqlite::open_sqlite(path.as_ref(), |path, source| SessionError::CreateDir {
            path,
            source,
        })?;
        Self::initialize(conn)
    }

    /// Opens an ephemeral in-memory SQLite session store with foreign keys enabled and schema
    /// migrations applied.
    pub fn open_in_memory() -> Result<Self, SessionError> {
        let conn = sqlite::open_in_memory()?;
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
            indoc! {"
                INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "},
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
                indoc! {"
                    SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                           created_at, updated_at
                    FROM sessions
                    WHERE id = ?1
                "},
                params![id],
                row_to_session,
            )
            .optional()
            .map_err(SessionError::from)
    }

    /// Lists all sessions ordered by `updated_at` descending, breaking ties by `id` ascending.
    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, SessionError> {
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                   created_at, updated_at
            FROM sessions
            ORDER BY updated_at DESC, id ASC
        "})?;

        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Lists all sessions with their persisted message and compaction counts, ordered by
    /// `updated_at` descending and breaking ties by `id` ascending.
    pub fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT s.id, s.title, s.model, s.working_dir, s.parent_session_id,
                   s.created_at, s.updated_at,
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                   (SELECT COUNT(*) FROM compactions c WHERE c.session_id = s.id)
            FROM sessions s
            ORDER BY s.updated_at DESC, s.id ASC
        "})?;

        let rows = stmt.query_map([], |row| {
            let message_count: i64 = row.get(7)?;
            let compaction_count: i64 = row.get(8)?;
            Ok(SessionSummary {
                id: row.get(0)?,
                title: row.get(1)?,
                model: row.get(2)?,
                working_dir: row.get(3)?,
                parent_session_id: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
                message_count: usize::try_from(message_count).unwrap_or(0),
                compaction_count: usize::try_from(compaction_count).unwrap_or(0),
            })
        })?;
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
            indoc! {"
                UPDATE sessions
                SET title = ?1, updated_at = ?2
                WHERE id = ?3
            "},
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
            indoc! {"
                INSERT INTO messages (session_id, seq, role, content, created_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
            "},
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
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT id, session_id, seq, role, content, created_at
            FROM messages
            WHERE session_id = ?1
            ORDER BY seq ASC
        "})?;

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
            indoc! {"
                INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
            "},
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
                indoc! {"
                    SELECT id, session_id, up_to_seq, summary, trigger, created_at
                    FROM compactions
                    WHERE session_id = ?1
                    ORDER BY up_to_seq DESC, id DESC
                    LIMIT 1
                "},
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

    /// Lists chronological conversation epochs for `session_id`, derived from `compactions` and
    /// `messages`.
    ///
    /// Returns an empty vector when `session_id` has no persisted messages, a single current epoch
    /// when no compaction records exist, or `[Epoch 1, ..., Epoch k, Current]` when compacted with
    /// post-compaction messages.
    pub fn list_session_epochs(&self, session_id: &str) -> Result<Vec<SessionEpoch>, SessionError> {
        let messages = self.load_messages(session_id)?;
        if messages.is_empty() {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare(indoc! {"
            SELECT id, session_id, up_to_seq, summary, trigger, created_at
            FROM compactions
            WHERE session_id = ?1
            ORDER BY up_to_seq ASC, id ASC
        "})?;
        let raw_compactions: Vec<CompactionRecord> = stmt
            .query_map(params![session_id], |row| {
                Ok(CompactionRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    up_to_seq: row.get(2)?,
                    summary: row.get(3)?,
                    trigger: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        // Deduplicate repeated compactions at the same `up_to_seq`, keeping the latest record.
        let mut compactions: Vec<CompactionRecord> = Vec::new();
        for record in raw_compactions {
            if let Some(last) = compactions.last_mut()
                && last.up_to_seq == record.up_to_seq
            {
                *last = record;
            } else {
                compactions.push(record);
            }
        }

        if compactions.is_empty() {
            let first = &messages[0];
            let last = &messages[messages.len() - 1];
            return Ok(vec![SessionEpoch {
                epoch_index: 1,
                start_seq: first.seq,
                end_seq: last.seq,
                is_current: true,
                message_count: messages.len(),
                created_at: last.created_at,
                first_user_preview: first_user_turn_preview(&messages),
                summary_preview: None,
            }]);
        }

        let mut epochs = Vec::with_capacity(compactions.len() + 1);
        let mut cursor = 0usize;
        let mut prev_end: Option<i64> = None;

        for compaction in &compactions {
            let end =
                cursor + messages[cursor..].partition_point(|m| m.seq <= compaction.up_to_seq);
            let slice = &messages[cursor..end];
            cursor = end;

            let start_seq = slice
                .first()
                .map_or_else(|| prev_end.map_or(0, |lo| lo + 1), |m| m.seq);
            let end_seq = slice.last().map_or(compaction.up_to_seq, |m| m.seq);
            epochs.push(SessionEpoch {
                epoch_index: epochs.len() + 1,
                start_seq,
                end_seq,
                is_current: false,
                message_count: slice.len(),
                created_at: compaction.created_at,
                first_user_preview: first_user_turn_preview(slice),
                summary_preview: summary_preview(&compaction.summary),
            });
            prev_end = Some(compaction.up_to_seq);
        }

        let tail = &messages[cursor..];
        if let (Some(first), Some(last)) = (tail.first(), tail.last()) {
            epochs.push(SessionEpoch {
                epoch_index: epochs.len() + 1,
                start_seq: first.seq,
                end_seq: last.seq,
                is_current: true,
                message_count: tail.len(),
                created_at: last.created_at,
                first_user_preview: first_user_turn_preview(tail),
                summary_preview: None,
            });
        }

        Ok(epochs)
    }

    /// Loads raw persisted messages for `session_id` whose `seq` falls within `start_seq..=end_seq`,
    /// ordered by `seq` ascending.
    pub fn load_epoch_messages(
        &self,
        session_id: &str,
        start_seq: i64,
        end_seq: i64,
    ) -> Result<Vec<Message>, SessionError> {
        let mut stmt = self.conn.prepare(indoc! {"
            SELECT role, content
            FROM messages
            WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3
            ORDER BY seq ASC
        "})?;
        let rows = stmt.query_map(params![session_id, start_seq, end_seq], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        decode_message_rows(rows)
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

        let mut stmt = self.conn.prepare(indoc! {"
            SELECT role, content
            FROM messages
            WHERE session_id = ?1 AND seq > ?2
            ORDER BY seq ASC
        "})?;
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

    /// Loads the active conversation history for `session_id` and resolves any persisted
    /// [`AttachmentSource::BlobRef`] attachments back into inline [`AttachmentSource::Base64`]
    /// payloads.
    pub fn load_hydrated_active_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<Message>, SessionError> {
        self.load_active_messages(session_id)?
            .into_iter()
            .map(|message| self.hydrate_message(&message))
            .collect()
    }

    /// Loads up to the most recent `limit` active messages for `session_id` in chronological order.
    ///
    /// Respects the latest compaction summary boundary when present.
    pub fn load_recent_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, SessionError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let compaction = self.latest_compaction(session_id)?;

        let mut messages = if let Some(ref record) = compaction {
            let mut stmt = self.conn.prepare(indoc! {"
                SELECT role, content
                FROM messages
                WHERE session_id = ?1 AND seq > ?2
                ORDER BY seq DESC
                LIMIT ?3
            "})?;
            let rows = stmt.query_map(params![session_id, record.up_to_seq, sql_limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            decode_message_rows(rows)?
        } else {
            let mut stmt = self.conn.prepare(indoc! {"
                SELECT role, content
                FROM messages
                WHERE session_id = ?1
                ORDER BY seq DESC
                LIMIT ?2
            "})?;
            let rows = stmt.query_map(params![session_id, sql_limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            decode_message_rows(rows)?
        };

        messages.reverse();
        if let Some(record) = compaction
            && messages.len() < limit
        {
            messages.insert(0, Message::user(record.summary));
        }

        Ok(messages)
    }

    /// Rewinds `session_id` to `message_id`, deleting all messages with a greater `seq` and bumping
    /// the session's `updated_at` timestamp. Returns the number of deleted rows.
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

    /// Rewinds `session_id` to before the zero-based `user_turn_index`, deleting that user turn and
    /// all subsequent messages and bumping the session's `updated_at` timestamp. Tool-result-only
    /// user messages are excluded from the turn count. Returns the number of deleted rows.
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
        let record = fork_session_in_tx(&tx, source_id, up_to_seq, now)?;
        tx.commit()?;
        Ok(record.id)
    }

    /// Creates a new session forked from `session_id` up to and including `up_to_seq` and returns
    /// the newly created [`SessionRecord`].
    pub fn fork_session_at_seq(
        &self,
        session_id: &str,
        up_to_seq: i64,
    ) -> Result<SessionRecord, SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let record = fork_session_in_tx(&tx, session_id, Some(up_to_seq), now)?;
        tx.commit()?;
        Ok(record)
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
        let record = fork_session_in_tx(&tx, source_id, Some(target_seq), now)?;
        tx.commit()?;
        Ok(record.id)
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

fn first_user_turn_preview(messages: &[StoredMessage]) -> Option<String> {
    let user_msg = messages.iter().find(|m| is_user_turn(&m.message))?;
    let mut parts = Vec::new();
    for block in &user_msg.message.content {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    compact_preview(&parts.join(" "))
}

fn summary_preview(raw_summary: &str) -> Option<String> {
    if let Some(view) = parse_compaction_summary(raw_summary) {
        compact_preview(&view.summary)
    } else {
        compact_preview(raw_summary)
    }
}

fn compact_preview(text: &str) -> Option<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }

    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{prefix}..."))
    } else {
        Some(prefix)
    }
}

fn resolve_user_turn_seq(
    tx: &Transaction<'_>,
    session_id: &str,
    user_turn_index: usize,
) -> Result<i64, SessionError> {
    let mut stmt = tx.prepare(indoc! {"
        SELECT seq, role, content
        FROM messages
        WHERE session_id = ?1
        ORDER BY seq ASC
    "})?;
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
) -> Result<SessionRecord, SessionError> {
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

    let effective_seq: Option<i64> = tx.query_row(
        "SELECT MAX(seq) FROM messages WHERE session_id = ?1 AND (?2 IS NULL OR seq <= ?2)",
        params![source_id, up_to_seq],
        |row| row.get(0),
    )?;

    let new_id = generate_session_id();
    tx.execute(
        indoc! {"
            INSERT INTO sessions (
                id, title, model, working_dir, parent_session_id, forked_from_seq,
                created_at, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        "},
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

    tx.execute(
        indoc! {"
            INSERT INTO messages (session_id, seq, role, content, created_at)
            SELECT ?1, seq, role, content, created_at
            FROM messages
            WHERE session_id = ?2 AND (?3 IS NULL OR seq <= ?3)
            ORDER BY seq ASC
        "},
        params![new_id, source_id, up_to_seq],
    )?;

    if let Some(limit) = effective_seq {
        tx.execute(
            indoc! {"
                INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
                SELECT ?1, up_to_seq, summary, trigger, created_at
                FROM compactions
                WHERE session_id = ?2 AND up_to_seq <= ?3
                ORDER BY id ASC
            "},
            params![new_id, source_id, limit],
        )?;
    }

    Ok(SessionRecord {
        id: new_id,
        title,
        model,
        working_dir,
        parent_session_id: Some(source_id.to_owned()),
        forked_from_seq: effective_seq,
        created_at: now,
        updated_at: now,
    })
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

fn decode_message_rows(
    rows: impl Iterator<Item = rusqlite::Result<(String, String)>>,
) -> Result<Vec<Message>, SessionError> {
    let mut messages = Vec::new();
    for row in rows {
        let (role_raw, content_raw) = row?;
        let role = role_from_str(&role_raw)?;
        let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
        messages.push(Message { role, content });
    }
    Ok(messages)
}

#[cfg(test)]
mod tests;
