//! Shared SQLite connection setup, schema version guard, and timestamp helpers.

use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ox_sys::fs;
use rusqlite::Connection;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens or creates a SQLite database at `path`, creating missing parent directories with `0o700`
/// permissions, configuring the busy timeout, enabling WAL journal mode, and enforcing `0o600`
/// permissions on the database file and its WAL / SHM sidecars.
pub(crate) fn open_sqlite<E>(
    path: &Path,
    map_dir_err: impl Fn(PathBuf, io::Error) -> E,
) -> Result<Connection, E>
where
    E: From<rusqlite::Error>,
{
    fs::ensure_private_parent_dir(path)
        .map_err(|source| map_dir_err(path.parent().unwrap_or(path).to_path_buf(), source))?;

    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;

    set_private_file_mode(path).map_err(|source| map_dir_err(path.to_path_buf(), source))?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar_path = PathBuf::from(sidecar);
        if let Err(err) = set_private_file_mode(&sidecar_path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!(
                path = %sidecar_path.display(),
                error = %err,
                "failed to tighten sqlite sidecar permissions"
            );
        }
    }

    Ok(conn)
}

fn set_private_file_mode(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::open_sqlite;

    #[test]
    fn open_sqlite_enforces_private_dir_and_file_permissions() {
        let dir = TempDir::new().expect("tempdir");

        for db_name in ["state.db", "sessions.db"] {
            let parent = dir.path().join(format!("{db_name}-dir"));
            let db_path = parent.join(db_name);

            let conn = open_sqlite(&db_path, |_path, err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(err))
            })
            .expect("open sqlite");
            conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
                .expect("write table");

            let dir_mode = fs::metadata(&parent)
                .expect("parent metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "{db_name} parent dir should be 0700");

            let db_mode = fs::metadata(&db_path)
                .expect("db metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(db_mode, 0o600, "{db_name} should be 0600");

            drop(conn);

            // Re-opening after loosening permissions tightens both dir and db file.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).expect("chmod dir");
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).expect("chmod db");

            let conn = open_sqlite(&db_path, |_path, err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(err))
            })
            .expect("reopen sqlite");
            assert_eq!(
                fs::metadata(&parent)
                    .expect("parent metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&db_path)
                    .expect("db metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            drop(conn);
        }
    }
}
