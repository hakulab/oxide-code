//! SQLite schema migrations and content-addressed blob storage for sessions.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use indoc::indoc;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};

use super::SessionError;
use crate::compaction::{SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG};
use crate::message::{AttachmentSource, ContentBlock};
use crate::sqlite;

/// Highest SQLite schema version supported by [`super::SessionStore`].
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

const FULL_COMPACTION_SELECT_COLUMNS: &str = "\
    id, session_id, up_to_seq, summary, trigger, active_skills, \
    archived_start_seq, archived_end_seq, active_skills_block, \
    subagent_outputs, modified_files, read_files, created_at";

/// Probed SQLite schema capabilities allowing read-only opens of legacy `v1` or early `v2`
/// databases to project literal defaults for missing columns and skip absent tables.
#[derive(Debug, Clone)]
pub(super) struct SchemaCaps {
    pub(super) is_legacy_v1: bool,
    pub(super) has_message_display: bool,
    pub(super) has_file_snapshots: bool,
    message_loaded_skills_expr: &'static str,
    message_display_expr: &'static str,
    session_archived_at_expr: &'static str,
    session_cost_expr: &'static str,
    compaction_select_columns: Cow<'static, str>,
}

impl SchemaCaps {
    pub(super) const fn full_v2() -> Self {
        Self {
            is_legacy_v1: false,
            has_message_display: true,
            has_file_snapshots: true,
            message_loaded_skills_expr: "loaded_skills",
            message_display_expr: "display",
            session_archived_at_expr: "archived_at",
            session_cost_expr: "cost_micros",
            compaction_select_columns: Cow::Borrowed(FULL_COMPACTION_SELECT_COLUMNS),
        }
    }

    pub(super) fn probe(conn: &Connection, schema_version: u32) -> Result<Self, SessionError> {
        let message_cols = table_columns(conn, "messages")?;
        let session_cols = table_columns(conn, "sessions")?;
        let compaction_cols = table_columns(conn, "compactions")?;
        let has_file_snapshots = has_table(conn, "file_snapshots")?;

        let has_message_display = message_cols.contains("display");
        let message_loaded_skills_expr =
            column_or_default(&message_cols, MESSAGE_V2_COLUMNS, "loaded_skills");
        let message_display_expr = column_or_default(&message_cols, MESSAGE_V2_COLUMNS, "display");
        let session_archived_at_expr =
            column_or_default(&session_cols, SESSION_V2_COLUMNS, "archived_at");
        let session_cost_expr = column_or_default(&session_cols, SESSION_V2_COLUMNS, "cost_micros");

        let compaction_select_columns = if COMPACTION_V2_COLUMNS
            .iter()
            .all(|(col, _, _)| compaction_cols.contains(*col))
        {
            Cow::Borrowed(FULL_COMPACTION_SELECT_COLUMNS)
        } else {
            let mut parts = vec!["id", "session_id", "up_to_seq", "summary", "trigger"];
            for &(col, _, default_expr) in COMPACTION_V2_COLUMNS {
                parts.push(if compaction_cols.contains(col) {
                    col
                } else {
                    default_expr
                });
            }
            parts.push("created_at");
            Cow::Owned(parts.join(", "))
        };

        Ok(Self {
            is_legacy_v1: schema_version < 2,
            has_message_display,
            has_file_snapshots,
            message_loaded_skills_expr,
            message_display_expr,
            session_archived_at_expr,
            session_cost_expr,
            compaction_select_columns,
        })
    }

    pub(super) const fn loaded_skills_expr(&self) -> &'static str {
        self.message_loaded_skills_expr
    }

    pub(super) const fn display_expr(&self) -> &'static str {
        self.message_display_expr
    }

    pub(super) fn has_archived_at(&self) -> bool {
        self.session_archived_at_expr == "archived_at"
    }

    pub(super) fn archived_at_expr(&self, qualified: bool) -> &'static str {
        match (self.has_archived_at(), qualified) {
            (true, true) => "s.archived_at",
            (true, false) => "archived_at",
            (false, _) => "NULL",
        }
    }

    pub(super) const fn cost_expr(&self) -> &'static str {
        self.session_cost_expr
    }

    pub(super) fn compaction_select_columns(&self) -> &str {
        &self.compaction_select_columns
    }
}

