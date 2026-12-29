//! SQLite-backed persistence for conversation sessions and messages.

mod branch;
mod compaction;
mod lease;
mod maintenance;
mod schema;
mod snapshots;
mod tree;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD,
};
use indoc::{formatdoc, indoc};
use ox_sys::sync::lock_unpoisoned;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use thiserror::Error;

use self::compaction::latest_compaction_conn;
use self::schema::{SchemaCaps, migrate, store_message_blobs};
use self::snapshots::link_message_snapshots;
use crate::compaction::{CompactedSubagentOutput, CompactionMetadata, render_compaction_summary};
use crate::message::{AttachmentSource, ContentBlock, Message, MessageDisplay, Role};
use crate::sqlite::{self, now_millis};

pub use self::branch::{ForkPoint, RewindTarget};
pub use self::compaction::CompactionInsert;
pub use self::lease::{PruneLeaseGuard, SessionLease, SessionLeaseDir};
pub use self::maintenance::{BlobGcReport, PrunePolicy, PruneReport, PrunedSession, VacuumReport};
pub use self::schema::CURRENT_SCHEMA_VERSION;
pub use self::snapshots::{
    ActiveTurnFileCounts, ConflictPolicy, FileRestoreEntryReport, FileRestoreOutcome,
    FileRestorePlan, FileRestoreReport, FileSnapshotRecord, MAX_SNAPSHOT_BYTES, PlannedFileRestore,
    RestoreConflict, RestoreOp, cleanup_staged_file_snapshots,
};
pub use self::tree::{SessionTreeNode, build_session_tree, effective_archived_flags};
pub use crate::sqlite::SqliteInspection;

/// Default fallback title for sessions without derived prompt text.
pub const DEFAULT_SESSION_TITLE: &str = "Untitled";

/// Legacy placeholder title written for interactive sessions before auto-titling.
pub const INTERACTIVE_PLACEHOLDER_TITLE: &str = "Interactive session";

const MAX_SESSION_TITLE_CHARS: usize = 60;

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors produced while opening or querying a [`SessionStore`].
#[derive(Debug, Error)]
pub enum SessionError {
    /// Failed to prepare the database directory or file permissions.
    #[error("failed to prepare store path {path}: {source}")]
    Io {
        /// Filesystem path involved in the failed operation.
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
    /// Requested session cannot be unarchived while an ancestor session remains archived.
    #[error(
        "cannot unarchive session {id}: ancestor session {ancestor_id} is archived \
         (unarchive the ancestor first)"
    )]
    ArchivedAncestor {
        /// Identifier of the session that could not be unarchived.
        id: String,
        /// Identifier of the archived ancestor blocking unarchiving.
        ancestor_id: String,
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
    /// Prune policy specified no selection criteria (`older_than_ms`, `keep_latest`, or
    /// `archived_only`).
    #[error("prune policy requires at least one of older_than, keep_latest, or archived_only")]
    EmptyPrunePolicy,
    /// Another writer modified the session's persisted history before this turn was appended.
    #[error(
        "{}",
        format_concurrent_write_error(session_id, *expected_prefix_len, *actual_len)
    )]
    ConcurrentWrite {
        /// Identifier of the session with conflicting persisted history.
        session_id: String,
        /// Number of persisted messages the writer expected before its turn.
        expected_prefix_len: usize,
        /// Number of active persisted messages found in SQLite.
        actual_len: usize,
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
    /// Identifier of the parent session when forked or spawned as a child.
    pub parent_session_id: Option<String>,
    /// Inclusive sequence number in the parent session from which this session was forked.
    pub forked_from_seq: Option<i64>,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at: i64,
    /// Archival timestamp in Unix epoch milliseconds, or `None` when active.
    pub archived_at: Option<i64>,
    /// Cumulative estimated session cost in microdollars, or `None` when unset.
    pub cost_micros: Option<i64>,
}

pub(super) const EFFECTIVE_ARCHIVED_CTE: &str = indoc! {"
    WITH RECURSIVE effective_archived(id) AS (
        SELECT id FROM sessions WHERE archived_at IS NOT NULL
        UNION
        SELECT c.id FROM sessions c JOIN effective_archived a ON c.parent_session_id = a.id
    )
"};

/// Filter controlling whether active, archived, or all sessions are returned by list queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionArchiveFilter {
    /// Only effectively active sessions (neither directly archived nor descended from an archived
    /// ancestor).
    #[default]
    Active,
    /// Only effectively archived sessions (directly archived or descended from an archived
    /// ancestor).
    Archived,
    /// Both active and archived sessions.
    All,
}

impl SessionArchiveFilter {
    pub(super) const fn sql_cte_for(self, has_archived_at: bool) -> &'static str {
        if !has_archived_at {
            return "";
        }
        match self {
            Self::Active | Self::Archived => EFFECTIVE_ARCHIVED_CTE,
            Self::All => "",
        }
    }

    pub(super) const fn sql_predicate_for(
        self,
        qualified: bool,
        has_archived_at: bool,
    ) -> &'static str {
        if !has_archived_at {
            return match self {
                Self::Active | Self::All => "1 = 1",
                Self::Archived => "1 = 0",
            };
        }
        match (self, qualified) {
            (Self::Active, false) => "id NOT IN (SELECT id FROM effective_archived)",
            (Self::Archived, false) => "id IN (SELECT id FROM effective_archived)",
            (Self::Active, true) => "s.id NOT IN (SELECT id FROM effective_archived)",
            (Self::Archived, true) => "s.id IN (SELECT id FROM effective_archived)",
            (Self::All, _) => "1 = 1",
        }
    }
}

