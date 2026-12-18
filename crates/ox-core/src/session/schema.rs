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
                updated_at INTEGER NOT NULL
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
        let has_archived_at: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'archived_at'",
            [],
            |row| row.get(0),
        )?;
        if has_archived_at == 0 {
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN archived_at INTEGER;")?;
        }
        tx.execute_batch(indoc! {"
            CREATE INDEX IF NOT EXISTS idx_sessions_archived_updated_at
                ON sessions (archived_at, updated_at DESC, id ASC);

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
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use rusqlite::Connection;

    use super::{CURRENT_SCHEMA_VERSION, SessionError, migrate};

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
    fn migrates_v1_database_to_v2_preserving_sessions() {
        let mut conn = Connection::open_in_memory().expect("open in-memory connection");
        conn.execute_batch(indoc! {"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
                forked_from_seq INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            INSERT INTO sessions (id, title, model, working_dir, created_at, updated_at)
            VALUES ('s-legacy', 'Legacy session', 'test-model', '/tmp', 100, 200);
            PRAGMA user_version = 1;
        "})
            .expect("seed v1 schema");

        migrate(&mut conn).expect("migrate v1 to v2");
        migrate(&mut conn).expect("v2 migration is idempotent");

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version");
        assert_eq!(version, 2);

        let (title, archived_at): (String, Option<i64>) = conn
            .query_row(
                "SELECT title, archived_at FROM sessions WHERE id = 's-legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query migrated session");
        assert_eq!(title, "Legacy session");
        assert_eq!(archived_at, None);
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