/// Column definition tuple `(column_name, alter_table_definition, readonly_fallback_expr)` shared
/// between schema migration and read-only probing.
type ColumnUpgrade = (&'static str, &'static str, &'static str);

const SESSION_V2_COLUMNS: &[ColumnUpgrade] = &[
    ("archived_at", "INTEGER", "NULL"),
    ("cost_micros", "INTEGER", "NULL"),
];

const MESSAGE_V2_COLUMNS: &[ColumnUpgrade] = &[
    ("loaded_skills", "TEXT NOT NULL DEFAULT '[]'", "'[]'"),
    ("display", "TEXT", "NULL"),
];

const COMPACTION_V2_COLUMNS: &[ColumnUpgrade] = &[
    ("active_skills", "TEXT NOT NULL DEFAULT '[]'", "'[]'"),
    ("archived_start_seq", "INTEGER", "NULL"),
    ("archived_end_seq", "INTEGER", "NULL"),
    ("active_skills_block", "TEXT", "NULL"),
    ("subagent_outputs", "TEXT NOT NULL DEFAULT '[]'", "'[]'"),
    ("modified_files", "TEXT NOT NULL DEFAULT '[]'", "'[]'"),
    ("read_files", "TEXT NOT NULL DEFAULT '[]'", "'[]'"),
];

const FRESH_V2_CORE_DDL: &str = indoc! {"
    CREATE TABLE IF NOT EXISTS sessions (
        id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        model TEXT NOT NULL,
        working_dir TEXT NOT NULL,
        parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
        forked_from_seq INTEGER,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        archived_at INTEGER,
        cost_micros INTEGER
    );

    CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
        ON sessions (updated_at DESC, id ASC);

    CREATE INDEX IF NOT EXISTS idx_sessions_parent_id
        ON sessions (parent_session_id, updated_at DESC, id ASC);

    CREATE TABLE IF NOT EXISTS messages (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        seq INTEGER NOT NULL,
        role TEXT NOT NULL,
        content TEXT NOT NULL,
        loaded_skills TEXT NOT NULL DEFAULT '[]',
        display TEXT,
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

    CREATE TABLE IF NOT EXISTS compactions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        up_to_seq INTEGER NOT NULL,
        summary TEXT NOT NULL,
        trigger TEXT NOT NULL,
        active_skills TEXT NOT NULL DEFAULT '[]',
        archived_start_seq INTEGER,
        archived_end_seq INTEGER,
        active_skills_block TEXT,
        subagent_outputs TEXT NOT NULL DEFAULT '[]',
        modified_files TEXT NOT NULL DEFAULT '[]',
        read_files TEXT NOT NULL DEFAULT '[]',
        created_at INTEGER NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_compactions_session_seq
        ON compactions (session_id, up_to_seq DESC, id DESC);
"};

const SESSION_ARCHIVED_INDEX_DDL: &str = indoc! {"
    CREATE INDEX IF NOT EXISTS idx_sessions_archived_updated_at
        ON sessions (archived_at, updated_at DESC, id ASC);
"};

const FILE_SNAPSHOTS_DDL: &str = indoc! {"
    CREATE TABLE IF NOT EXISTS file_snapshots (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        turn_seq INTEGER,
        tool_call_id TEXT NOT NULL,
        path TEXT NOT NULL,
        existed INTEGER NOT NULL,
        pre_blob_sha256 TEXT REFERENCES blobs(sha256),
        pre_size_bytes INTEGER,
        pre_mode INTEGER,
        oversized INTEGER NOT NULL DEFAULT 0,
        post_sha256 TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_file_snapshots_session_turn
        ON file_snapshots (session_id, turn_seq, id);

    CREATE INDEX IF NOT EXISTS idx_file_snapshots_session_tool_call
        ON file_snapshots (session_id, tool_call_id);

    CREATE INDEX IF NOT EXISTS idx_file_snapshots_pre_blob
        ON file_snapshots (pre_blob_sha256)
        WHERE pre_blob_sha256 IS NOT NULL;
"};

pub(super) fn migrate(conn: &mut Connection) -> Result<(), SessionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version =
        sqlite::check_schema_version(&tx, CURRENT_SCHEMA_VERSION, |version, max_supported| {
            SessionError::UnsupportedSchemaVersion {
                version,
                max_supported,
            }
        })?;

    if version == 0 {
        tx.execute_batch(FRESH_V2_CORE_DDL)?;
    } else {
        ensure_table_columns(&tx, "sessions", SESSION_V2_COLUMNS)?;
        ensure_table_columns(&tx, "messages", MESSAGE_V2_COLUMNS)?;
        ensure_table_columns(&tx, "compactions", COMPACTION_V2_COLUMNS)?;
        if version < 2 {
            unwrap_v1_compaction_summaries(&tx)?;
        }
    }
    tx.execute_batch(SESSION_ARCHIVED_INDEX_DDL)?;
    tx.execute_batch(FILE_SNAPSHOTS_DDL)?;

    tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn unwrap_compaction_summary_tags(summary: &str) -> Option<&str> {
    summary
        .trim()
        .strip_prefix(SUMMARY_OPEN_TAG)
        .and_then(|rest| rest.strip_suffix(SUMMARY_CLOSE_TAG))
        .map(str::trim)
}

fn unwrap_v1_compaction_summaries(tx: &Transaction<'_>) -> Result<(), SessionError> {
    let mut select = tx.prepare("SELECT id, summary FROM compactions")?;
    let rows: Vec<(i64, String)> = select
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(select);

    let mut update = tx.prepare("UPDATE compactions SET summary = ?1 WHERE id = ?2")?;
    for (id, summary) in rows {
        if let Some(inner) = unwrap_compaction_summary_tags(&summary) {
            update.execute(params![inner, id])?;
        }
    }
    Ok(())
}

fn ensure_table_columns(
    tx: &Transaction<'_>,
    table: &str,
    columns: &[ColumnUpgrade],
) -> Result<(), SessionError> {
    let existing = table_columns(tx, table)?;

    for &(name, definition, _) in columns {
        if !existing.contains(name) {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {name} {definition};"
            ))?;
        }
    }

    Ok(())
}

fn column_or_default(
    existing: &HashSet<String>,
    columns: &[ColumnUpgrade],
    name: &'static str,
) -> &'static str {
    let (_, _, default_expr) = columns
        .iter()
        .copied()
        .find(|&(col, _, _)| col == name)
        .expect("probed column must be listed in v2 column upgrades");
    if existing.contains(name) {
        name
    } else {
        default_expr
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, SessionError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(columns)
}

fn has_table(conn: &Connection, table: &str) -> Result<bool, SessionError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

#[cfg(test)]
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, SessionError> {
    Ok(table_columns(conn, table)?.contains(column))
}

pub(super) fn store_message_blobs(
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
                    indoc! {"
                        INSERT OR IGNORE INTO blobs (sha256, media_type, size_bytes, data, created_at)
                        VALUES (?1, ?2, ?3, ?4, ?5)
                    "},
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

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_sha256_hex(&digest)
}

pub(super) fn encode_sha256_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use indoc::formatdoc;
    use rusqlite::Connection;

    use super::{CURRENT_SCHEMA_VERSION, migrate};
    use crate::test_support::TEST_MODEL;

    #[test]
    fn initializes_fresh_database_idempotently() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");

        migrate(&mut conn).expect("initialize schema");
        migrate(&mut conn).expect("schema initialization is idempotent");

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        let index_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_sessions_parent_id'",
                [],
                |row| row.get(0),
            )
            .expect("check index");
        assert_eq!(index_exists, 1);

        let archived_index_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_sessions_archived_updated_at'",
                [],
                |row| row.get(0),
            )
            .expect("check archived index");
        assert_eq!(archived_index_exists, 1);
    }

    #[test]
    fn migrates_v1_database_with_empty_skill_column_defaults() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");
        conn.execute_batch(&formatdoc! {r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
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
            CREATE TABLE compactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                trigger TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
            VALUES ('s1', 'Legacy', '{TEST_MODEL}', '/tmp', 1, 1);
            INSERT INTO messages (session_id, seq, role, content, created_at)
            VALUES ('s1', 0, 'user', '[{{"type":"text","text":"hi"}}]', 1);
            INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
            VALUES ('s1', 0, '<compaction-summary>old</compaction-summary>', 'manual', 1);
            PRAGMA user_version = 1;
        "#})
            .expect("seed v1 schema");

        migrate(&mut conn).expect("migrate v1 to v2");

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        let loaded_skills: String = conn
            .query_row(
                "SELECT loaded_skills FROM messages WHERE session_id = 's1' AND seq = 0",
                [],
                |row| row.get(0),
            )
            .expect("read migrated messages.loaded_skills");
        assert_eq!(loaded_skills, "[]");

        let row = read_migrated_compaction_row(&conn, "s1");
        assert_eq!(row.summary, "old");
        assert_eq!(row.active_skills, "[]");
        assert_eq!(row.archived_start_seq, None);
        assert_eq!(row.archived_end_seq, None);
        assert_eq!(row.active_skills_block, None);
        assert_eq!(row.subagent_outputs, "[]");
        assert_eq!(row.modified_files, "[]");
        assert_eq!(row.read_files, "[]");

        let table_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'file_snapshots'",
                [],
                |row| row.get(0),
            )
            .expect("check file_snapshots table");
        assert_eq!(table_exists, 1);

        for index_name in [
            "idx_file_snapshots_session_turn",
            "idx_file_snapshots_session_tool_call",
            "idx_file_snapshots_pre_blob",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index_name],
                    |row| row.get(0),
                )
                .expect("check index");
            assert_eq!(exists, 1, "missing expected index {index_name}");
        }
    }

    #[test]
    fn upgrades_existing_v2_database_missing_structured_compaction_columns() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");
        conn.execute_batch(&formatdoc! {r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                loaded_skills TEXT NOT NULL DEFAULT '[]',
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
            CREATE TABLE compactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                trigger TEXT NOT NULL,
                active_skills TEXT NOT NULL DEFAULT '[]',
                created_at INTEGER NOT NULL
            );
            INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
            VALUES ('s2', 'Early v2', '{TEST_MODEL}', '/tmp', 1, 1);
            INSERT INTO compactions (session_id, up_to_seq, summary, trigger, active_skills, created_at)
            VALUES ('s2', 0, 'Summary body', 'manual', '["rust"]', 1);
            PRAGMA user_version = 2;
        "#})
            .expect("seed early v2 schema");

        migrate(&mut conn).expect("add structured compaction columns to existing v2 db");
        migrate(&mut conn).expect("re-running v2 migration is idempotent");

        let row = read_migrated_compaction_row(&conn, "s2");
        assert_eq!(row.archived_start_seq, None);
        assert_eq!(row.archived_end_seq, None);
        assert_eq!(row.active_skills_block, None);
        assert_eq!(row.subagent_outputs, "[]");
        assert_eq!(row.modified_files, "[]");
        assert_eq!(row.read_files, "[]");
        assert!(
            super::has_column(&conn, "messages", "display").expect("check messages.display column")
        );
        assert!(
            super::has_column(&conn, "sessions", "cost_micros")
                .expect("check sessions.cost_micros column")
        );
    }

    #[test]
    fn upgrades_early_v2_database_missing_skills_and_file_snapshots() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");
        conn.execute_batch(&formatdoc! {r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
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
            CREATE TABLE compactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                trigger TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
            VALUES ('s3', 'Bare v2', '{TEST_MODEL}', '/tmp', 1, 1);
            INSERT INTO messages (session_id, seq, role, content, created_at)
            VALUES ('s3', 0, 'user', '[{{"type":"text","text":"hello"}}]', 1);
            INSERT INTO compactions (session_id, up_to_seq, summary, trigger, created_at)
            VALUES ('s3', 0, 'Summary body', 'manual', 1);
            PRAGMA user_version = 2;
        "#})
            .expect("seed bare v2 schema");

        migrate(&mut conn).expect("upgrade bare v2 db to full v2 schema");

        let loaded_skills: String = conn
            .query_row(
                "SELECT loaded_skills FROM messages WHERE session_id = 's3' AND seq = 0",
                [],
                |row| row.get(0),
            )
            .expect("read upgraded messages.loaded_skills");
        assert_eq!(loaded_skills, "[]");

        let row = read_migrated_compaction_row(&conn, "s3");
        assert_eq!(row.summary, "Summary body");
        assert_eq!(row.active_skills, "[]");
        assert!(
            super::has_table(&conn, "file_snapshots").expect("check upgraded file_snapshots table")
        );
    }

    struct MigratedCompactionRow {
        summary: String,
        active_skills: String,
        archived_start_seq: Option<i64>,
        archived_end_seq: Option<i64>,
        active_skills_block: Option<String>,
        subagent_outputs: String,
        modified_files: String,
        read_files: String,
    }

    fn read_migrated_compaction_row(conn: &Connection, session_id: &str) -> MigratedCompactionRow {
        conn.query_row(
            "SELECT summary, active_skills, archived_start_seq, archived_end_seq, active_skills_block, subagent_outputs, modified_files, read_files FROM compactions WHERE session_id = ?1",
            [session_id],
            |row| {
                Ok(MigratedCompactionRow {
                    summary: row.get(0)?,
                    active_skills: row.get(1)?,
                    archived_start_seq: row.get(2)?,
                    archived_end_seq: row.get(3)?,
                    active_skills_block: row.get(4)?,
                    subagent_outputs: row.get(5)?,
                    modified_files: row.get(6)?,
                    read_files: row.get(7)?,
                })
            },
        )
        .expect("read migrated compaction row")
    }
}
