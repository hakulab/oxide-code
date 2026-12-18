//! Shared SQLite connection setup, schema version guard, and timestamp helpers.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ox_sys::fs as ox_fs;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens or creates a SQLite database at `path`, creating missing parent directories with `0o700`
/// permissions, configuring the busy timeout, enabling WAL journal mode, and enforcing `0o600`
/// permissions on the database file and its WAL / SHM sidecars.
pub(crate) fn open_sqlite<E>(
    path: &Path,
    map_io_err: impl Fn(PathBuf, io::Error) -> E,
) -> Result<Connection, E>
where
    E: From<rusqlite::Error>,
{
    ox_fs::ensure_private_parent_dir(path)
        .map_err(|source| map_io_err(path.parent().unwrap_or(path).to_path_buf(), source))?;

    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;

    ox_fs::set_private_file_mode(path).map_err(|source| map_io_err(path.to_path_buf(), source))?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar_path = PathBuf::from(sidecar);
        if let Err(err) = ox_fs::set_private_file_mode(&sidecar_path)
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

/// Read-only health inspection snapshot for a SQLite database file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqliteInspection {
    /// Filesystem path of the inspected database.
    pub path: PathBuf,
    /// Whether the database file exists on disk.
    pub exists: bool,
    /// Main database file size in bytes (`0` when missing or unreadable).
    pub size_bytes: u64,
    /// Companion `-wal` sidecar size in bytes (`0` when absent).
    pub wal_size_bytes: u64,
    /// Schema version read from `PRAGMA user_version`, when readable.
    pub schema_version: Option<u32>,
    /// Highest schema version supported by this binary.
    pub max_supported_version: u32,
    /// Whether `PRAGMA quick_check(1)` reported `"ok"`.
    pub integrity_ok: bool,
    /// Optional error message if opening or inspecting the database failed.
    pub error: Option<String>,
}

impl SqliteInspection {
    /// Returns the combined on-disk size of the main database file and its `-wal` sidecar.
    #[must_use]
    pub const fn total_size_bytes(&self) -> u64 {
        self.size_bytes.saturating_add(self.wal_size_bytes)
    }
}

/// Returns `(db_bytes, wal_bytes)` on disk for `path`, defaulting missing or unreadable files to
/// `0`.
pub(crate) fn sqlite_file_sizes(path: &Path) -> (u64, u64) {
    let db_bytes = fs::metadata(path).map_or(0, |meta| meta.len());
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_bytes = fs::metadata(PathBuf::from(wal_os)).map_or(0, |meta| meta.len());
    (db_bytes, wal_bytes)
}

/// Opens a SQLite database at `path` strictly read-only without creating missing files.
pub(crate) fn open_sqlite_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Performs a read-only inspection of a SQLite database at `path` without creating missing files.
pub fn inspect_sqlite(path: &Path, max_supported_version: u32) -> SqliteInspection {
    let mut inspection = SqliteInspection {
        path: path.to_path_buf(),
        exists: false,
        size_bytes: 0,
        wal_size_bytes: 0,
        schema_version: None,
        max_supported_version,
        integrity_ok: false,
        error: None,
    };

    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok() {
                inspection.exists = true;
                inspection.error = Some(err.to_string());
            }
            return inspection;
        }
        Err(err) => {
            inspection.exists = fs::symlink_metadata(path).is_ok();
            inspection.error = Some(err.to_string());
            return inspection;
        }
    };

    inspection.exists = true;
    inspection.size_bytes = meta.len();
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    inspection.wal_size_bytes = fs::metadata(PathBuf::from(wal_os)).map_or(0, |m| m.len());

    let conn = match open_sqlite_readonly(path) {
        Ok(conn) => conn,
        Err(err) => {
            inspection.error = Some(err.to_string());
            return inspection;
        }
    };

    match conn.pragma_query_value(None, "user_version", |row| row.get(0)) {
        Ok(version) => inspection.schema_version = Some(version),
        Err(err) => {
            inspection.error = Some(err.to_string());
            return inspection;
        }
    }

    match conn.query_row("PRAGMA quick_check(1)", [], |row| row.get::<_, String>(0)) {
        Ok(result) if result.eq_ignore_ascii_case("ok") => inspection.integrity_ok = true,
        Ok(result) => inspection.error = Some(format!("SQLite quick_check failed: {result}")),
        Err(err) => inspection.error = Some(err.to_string()),
    }

    inspection
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::{inspect_sqlite, open_sqlite};

    #[test]
    fn open_sqlite_enforces_private_dir_and_file_permissions() {
        let dir = TempDir::new().expect("tempdir");

        for db_name in ["stats.db", "sessions.db"] {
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

    #[test]
    fn inspect_sqlite_reports_healthy_missing_corrupt_and_error_paths() {
        let dir = TempDir::new().expect("tempdir");

        let valid_db = dir.path().join("valid.db");
        let conn = open_sqlite(&valid_db, |_path, err| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(err))
        })
        .expect("open valid sqlite");
        conn.pragma_update(None, "user_version", 2)
            .expect("set user_version");
        conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
            .expect("write table");
        drop(conn);

        let valid = inspect_sqlite(&valid_db, 2);
        assert!(valid.exists);
        assert!(valid.size_bytes > 0);
        assert_eq!(valid.schema_version, Some(2));
        assert!(valid.integrity_ok);
        assert!(valid.error.is_none());

        let missing = inspect_sqlite(&dir.path().join("missing.db"), 2);
        assert!(!missing.exists);
        assert_eq!(missing.size_bytes, 0);
        assert_eq!(missing.schema_version, None);
        assert!(!missing.integrity_ok);
        assert!(missing.error.is_none());

        let as_dir = dir.path().join("dir.db");
        fs::create_dir(&as_dir).expect("create dir");
        let dir_err = inspect_sqlite(&as_dir, 2);
        assert!(dir_err.exists);
        assert_eq!(dir_err.schema_version, None);
        assert!(!dir_err.integrity_ok);
        assert!(dir_err.error.is_some());

        let corrupt = dir.path().join("corrupt.db");
        fs::write(&corrupt, b"not a sqlite database").expect("write corrupt file");
        let corrupt_err = inspect_sqlite(&corrupt, 2);
        assert!(corrupt_err.exists);
        assert!(corrupt_err.size_bytes > 0);
        assert_eq!(corrupt_err.schema_version, None);
        assert!(!corrupt_err.integrity_ok);
        assert!(corrupt_err.error.is_some());
    }

    #[test]
    fn inspect_sqlite_reports_dangling_symlink_as_existing_error_without_creating_target() {
        let dir = TempDir::new().expect("tempdir");
        let missing_target = dir.path().join("missing-target.db");
        let dangling = dir.path().join("dangling.db");
        std::os::unix::fs::symlink(&missing_target, &dangling).expect("create dangling symlink");

        let inspection = inspect_sqlite(&dangling, 1);
        assert!(inspection.exists);
        assert!(!inspection.integrity_ok);
        assert!(inspection.error.is_some());
        assert!(
            !missing_target.exists(),
            "inspect_sqlite must not create symlink target"
        );
    }
}
