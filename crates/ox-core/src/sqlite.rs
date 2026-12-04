//! Shared SQLite connection setup, schema version guard, and timestamp helpers.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::fs;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens or creates a SQLite database at `path`, creating missing parent directories, configuring
/// the busy timeout, and enabling WAL journal mode.
pub(crate) fn open_sqlite<E>(
    path: &Path,
    map_dir_err: impl FnOnce(PathBuf, io::Error) -> E,
) -> Result<Connection, E>
where
    E: From<rusqlite::Error>,
{
    fs::ensure_parent_dir(path)
        .map_err(|source| map_dir_err(path.parent().unwrap_or(path).to_path_buf(), source))?;

    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(conn)
}

/// Opens an ephemeral in-memory SQLite database with the shared busy timeout configured.
pub(crate) fn open_in_memory() -> rusqlite::Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Reads `PRAGMA user_version` and rejects databases newer than `max_supported`.
pub(crate) fn check_schema_version<E>(
    conn: &Connection,
    max_supported: u32,
    map_unsupported: impl FnOnce(u32, u32) -> E,
) -> Result<u32, E>
where
    E: From<rusqlite::Error>,
{
    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > max_supported {
        return Err(map_unsupported(version, max_supported));
    }
    Ok(version)
}

/// Returns the current wall-clock time in Unix epoch milliseconds.
pub fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}