/// Opaque keyset pagination cursor for [`SessionStore::list_sessions_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListCursor {
    /// `updated_at` timestamp (Unix epoch milliseconds) of the last returned session.
    pub updated_at: i64,
    /// Identifier of the last returned session, used to break timestamp ties.
    pub id: String,
}

impl SessionListCursor {
    /// Encodes this cursor as an opaque URL-safe base64 token without padding.
    #[must_use]
    pub fn encode(&self) -> String {
        let updated_at = self.updated_at;
        let id = &self.id;
        BASE64_URL_SAFE_NO_PAD.encode(format!("{updated_at}:{id}"))
    }

    /// Decodes a cursor token previously produced by [`Self::encode`].
    #[must_use]
    pub fn decode(token: &str) -> Option<Self> {
        let bytes = BASE64_URL_SAFE_NO_PAD.decode(token).ok()?;
        let raw = String::from_utf8(bytes).ok()?;
        let (ts, id) = raw.split_once(':')?;
        if id.is_empty() {
            return None;
        }
        let updated_at = ts.parse::<i64>().ok()?;
        Some(Self {
            updated_at,
            id: id.to_owned(),
        })
    }
}

/// A single page of persisted sessions returned by [`SessionStore::list_sessions_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPage {
    /// Sessions in this page, ordered by `updated_at` descending and `id` ascending.
    pub sessions: Vec<SessionRecord>,
    /// Cursor to request the next page, or `None` when no further rows remain.
    pub next_cursor: Option<SessionListCursor>,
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
    /// Identifier of the parent session when forked or spawned as a child.
    pub parent_session_id: Option<String>,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
    /// Last modification timestamp in Unix epoch milliseconds.
    pub updated_at: i64,
    /// Archival timestamp in Unix epoch milliseconds, or `None` when active.
    pub archived_at: Option<i64>,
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
    /// Plain Markdown compaction summary body without XML wrappers or metadata blocks.
    pub summary: String,
    /// Compaction trigger (`"manual"` or `"auto"`).
    pub trigger: String,
    /// Host-tracked on-demand skills carried forward by this compaction summary.
    pub active_skills: Vec<String>,
    /// First inclusive `messages.seq` covered by the archived transcript, if recorded.
    pub archived_start_seq: Option<i64>,
    /// Last inclusive `messages.seq` covered by the archived transcript, if recorded.
    pub archived_end_seq: Option<i64>,
    /// Pre-formatted `<active-skills>` XML block carried across compaction, if recorded.
    pub active_skills_block: Option<String>,
    /// Preserved non-error subagent outputs carried across compaction.
    pub subagent_outputs: Vec<CompactedSubagentOutput>,
    /// Sorted file paths modified during compacted turns.
    pub modified_files: Vec<String>,
    /// Sorted file paths read (and not modified) during compacted turns.
    pub read_files: Vec<String>,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
}

impl CompactionRecord {
    /// Returns the structured [`CompactionMetadata`] represented by this record.
    #[must_use]
    pub fn metadata(&self) -> CompactionMetadata {
        let archived_seq_range = self.archived_start_seq.zip(self.archived_end_seq);
        CompactionMetadata {
            summary: self.summary.clone(),
            archived_session_id: archived_seq_range.map(|_| self.session_id.clone()),
            archived_seq_range,
            active_skills_block: self.active_skills_block.clone(),
            subagent_outputs: self.subagent_outputs.clone(),
            modified_files: self.modified_files.clone(),
            read_files: self.read_files.clone(),
        }
    }

    /// Reconstructs the leading compaction summary [`Message`] by rendering the
    /// `<compaction-summary>` envelope one-way from this record's structured metadata.
    #[must_use]
    pub fn to_summary_message(&self) -> Message {
        let metadata = self.metadata();
        let rendered = render_compaction_summary(&metadata);
        Message::user(rendered)
            .with_loaded_skills(self.active_skills.clone())
            .with_compaction(metadata)
    }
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
    path: Option<PathBuf>,
    schema: SchemaCaps,
}

