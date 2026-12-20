//! Advisory file-lock leases tracking live sessions beside `sessions.db`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use ox_sys::fs as ox_fs;

use super::SessionError;

const COORDINATION_LOCK_FILENAME: &str = ".coordination.lock";
const LEASE_LOCK_SUFFIX: &str = ".lock";

/// Directory of advisory lock files beside a SQLite session database.
///
/// Coordinates lease acquisition, release, and pruning with a two-level lock protocol:
///
/// - Acquiring a session lease takes `.coordination.lock` shared, opens `<session_id>.lock`,
///   takes a shared lock on `<session_id>.lock`, and drops `.coordination.lock`.
/// - Releasing a lease attempts a non-blocking exclusive lock on `.coordination.lock` and removes
///   `<session_id>.lock` only when no other holder still locks it.
/// - Destructive pruning takes `.coordination.lock` exclusive, probes each `<session_id>.lock`
///   with a non-blocking exclusive lock to distinguish live sessions from stale files, and holds
///   `.coordination.lock` until pruning finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLeaseDir {
    dir: PathBuf,
}

impl SessionLeaseDir {
    /// Derives the canonical lease directory path beside `db_path`.
    pub fn for_db(db_path: impl AsRef<Path>) -> Self {
        Self {
            dir: lease_dir_for_db(db_path.as_ref()),
        }
    }

    /// Returns the filesystem path of the lease directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Acquires a shared liveness lease for `session_id`.
    ///
    /// Multiple processes may hold concurrent leases for the same session. The session remains
    /// protected from pruning until every lease holder drops its [`SessionLease`] or exits.
    pub fn acquire(&self, session_id: &str) -> Result<SessionLease, SessionError> {
        validate_session_id(session_id, &self.dir)?;
        reject_symlinked_dir(&self.dir)?;
        ox_fs::ensure_private_dir(&self.dir).map_err(|source| SessionError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let coord_path = self.dir.join(COORDINATION_LOCK_FILENAME);
        let coord = open_lock_file(&coord_path)?;
        coord.lock_shared().map_err(|source| SessionError::Io {
            path: coord_path.clone(),
            source,
        })?;

        let lock_path = self.dir.join(format!("{session_id}{LEASE_LOCK_SUFFIX}"));
        let lock_file = open_lock_file(&lock_path)?;
        lock_file.lock_shared().map_err(|source| SessionError::Io {
            path: lock_path.clone(),
            source,
        })?;

        // Unlock before close: concurrent `posix_spawn` briefly refs the open file description.
        _ = coord.unlock();
        drop(coord);

        Ok(SessionLease {
            session_id: session_id.to_owned(),
            lock_file: Some(lock_file),
            lock_path,
            coord_path,
        })
    }

    /// Probes currently leased session identifiers without creating or mutating any files.
    pub fn probe_live_readonly(&self) -> Result<HashSet<String>, SessionError> {
        if !reject_symlinked_dir(&self.dir)? {
            return Ok(HashSet::new());
        }
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
            Err(source) => {
                return Err(SessionError::Io {
                    path: self.dir.clone(),
                    source,
                });
            }
        };

        let mut live = HashSet::new();
        for entry in entries {
            let entry = entry.map_err(|source| SessionError::Io {
                path: self.dir.clone(),
                source,
            })?;
            let Some(session_id) = session_id_from_filename(&entry.file_name()) else {
                continue;
            };
            let path = entry.path();
            let Some(file) = open_regular_lock_for_probe(&path)? else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {
                    _ = file.unlock();
                }
                Err(TryLockError::WouldBlock) => {
                    live.insert(session_id);
                }
                Err(TryLockError::Error(source)) => {
                    return Err(SessionError::Io { path, source });
                }
            }
        }
        Ok(live)
    }

    /// Acquires exclusive prune coordination, probes live leases, and removes stale lock files.
    ///
    /// Fails closed if the lease directory or lock files cannot be verified so destructive pruning
    /// never runs with an incomplete live set.
    pub fn lock_for_prune(&self) -> Result<PruneLeaseGuard, SessionError> {
        reject_symlinked_dir(&self.dir)?;
        ox_fs::ensure_private_dir(&self.dir).map_err(|source| SessionError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let coord_path = self.dir.join(COORDINATION_LOCK_FILENAME);
        let coord = open_lock_file(&coord_path)?;
        coord.lock().map_err(|source| SessionError::Io {
            path: coord_path,
            source,
        })?;

        let entries = fs::read_dir(&self.dir).map_err(|source| SessionError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let mut live_session_ids = HashSet::new();
        for entry in entries {
            let entry = entry.map_err(|source| SessionError::Io {
                path: self.dir.clone(),
                source,
            })?;
            let Some(session_id) = session_id_from_filename(&entry.file_name()) else {
                continue;
            };
            let path = entry.path();
            let Some(file) = open_regular_lock_for_probe(&path)? else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {
                    _ = file.unlock();
                    drop(file);
                    if let Err(err) = fs::remove_file(&path)
                        && err.kind() != ErrorKind::NotFound
                    {
                        return Err(SessionError::Io { path, source: err });
                    }
                }
                Err(TryLockError::WouldBlock) => {
                    live_session_ids.insert(session_id);
                }
                Err(TryLockError::Error(source)) => {
                    return Err(SessionError::Io { path, source });
                }
            }
        }

        Ok(PruneLeaseGuard {
            coord,
            live_session_ids,
        })
    }
}

