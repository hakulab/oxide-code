//! SQLite schema migrations and content-addressed blob storage for sessions.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use indoc::indoc;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};

use super::SessionError;
use crate::message::{AttachmentSource, ContentBlock};
use crate::sqlite;

/// Highest SQLite schema version supported by [`super::SessionStore`].
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

pub(super) fn migrate(conn: &mut Connection) -> Result<(), SessionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version =
        sqlite::check_schema_version(&tx, CURRENT_SCHEMA_VERSION, |version, max_supported| {
            SessionError::UnsupportedSchemaVersion {
                version,
                max_supported,
            }
        })?;

    if version < 1 {
        tx.execute_batch(indoc! {"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                archived_at INTEGER
            );

            CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
                ON sessions (updated_at DESC, id ASC);

            CREATE INDEX IF NOT EXISTS idx_sessions_parent_id
                ON sessions (parent_session_id, updated_at DESC, id ASC);

            CREATE INDEX IF NOT EXISTS idx_sessions_archived_updated_at
                ON sessions (archived_at, updated_at DESC, id ASC);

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

            CREATE TABLE IF NOT EXISTS compactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                trigger TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_compactions_session_seq
                ON compactions (session_id, up_to_seq DESC, id DESC);

            PRAGMA user_version = 1;
        "})?;
    }

    if version < 2 {
        tx.execute_batch(indoc! {"
            ALTER TABLE messages ADD COLUMN loaded_skills TEXT NOT NULL DEFAULT '[]';
            ALTER TABLE compactions ADD COLUMN active_skills TEXT NOT NULL DEFAULT '[]';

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

            PRAGMA user_version = 2;
        "})?;
    }

    tx.commit()?;
    Ok(())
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

    use super::{CURRENT_SCHEMA_VERSION, SessionError, migrate};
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

        let active_skills: String = conn
            .query_row(
                "SELECT active_skills FROM compactions WHERE session_id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("read migrated compactions.active_skills");
        assert_eq!(active_skills, "[]");
    }

    #[test]
    fn rejects_newer_schema_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .expect("bump user_version");

        let err = migrate(&mut conn).expect_err("reject future schema version");
        assert!(matches!(
            err,
            SessionError::UnsupportedSchemaVersion {
                version,
                max_supported,
            } if version == CURRENT_SCHEMA_VERSION + 1 && max_supported == CURRENT_SCHEMA_VERSION
        ));
    }
}