impl SessionStore {
    /// Opens or creates a SQLite session store at `path`, creating missing parent directories,
    /// enabling WAL mode and foreign keys, and applying pending schema migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref();
        let conn = sqlite::open_sqlite(path, |path, source| SessionError::Io { path, source })?;
        Self::initialize(conn, Some(path.to_path_buf()))
    }

    /// Opens an existing SQLite session store at `path` strictly read-only without creating
    /// missing files or mutating the database.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref();
        let conn = sqlite::open_sqlite_readonly(path)?;
        let version = sqlite::check_schema_version(
            &conn,
            CURRENT_SCHEMA_VERSION,
            |version, max_supported| SessionError::UnsupportedSchemaVersion {
                version,
                max_supported,
            },
        )?;
        let schema = SchemaCaps::probe(&conn, version)?;
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
            schema,
        })
    }

    /// Opens an ephemeral in-memory SQLite session store with foreign keys enabled and schema
    /// migrations applied.
    pub fn open_in_memory() -> Result<Self, SessionError> {
        let conn = sqlite::open_in_memory()?;
        Self::initialize(conn, None)
    }

    /// Returns the on-disk database path when this store is file-backed, or `None` for in-memory
    /// stores.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Acquires an advisory liveness lease for `session_id` beside the database file.
    ///
    /// Returns `Ok(None)` for ephemeral in-memory stores.
    pub fn acquire_lease(&self, session_id: &str) -> Result<Option<SessionLease>, SessionError> {
        let Some(path) = self.path.as_deref() else {
            return Ok(None);
        };
        SessionLeaseDir::for_db(path).acquire(session_id).map(Some)
    }

    /// Normalizes a working directory path by canonicalizing existing paths (resolving symlinks
    /// and relative segments) and stripping redundant trailing slashes.
    pub fn normalize_working_dir(working_dir: &str) -> String {
        let trimmed = trim_trailing_slashes(working_dir);
        if let Ok(canonical) = std::fs::canonicalize(trimmed) {
            return canonical.display().to_string();
        }
        trimmed.to_owned()
    }

    /// Performs a read-only health inspection of a session database at `path` without creating
    /// missing files.
    pub fn inspect(path: impl AsRef<Path>) -> SqliteInspection {
        sqlite::inspect_sqlite(path.as_ref(), CURRENT_SCHEMA_VERSION)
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
        let working_dir = Self::normalize_working_dir(working_dir);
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
            working_dir,
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now,
            updated_at: now,
            archived_at: None,
            cost_micros: None,
        })
    }

    /// Creates a new child session linked to `parent_session_id` without copying parent messages.
    pub fn create_child_session(
        &self,
        id: &str,
        title: &str,
        model: &str,
        working_dir: &str,
        parent_session_id: &str,
    ) -> Result<SessionRecord, SessionError> {
        let now = now_millis();
        let working_dir = Self::normalize_working_dir(working_dir);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        let parent_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1",
                params![parent_session_id],
                |row| row.get(0),
            )
            .optional()?;
        if parent_exists.is_none() {
            return Err(SessionError::NotFound {
                id: parent_session_id.to_owned(),
            });
        }

        tx.execute(
            indoc! {"
                INSERT INTO sessions (
                    id, title, model, working_dir, parent_session_id, created_at, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "},
            params![id, title, model, working_dir, parent_session_id, now, now],
        )?;
        tx.commit()?;

        Ok(SessionRecord {
            id: id.to_owned(),
            title: title.to_owned(),
            model: model.to_owned(),
            working_dir,
            parent_session_id: Some(parent_session_id.to_owned()),
            forked_from_seq: None,
            created_at: now,
            updated_at: now,
            archived_at: None,
            cost_micros: None,
        })
    }

    /// Fetches a single session by identifier, returning `None` when it does not exist.
    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, SessionError> {
        let archived_at_expr = self.schema.archived_at_expr(false);
        let cost_expr = self.schema.cost_expr();
        let sql = formatdoc! {"
            SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                   created_at, updated_at, {archived_at_expr}, {cost_expr}
            FROM sessions
            WHERE id = ?1
        "};
        self.conn
            .query_row(&sql, params![id], row_to_session)
            .optional()
            .map_err(SessionError::from)
    }

    /// Lists sessions matching `filter`, ordered by `updated_at` descending and breaking ties by
    /// `id` ascending.
    pub fn list_sessions(
        &self,
        filter: SessionArchiveFilter,
    ) -> Result<Vec<SessionRecord>, SessionError> {
        let has_archived_at = self.schema.has_archived_at();
        let cte = filter.sql_cte_for(has_archived_at);
        let predicate = filter.sql_predicate_for(false, has_archived_at);
        let archived_at_expr = self.schema.archived_at_expr(false);
        let cost_expr = self.schema.cost_expr();
        let sql = formatdoc! {"
            {cte}SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                   created_at, updated_at, {archived_at_expr}, {cost_expr}
            FROM sessions
            WHERE {predicate}
            ORDER BY updated_at DESC, id ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;

        let rows = stmt.query_map([], row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Lists a page of sessions matching `filter`, ordered by `updated_at` descending and breaking
    /// ties by `id` ascending, optionally filtered to a `working_dir` match (matching both the
    /// given path and its canonicalized path when they differ) and resuming after `cursor`.
    pub fn list_sessions_page(
        &self,
        cwd: Option<&str>,
        cursor: Option<&SessionListCursor>,
        limit: usize,
        filter: SessionArchiveFilter,
    ) -> Result<SessionPage, SessionError> {
        self.list_sessions_page_inner(cwd, cursor, limit, filter, false)
    }

    /// Lists a page of root sessions (`parent_session_id IS NULL`) matching `filter`, ordered by
    /// `updated_at` descending and breaking ties by `id` ascending, optionally filtered to a
    /// `working_dir` match and resuming after `cursor`.
    pub fn list_root_sessions_page(
        &self,
        cwd: Option<&str>,
        cursor: Option<&SessionListCursor>,
        limit: usize,
        filter: SessionArchiveFilter,
    ) -> Result<SessionPage, SessionError> {
        self.list_sessions_page_inner(cwd, cursor, limit, filter, true)
    }

    fn list_sessions_page_inner(
        &self,
        cwd: Option<&str>,
        cursor: Option<&SessionListCursor>,
        limit: usize,
        filter: SessionArchiveFilter,
        roots_only: bool,
    ) -> Result<SessionPage, SessionError> {
        if limit == 0 {
            return Ok(SessionPage {
                sessions: Vec::new(),
                next_cursor: None,
            });
        }

        let normalized_cwd = cwd.map(Self::normalize_working_dir);
        let raw_cwd = cwd.filter(|dir| normalized_cwd.as_deref() != Some(*dir));
        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let cursor_ts = cursor.map(|c| c.updated_at);
        let cursor_id = cursor.map(|c| c.id.as_str());
        let has_archived_at = self.schema.has_archived_at();
        let cte = filter.sql_cte_for(has_archived_at);
        let predicate = filter.sql_predicate_for(false, has_archived_at);
        let root_predicate = if roots_only {
            "AND parent_session_id IS NULL"
        } else {
            ""
        };
        let archived_at_expr = self.schema.archived_at_expr(false);
        let cost_expr = self.schema.cost_expr();
        let sql = formatdoc! {"
            {cte}SELECT id, title, model, working_dir, parent_session_id, forked_from_seq,
                   created_at, updated_at, {archived_at_expr}, {cost_expr}
            FROM sessions
            WHERE {predicate}
              AND (?1 IS NULL OR working_dir = ?1 OR (?2 IS NOT NULL AND working_dir = ?2))
              AND (?3 IS NULL OR updated_at < ?3 OR (updated_at = ?3 AND id > ?4))
              {root_predicate}
            ORDER BY updated_at DESC, id ASC
            LIMIT ?5
        "};
        let mut stmt = self.conn.prepare(&sql)?;

        let rows = stmt.query_map(
            params![normalized_cwd, raw_cwd, cursor_ts, cursor_id, fetch_limit],
            row_to_session,
        )?;
        let mut sessions = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)?;

        let has_more = sessions.len() > limit;
        if has_more {
            sessions.truncate(limit);
        }
        let next_cursor = if has_more {
            sessions.last().map(|last| SessionListCursor {
                updated_at: last.updated_at,
                id: last.id.clone(),
            })
        } else {
            None
        };

        Ok(SessionPage {
            sessions,
            next_cursor,
        })
    }

    /// Lists sessions matching `filter` with their persisted message and compaction counts,
    /// ordered by `updated_at` descending and breaking ties by `id` ascending.
    pub fn list_session_summaries(
        &self,
        filter: SessionArchiveFilter,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let has_archived_at = self.schema.has_archived_at();
        let cte = filter.sql_cte_for(has_archived_at);
        let predicate = filter.sql_predicate_for(true, has_archived_at);
        let archived_at_expr = self.schema.archived_at_expr(true);
        let sql = formatdoc! {"
            {cte}SELECT s.id, s.title, s.model, s.working_dir, s.parent_session_id,
                   s.created_at, s.updated_at, {archived_at_expr},
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                   (SELECT COUNT(*) FROM compactions c WHERE c.session_id = s.id)
            FROM sessions s
            WHERE {predicate}
            ORDER BY s.updated_at DESC, s.id ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;

        let rows = stmt.query_map([], row_to_session_summary)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Lists direct child sessions of `parent_id` with their persisted message and compaction
    /// counts, ordered by `updated_at` descending and breaking ties by `id` ascending.
    pub fn list_child_sessions(
        &self,
        parent_id: &str,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let archived_at_expr = self.schema.archived_at_expr(true);
        let sql = formatdoc! {"
            SELECT s.id, s.title, s.model, s.working_dir, s.parent_session_id,
                   s.created_at, s.updated_at, {archived_at_expr},
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                   (SELECT COUNT(*) FROM compactions c WHERE c.session_id = s.id)
            FROM sessions s
            WHERE s.parent_session_id = ?1
            ORDER BY s.updated_at DESC, s.id ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;

        let rows = stmt.query_map(params![parent_id], row_to_session_summary)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SessionError::from)
    }

    /// Marks a session as archived without modifying its `updated_at` timestamp.
    ///
    /// Archiving an already-archived session is idempotent and preserves its original
    /// `archived_at` timestamp.
    pub fn archive_session(&self, id: &str) -> Result<(), SessionError> {
        let now = now_millis();
        let affected = self.conn.execute(
            indoc! {"
                UPDATE sessions
                SET archived_at = COALESCE(archived_at, ?1)
                WHERE id = ?2
            "},
            params![now, id],
        )?;
        if affected == 0 {
            return Err(SessionError::NotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Returns the identifier of an archived ancestor of `id`, or `None` if no ancestor is
    /// archived.
    pub fn archived_ancestor_id(&self, id: &str) -> Result<Option<String>, SessionError> {
        if !self.schema.has_archived_at() {
            return Ok(None);
        }
        archived_ancestor_id_conn(&self.conn, id)
    }

    /// Clears a session's `archived_at` timestamp, restoring it to active listings.
    ///
    /// Returns [`SessionError::ArchivedAncestor`] when any ancestor session is still archived.
    /// Unarchiving an already-active session is idempotent.
    pub fn unarchive_session(&self, id: &str) -> Result<(), SessionError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Err(SessionError::NotFound { id: id.to_owned() });
        }
        if let Some(ancestor_id) = archived_ancestor_id_conn(&tx, id)? {
            return Err(SessionError::ArchivedAncestor {
                id: id.to_owned(),
                ancestor_id,
            });
        }
        tx.execute(
            "UPDATE sessions SET archived_at = NULL WHERE id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes a session and its cascaded messages, returning `true` if a session was removed.
    pub fn delete_session(&self, id: &str) -> Result<bool, SessionError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let affected = delete_session_tx(&tx, id, &self.schema)?;
        tx.commit()?;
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

    /// Updates a session's working directory and bumps its `updated_at` timestamp.
    pub fn update_working_dir(&self, id: &str, working_dir: &str) -> Result<(), SessionError> {
        let now = now_millis();
        let working_dir = Self::normalize_working_dir(working_dir);
        let affected = self.conn.execute(
            indoc! {"
                UPDATE sessions
                SET working_dir = ?1, updated_at = ?2
                WHERE id = ?3
            "},
            params![working_dir, now, id],
        )?;

        if affected == 0 {
            return Err(SessionError::NotFound { id: id.to_owned() });
        }

        Ok(())
    }

    /// Adds `delta_micros` to a session's cumulative estimated cost without modifying `updated_at`,
    /// saturating at `i64::MAX` so SQLite never promotes `INTEGER` to `REAL`.
    pub fn add_session_cost_micros(&self, id: &str, delta_micros: i64) -> Result<(), SessionError> {
        let affected = self.conn.execute(
            indoc! {"
                UPDATE sessions
                SET cost_micros = CASE
                    WHEN ?2 > 0 AND COALESCE(cost_micros, 0) > 9223372036854775807 - ?2
                        THEN 9223372036854775807
                    ELSE COALESCE(cost_micros, 0) + ?2
                END
                WHERE id = ?1
            "},
            params![id, delta_micros],
        )?;
        if affected == 0 {
            return Err(SessionError::NotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Overrides a session's `updated_at` timestamp (Unix epoch milliseconds) for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_updated_at(&self, id: &str, updated_at: i64) -> Result<(), SessionError> {
        self.conn.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![updated_at, id],
        )?;
        Ok(())
    }

    /// Appends a message to an existing session, assigning the next sequence number, bumping the
    /// session's `updated_at` timestamp, and clearing `archived_at` when the session was directly
    /// archived with no archived ancestor.
    ///
    /// Inline base64 attachments are decoded, deduplicated into the `blobs` table by SHA-256, and
    /// persisted as [`AttachmentSource::BlobRef`] blocks.
    pub fn append_message(
        &self,
        session_id: &str,
        message: &Message,
    ) -> Result<StoredMessage, SessionError> {
        let now = now_millis();

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        touch_and_unarchive_if_eligible(&tx, session_id, now)?;

        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;

        let inserted = insert_message_row(&tx, session_id, seq, message, now)?;

        tx.commit()?;

        Ok(StoredMessage {
            id: inserted.id,
            session_id: session_id.to_owned(),
            seq,
            message: Message {
                role: message.role,
                content: inserted.content,
                loaded_skills: message.loaded_skills.clone(),
                compaction: message.compaction.clone(),
                display: inserted.display,
            },
            created_at: now,
        })
    }

    /// Atomically appends newly produced messages from a turn into `session_id`.
    ///
    /// Verifies inside an immediate SQLite transaction that the persisted active history is a
    /// matching prefix of `messages` (and, when `compacted` is `false`, has at least
    /// `persisted_prefix_len` messages). Mid-run persisted messages from the same turn (such as
    /// flushed steering turns or compaction summaries) are skipped without duplication, while
    /// divergent history written concurrently by another process returns
    /// [`SessionError::ConcurrentWrite`].
    pub fn append_turn_messages(
        &self,
        session_id: &str,
        messages: &[Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> Result<(), SessionError> {
        let now = now_millis();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        _ = sync_active_messages_tx(
            &tx,
            session_id,
            &self.schema,
            messages,
            (!compacted).then_some(persisted_prefix_len),
            persisted_prefix_len,
            now,
        )?;
        tx.commit()?;
        Ok(())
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
        let content = self.hydrate_blocks(&message.content)?;
        let display = match message.display.as_deref() {
            Some(MessageDisplay::UserPrompt { content }) => {
                Some(Box::new(MessageDisplay::UserPrompt {
                    content: self.hydrate_blocks(content)?,
                }))
            }
            _ => message.display.clone(),
        };
        Ok(Message {
            role: message.role,
            content,
            loaded_skills: message.loaded_skills.clone(),
            compaction: message.compaction.clone(),
            display,
        })
    }

    fn hydrate_blocks(&self, blocks: &[ContentBlock]) -> Result<Vec<ContentBlock>, SessionError> {
        let mut hydrated = Vec::with_capacity(blocks.len());
        for block in blocks {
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
                    hydrated.push(ContentBlock::Attachment {
                        media_type: media_type.clone(),
                        filename: filename.clone(),
                        source: AttachmentSource::Base64 {
                            data: BASE64_STANDARD.encode(bytes),
                        },
                    });
                }

                other => hydrated.push(other.clone()),
            }
        }
        Ok(hydrated)
    }

    /// Loads all messages for `session_id` ordered by `seq` ascending.
    pub fn load_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, SessionError> {
        let loaded_skills_expr = self.schema.loaded_skills_expr();
        let display_expr = self.schema.display_expr();
        let sql = formatdoc! {"
            SELECT id, session_id, seq, role, content, {loaded_skills_expr}, {display_expr}, created_at
            FROM messages
            WHERE session_id = ?1
            ORDER BY seq ASC
        "};
        let mut stmt = self.conn.prepare(&sql)?;

        let rows = stmt.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?;

        let mut messages = Vec::new();
        for row in rows {
            let (
                id,
                session_id,
                seq,
                role_raw,
                content_raw,
                loaded_skills_raw,
                display_raw,
                created_at,
            ) = row?;
            let role = role_from_str(&role_raw)?;
            let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
            let loaded_skills: Vec<String> = serde_json::from_str(&loaded_skills_raw)?;
            let display = decode_message_display(&session_id, display_raw.as_deref());
            messages.push(StoredMessage {
                id,
                session_id,
                seq,
                message: Message {
                    role,
                    content,
                    loaded_skills,
                    compaction: None,
                    display,
                },
                created_at,
            });
        }

        Ok(messages)
    }

    /// Loads the active conversation history for `session_id`, applying the latest compaction
    /// summary boundary when present.
    pub fn load_active_messages(&self, session_id: &str) -> Result<Vec<Message>, SessionError> {
        self.load_active_history(session_id)
            .map(|(messages, _)| messages)
    }

    /// Loads active messages for `session_id`, resolving any [`AttachmentSource::BlobRef`]
    /// attachments into inline [`AttachmentSource::Base64`] payloads.
    pub fn load_hydrated_active_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<Message>, SessionError> {
        self.load_hydrated_active_history(session_id)
            .map(|(messages, _)| messages)
    }

    /// Loads hydrated active messages and reports whether they start with a compaction summary.
    pub fn load_hydrated_active_history(
        &self,
        session_id: &str,
    ) -> Result<(Vec<Message>, bool), SessionError> {
        let (messages, has_summary) = self.load_active_history(session_id)?;
        let hydrated = messages
            .into_iter()
            .map(|message| self.hydrate_message(&message))
            .collect::<Result<_, _>>()?;
        Ok((hydrated, has_summary))
    }

    /// Loads up to the most recent `limit` active messages for `session_id` in chronological order.
    ///
    /// The flag is true only when the first message is the latest compaction summary. The summary
    /// is omitted when newer messages fill the limit.
    pub fn load_recent_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<(Vec<Message>, bool), SessionError> {
        if limit == 0 {
            return Ok((Vec::new(), false));
        }
        let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let compaction = self.latest_compaction(session_id)?;
        let min_seq = compaction.as_ref().map(|record| record.up_to_seq);

        let loaded_skills_expr = self.schema.loaded_skills_expr();
        let display_expr = self.schema.display_expr();
        let sql = formatdoc! {"
            SELECT role, content, {loaded_skills_expr}, {display_expr}
            FROM messages
            WHERE session_id = ?1 AND (?2 IS NULL OR seq > ?2)
            ORDER BY seq DESC
            LIMIT ?3
        "};
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id, min_seq, sql_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut messages = decode_message_rows(session_id, rows)?;

        messages.reverse();
        if let Some(record) = compaction
            && messages.len() < limit
        {
            messages.insert(0, record.to_summary_message());
            return Ok((messages, true));
        }

        Ok((messages, false))
    }

    fn initialize(mut conn: Connection, path: Option<PathBuf>) -> Result<Self, SessionError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            path,
            schema: SchemaCaps::full_v2(),
        })
    }

    fn load_active_history(&self, session_id: &str) -> Result<(Vec<Message>, bool), SessionError> {
        load_active_history_conn(&self.conn, session_id, &self.schema)
    }
}

/// Runs a blocking [`SessionStore`] closure on Tokio's blocking thread pool without stalling
/// async worker threads.
///
/// # Panics
///
/// Propagates any panic from `op`, or panics if the blocking task is cancelled.
pub async fn with_session_store<T, F>(store: &Arc<Mutex<SessionStore>>, op: F) -> T
where
    T: Send + 'static,
    F: FnOnce(&SessionStore) -> T + Send + 'static,
{
    let store = Arc::clone(store);
    match tokio::task::spawn_blocking(move || {
        let guard = lock_unpoisoned(&store);
        op(&guard)
    })
    .await
    {
        Ok(value) => value,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(err) => panic!("session store blocking task cancelled: {err}"),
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

/// Returns `true` when `message` has `Role::User` and at least one non-`ToolResult` block.
pub fn is_user_turn(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .any(|block| !matches!(block, ContentBlock::ToolResult { .. }))
}

/// Returns `true` when `title` is blank or matches a default placeholder session title.
#[must_use]
pub fn is_placeholder_session_title(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty()
        || trimmed == DEFAULT_SESSION_TITLE
        || trimmed == INTERACTIVE_PLACEHOLDER_TITLE
}

/// Derives a compact single-line session title by collapsing whitespace and truncating past 60
/// Unicode scalar values with `"..."`, falling back to `"Untitled"` for blank input.
#[must_use]
pub fn derive_session_title(input: &str) -> String {
    let normalized = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return DEFAULT_SESSION_TITLE.to_owned();
    }

    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(MAX_SESSION_TITLE_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Derives a single-line session title from the text blocks in `message`, returning `None` when
/// `message` contains no non-whitespace text (for example, attachments only).
#[must_use]
pub fn derive_session_title_from_message(message: &Message) -> Option<String> {
    let mut text = String::new();
    for block in message.display_content() {
        if let ContentBlock::Text { text: chunk } = block {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(chunk);
        }
    }
    if text.trim().is_empty() {
        return None;
    }

    Some(derive_session_title(&text))
}

fn format_concurrent_write_error(
    session_id: &str,
    expected_prefix_len: usize,
    actual_len: usize,
) -> String {
    if expected_prefix_len == actual_len {
        format!(
            "concurrent write conflict on session {session_id} \
             (persisted prefix of {actual_len} messages diverged)"
        )
    } else {
        format!(
            "concurrent write conflict on session {session_id} \
             (expected prefix of {expected_prefix_len} messages, found {actual_len} persisted)"
        )
    }
}

fn trim_trailing_slashes(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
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
        archived_at: row.get(8)?,
        cost_micros: row.get(9)?,
    })
}

fn row_to_session_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let message_count: i64 = row.get(8)?;
    let compaction_count: i64 = row.get(9)?;
    Ok(SessionSummary {
        id: row.get(0)?,
        title: row.get(1)?,
        model: row.get(2)?,
        working_dir: row.get(3)?,
        parent_session_id: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        archived_at: row.get(7)?,
        message_count: usize::try_from(message_count).unwrap_or(0),
        compaction_count: usize::try_from(compaction_count).unwrap_or(0),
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

fn touch_and_unarchive_if_eligible(
    tx: &Transaction<'_>,
    session_id: &str,
    now: i64,
) -> Result<(), SessionError> {
    let updated = if archived_ancestor_id_conn(tx, session_id)?.is_none() {
        tx.execute(
            "UPDATE sessions SET updated_at = ?1, archived_at = NULL WHERE id = ?2",
            params![now, session_id],
        )?
    } else {
        tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?
    };
    if updated == 0 {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        });
    }
    Ok(())
}

fn delete_session_tx(
    tx: &Transaction<'_>,
    id: &str,
    schema: &SchemaCaps,
) -> Result<usize, SessionError> {
    if schema.has_archived_at()
        && let Some(archived_at) = effective_archived_at_conn(tx, id)?
    {
        tx.execute(
            indoc! {"
                UPDATE sessions
                SET archived_at = COALESCE(archived_at, ?1)
                WHERE parent_session_id = ?2
            "},
            params![archived_at, id],
        )?;
    }
    Ok(tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?)
}

fn effective_archived_at_conn(conn: &Connection, id: &str) -> Result<Option<i64>, SessionError> {
    conn.query_row(
        indoc! {"
            WITH RECURSIVE lineage(id, parent_session_id, archived_at, depth) AS (
                SELECT id, parent_session_id, archived_at, 0
                FROM sessions
                WHERE id = ?1
                UNION ALL
                SELECT s.id, s.parent_session_id, s.archived_at, l.depth + 1
                FROM sessions s
                JOIN lineage l ON s.id = l.parent_session_id
                WHERE l.archived_at IS NULL AND l.depth < 64
            )
            SELECT archived_at
            FROM lineage
            WHERE archived_at IS NOT NULL
            ORDER BY depth ASC
            LIMIT 1
        "},
        params![id],
        |row| row.get(0),
    )
    .optional()
    .map_err(SessionError::from)
}

fn archived_ancestor_id_conn(conn: &Connection, id: &str) -> Result<Option<String>, SessionError> {
    conn.query_row(
        indoc! {"
            WITH RECURSIVE ancestors(id) AS (
                SELECT parent_session_id
                FROM sessions
                WHERE id = ?1 AND parent_session_id IS NOT NULL
                UNION
                SELECT s.parent_session_id
                FROM sessions s
                JOIN ancestors a ON s.id = a.id
                WHERE s.parent_session_id IS NOT NULL
            )
            SELECT s.id
            FROM ancestors a
            JOIN sessions s ON s.id = a.id
            WHERE s.archived_at IS NOT NULL AND s.id != ?1
            LIMIT 1
        "},
        params![id],
        |row| row.get(0),
    )
    .optional()
    .map_err(SessionError::from)
}

struct InsertedMessageRow {
    id: i64,
    content: Vec<ContentBlock>,
    display: Option<Box<MessageDisplay>>,
}

fn insert_message_row(
    tx: &Transaction<'_>,
    session_id: &str,
    seq: i64,
    message: &Message,
    now: i64,
) -> Result<InsertedMessageRow, SessionError> {
    let role = role_to_str(message.role);
    let persisted_content = store_message_blobs(tx, &message.content, now)?;
    let content_json = serde_json::to_string(&persisted_content)?;
    let loaded_skills_json = serde_json::to_string(&message.loaded_skills)?;
    let (persisted_display, display_json) =
        persist_message_display(tx, message.display.as_deref(), now)?;
    tx.execute(
        indoc! {"
            INSERT INTO messages (
                session_id, seq, role, content, loaded_skills, display, created_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "},
        params![
            session_id,
            seq,
            role,
            content_json,
            loaded_skills_json,
            display_json,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    link_message_snapshots(tx, session_id, seq, message)?;
    Ok(InsertedMessageRow {
        id,
        content: persisted_content,
        display: persisted_display,
    })
}

fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn persist_message_display(
    tx: &Transaction<'_>,
    display: Option<&MessageDisplay>,
    now: i64,
) -> Result<(Option<Box<MessageDisplay>>, Option<String>), SessionError> {
    let Some(display) = display else {
        return Ok((None, None));
    };
    let persisted = match display {
        MessageDisplay::UserPrompt { content } => MessageDisplay::UserPrompt {
            content: store_message_blobs(tx, content, now)?,
        },
        MessageDisplay::BackgroundNotifications { .. } => display.clone(),
    };
    let json = serde_json::to_string(&persisted)?;
    Ok((Some(Box::new(persisted)), Some(json)))
}

fn sync_active_messages_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    schema: &SchemaCaps,
    messages: &[Message],
    min_persisted_prefix_len: Option<usize>,
    reported_expected_prefix_len: usize,
    now: i64,
) -> Result<(Option<CompactionRecord>, bool), SessionError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        });
    }

    let (persisted, latest_compaction) =
        load_active_history_with_compaction(tx, session_id, schema)?;
    let persisted_len = persisted.len();
    let prefix_conflict = min_persisted_prefix_len.is_some_and(|min| persisted_len < min)
        || persisted_len > messages.len()
        || !persisted
            .iter()
            .zip(messages)
            .all(|(lhs, rhs)| messages_match(lhs, rhs));
    if prefix_conflict {
        return Err(SessionError::ConcurrentWrite {
            session_id: session_id.to_owned(),
            expected_prefix_len: reported_expected_prefix_len,
            actual_len: persisted_len,
        });
    }

    let new_messages = &messages[persisted_len..];
    if !new_messages.is_empty() {
        touch_and_unarchive_if_eligible(tx, session_id, now)?;
        let start_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), -1) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        for (seq, message) in (start_seq..).zip(new_messages) {
            _ = insert_message_row(tx, session_id, seq, message, now)?;
        }
        return Ok((latest_compaction, true));
    }

    Ok((latest_compaction, false))
}

fn load_active_history_conn(
    conn: &Connection,
    session_id: &str,
    schema: &SchemaCaps,
) -> Result<(Vec<Message>, bool), SessionError> {
    let (active, latest) = load_active_history_with_compaction(conn, session_id, schema)?;
    Ok((active, latest.is_some()))
}

fn load_active_history_with_compaction(
    conn: &Connection,
    session_id: &str,
    schema: &SchemaCaps,
) -> Result<(Vec<Message>, Option<CompactionRecord>), SessionError> {
    let latest_compaction = latest_compaction_conn(conn, session_id, schema)?;
    let up_to_seq = latest_compaction
        .as_ref()
        .map_or(-1, |record| record.up_to_seq);

    let loaded_skills_expr = schema.loaded_skills_expr();
    let display_expr = schema.display_expr();
    let sql = formatdoc! {"
        SELECT role, content, {loaded_skills_expr}, {display_expr}
        FROM messages
        WHERE session_id = ?1 AND seq > ?2
        ORDER BY seq ASC
    "};
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![session_id, up_to_seq], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let tail = decode_message_rows(session_id, rows)?;

    match latest_compaction {
        Some(record) => {
            let mut active = Vec::with_capacity(1 + tail.len());
            active.push(record.to_summary_message());
            active.extend(tail);
            Ok((active, Some(record)))
        }
        None => Ok((tail, None)),
    }
}

type RawMessageRow = (String, String, String, Option<String>);

fn decode_message_rows(
    session_id: &str,
    rows: impl Iterator<Item = rusqlite::Result<RawMessageRow>>,
) -> Result<Vec<Message>, SessionError> {
    let mut messages = Vec::new();
    for row in rows {
        let (role_raw, content_raw, loaded_skills_raw, display_raw) = row?;
        let role = role_from_str(&role_raw)?;
        let content: Vec<ContentBlock> = serde_json::from_str(&content_raw)?;
        let loaded_skills: Vec<String> = serde_json::from_str(&loaded_skills_raw)?;
        let display = decode_message_display(session_id, display_raw.as_deref());
        messages.push(Message {
            role,
            content,
            loaded_skills,
            compaction: None,
            display,
        });
    }
    Ok(messages)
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

fn decode_message_display(session_id: &str, raw: Option<&str>) -> Option<Box<MessageDisplay>> {
    let raw = raw?;
    match serde_json::from_str::<MessageDisplay>(raw) {
        Ok(display) => Some(Box::new(display)),
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                error = %error,
                "ignoring unrecognized persisted message display metadata"
            );
            None
        }
    }
}

fn messages_match(persisted: &Message, incoming: &Message) -> bool {
    if persisted.role != incoming.role || persisted.loaded_skills != incoming.loaded_skills {
        return false;
    }
    if let (Some(lhs), Some(rhs)) = (&persisted.compaction, &incoming.compaction) {
        return lhs == rhs;
    }
    persisted.compaction.is_none()
        && incoming.compaction.is_none()
        && message_display_matches(persisted.display.as_deref(), incoming.display.as_deref())
        && content_block_slices_match(&persisted.content, &incoming.content)
}

fn message_display_matches(
    persisted: Option<&MessageDisplay>,
    incoming: Option<&MessageDisplay>,
) -> bool {
    match (persisted, incoming) {
        (
            Some(MessageDisplay::UserPrompt { content: lhs }),
            Some(MessageDisplay::UserPrompt { content: rhs }),
        ) => content_block_slices_match(lhs, rhs),
        _ => persisted == incoming,
    }
}

fn content_block_slices_match(persisted: &[ContentBlock], incoming: &[ContentBlock]) -> bool {
    persisted.len() == incoming.len()
        && persisted
            .iter()
            .zip(incoming)
            .all(|(lhs, rhs)| content_blocks_match(lhs, rhs))
}

fn content_blocks_match(persisted: &ContentBlock, incoming: &ContentBlock) -> bool {
    if persisted == incoming {
        return true;
    }
    match (persisted, incoming) {
        (
            ContentBlock::Attachment {
                media_type: lhs_media,
                filename: lhs_file,
                source: AttachmentSource::BlobRef { sha256, .. },
            },
            ContentBlock::Attachment {
                media_type: rhs_media,
                filename: rhs_file,
                source: AttachmentSource::Base64 { data },
            },
        ) => {
            lhs_media == rhs_media
                && lhs_file == rhs_file
                && BASE64_STANDARD
                    .decode(data)
                    .is_ok_and(|raw| schema::sha256_hex(&raw) == *sha256)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