/// Active liveness lease for a single session.
///
/// Dropping this handle releases the underlying advisory file lock and unlinks the lock file when
/// no other holder remains.
#[derive(Debug)]
pub struct SessionLease {
    session_id: String,
    lock_file: Option<File>,
    lock_path: PathBuf,
    coord_path: PathBuf,
}

impl SessionLease {
    /// Returns the identifier of the leased session.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        let coord = ox_fs::open_regular_nonblocking(&self.coord_path)
            .ok()
            .flatten()
            .filter(|file| file.try_lock().is_ok());

        // Unlock before close: concurrent `posix_spawn` briefly refs the open file description.
        if let Some(lock_file) = self.lock_file.take() {
            _ = lock_file.unlock();
            drop(lock_file);
        }

        if let Some(coord) = coord {
            if let Ok(Some(probe)) = open_regular_lock_for_probe(&self.lock_path)
                && probe.try_lock().is_ok()
            {
                _ = probe.unlock();
                drop(probe);
                _ = fs::remove_file(&self.lock_path);
            }
            _ = coord.unlock();
            drop(coord);
        }
    }
}

/// Exclusive coordination guard held across a destructive session prune operation.
#[derive(Debug)]
pub struct PruneLeaseGuard {
    coord: File,
    live_session_ids: HashSet<String>,
}

impl PruneLeaseGuard {
    /// Returns the set of session identifiers currently holding live leases.
    pub fn live_session_ids(&self) -> &HashSet<String> {
        &self.live_session_ids
    }
}

impl Drop for PruneLeaseGuard {
    fn drop(&mut self) {
        // Unlock before close: concurrent `posix_spawn` briefly refs the open file description.
        _ = self.coord.unlock();
    }
}

fn lease_dir_for_db(db_path: &Path) -> PathBuf {
    let canonical_db = fs::canonicalize(db_path).unwrap_or_else(|_| {
        match (db_path.parent(), db_path.file_name()) {
            (Some(parent), Some(name)) => {
                let parent_dir = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                fs::canonicalize(parent_dir)
                    .map_or_else(|_| db_path.to_path_buf(), |canon| canon.join(name))
            }
            _ => db_path.to_path_buf(),
        }
    });
    let mut os = canonical_db.into_os_string();
    os.push(".leases");
    PathBuf::from(os)
}

fn validate_session_id(session_id: &str, dir: &Path) -> Result<(), SessionError> {
    if session_id.is_empty()
        || session_id.starts_with('.')
        || session_id.contains('/')
        || session_id.contains('\0')
    {
        return Err(SessionError::Io {
            path: dir.to_path_buf(),
            source: io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid session id for lease lock: {session_id}"),
            ),
        });
    }
    Ok(())
}

fn session_id_from_filename(name: &std::ffi::OsStr) -> Option<String> {
    let name = name.to_str()?;
    if name == COORDINATION_LOCK_FILENAME || name.starts_with('.') {
        return None;
    }
    let session_id = name.strip_suffix(LEASE_LOCK_SUFFIX)?;
    if session_id.is_empty() {
        return None;
    }
    Some(session_id.to_owned())
}

/// Verifies `dir` is either absent (`Ok(false)`) or a real directory (`Ok(true)`), rejecting
/// symlinks and non-directories.
fn reject_symlinked_dir(dir: &Path) -> Result<bool, SessionError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(SessionError::Io {
            path: dir.to_path_buf(),
            source: io::Error::new(
                ErrorKind::InvalidInput,
                "session lease directory must be a regular directory, not a symlink",
            ),
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(SessionError::Io {
            path: dir.to_path_buf(),
            source,
        }),
    }
}

fn open_regular_lock_for_probe(path: &Path) -> Result<Option<File>, SessionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => return Ok(None),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(SessionError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    match ox_fs::open_regular_nonblocking(path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(SessionError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn open_lock_file(path: &Path) -> Result<File, SessionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(SessionError::Io {
                path: path.to_path_buf(),
                source: io::Error::new(
                    ErrorKind::InvalidInput,
                    "session lease lock path must be a regular file",
                ),
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(SessionError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|source| SessionError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let meta = file.metadata().map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(SessionError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(
                ErrorKind::InvalidInput,
                "session lease lock path must be a regular file",
            ),
        });
    }
    ox_fs::set_private_file_mode(path).map_err(|source| SessionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{LEASE_LOCK_SUFFIX, SessionLeaseDir};

    #[test]
    fn lease_protects_session_until_all_holders_drop() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let lease_dir = SessionLeaseDir::for_db(&db_path);

        let lease_a = lease_dir.acquire("session-1").expect("acquire lease a");
        let lease_b = lease_dir.acquire("session-1").expect("acquire lease b");
        assert_eq!(lease_a.session_id(), "session-1");

        let readonly_live = lease_dir
            .probe_live_readonly()
            .expect("probe live readonly");
        assert!(readonly_live.contains("session-1"));

        let guard = lease_dir.lock_for_prune().expect("lock for prune");
        assert!(guard.live_session_ids().contains("session-1"));
        drop(guard);

        drop(lease_a);
        let guard = lease_dir
            .lock_for_prune()
            .expect("lock after first release");
        assert!(
            guard.live_session_ids().contains("session-1"),
            "session must stay live while second holder remains"
        );
        drop(guard);

        drop(lease_b);
        let lock_file = lease_dir
            .dir()
            .join(format!("session-1{LEASE_LOCK_SUFFIX}"));
        assert!(
            !lock_file.exists(),
            "dropping last lease should unlink lock file"
        );

        let guard = lease_dir
            .lock_for_prune()
            .expect("lock after final release");
        assert!(!guard.live_session_ids().contains("session-1"));
    }

    #[test]
    fn stale_lock_file_does_not_block_prune_and_is_cleaned_up() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let lease_dir = SessionLeaseDir::for_db(&db_path);

        fs::create_dir_all(lease_dir.dir()).expect("create lease dir");
        let stale_path = lease_dir.dir().join("crashed-session.lock");
        fs::write(&stale_path, b"").expect("write stale lock");

        let readonly_live = lease_dir
            .probe_live_readonly()
            .expect("probe live readonly");
        assert!(readonly_live.is_empty());
        assert!(
            stale_path.exists(),
            "readonly probe must not unlink stale lock files"
        );

        let guard = lease_dir.lock_for_prune().expect("lock for prune");
        assert!(guard.live_session_ids().is_empty());
        assert!(
            !stale_path.exists(),
            "lock_for_prune should remove stale lock files"
        );
    }

    #[test]
    fn probe_live_readonly_does_not_create_missing_lease_dir() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let lease_dir = SessionLeaseDir::for_db(&db_path);

        let live = lease_dir
            .probe_live_readonly()
            .expect("probe missing lease dir");
        assert!(live.is_empty());
        assert!(
            !lease_dir.dir().exists(),
            "readonly probe must not create lease directory"
        );
    }

    #[test]
    fn lock_for_prune_fails_closed_when_lease_dir_is_obstructed() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let lease_dir = SessionLeaseDir::for_db(&db_path);

        fs::write(lease_dir.dir(), b"not a directory").expect("create obstructing file");

        let err = lease_dir
            .lock_for_prune()
            .expect_err("obstructed lease dir must fail closed");
        assert!(matches!(err, crate::session::SessionError::Io { .. }));
    }

    #[test]
    fn symlinked_db_path_shares_canonical_lease_dir() {
        let dir = TempDir::new().expect("tempdir");
        let real_dir = dir.path().join("real");
        let link_dir = dir.path().join("link");
        fs::create_dir(&real_dir).expect("create real dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("create symlink");

        let real_db = real_dir.join("sessions.db");
        let link_db = link_dir.join("sessions.db");
        fs::write(&real_db, b"").expect("create db placeholder");

        assert_eq!(
            SessionLeaseDir::for_db(&real_db).dir(),
            SessionLeaseDir::for_db(&link_db).dir(),
        );
    }

    #[test]
    fn rejects_symlinked_lease_dir_and_ignores_non_regular_lock_entries() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("sessions.db");
        let lease_dir = SessionLeaseDir::for_db(&db_path);

        let unrelated = dir.path().join("unrelated");
        fs::create_dir(&unrelated).expect("create unrelated dir");
        let cargo_lock = unrelated.join("Cargo.lock");
        fs::write(&cargo_lock, b"keep me").expect("write Cargo.lock");
        std::os::unix::fs::symlink(&unrelated, lease_dir.dir()).expect("symlink lease dir");

        assert!(lease_dir.probe_live_readonly().is_err());
        assert!(lease_dir.lock_for_prune().is_err());
        assert!(lease_dir.acquire("session-1").is_err());
        assert!(
            cargo_lock.exists(),
            "unrelated target file must never be deleted through symlinked lease dir"
        );

        fs::remove_file(lease_dir.dir()).expect("remove symlink");
        fs::create_dir(lease_dir.dir()).expect("create real lease dir");
        let symlinked_lock = lease_dir.dir().join("evil.lock");
        std::os::unix::fs::symlink(&cargo_lock, &symlinked_lock).expect("symlink lock entry");

        let live = lease_dir
            .probe_live_readonly()
            .expect("probe ignores non-regular lock entry");
        assert!(live.is_empty());

        let guard = lease_dir
            .lock_for_prune()
            .expect("lock_for_prune ignores non-regular lock entry");
        assert!(guard.live_session_ids().is_empty());
        drop(guard);
        assert!(
            symlinked_lock.symlink_metadata().is_ok() && cargo_lock.exists(),
            "non-regular lock entry and its target must not be unlinked"
        );
    }
}
