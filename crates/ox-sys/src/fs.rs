//! Shared filesystem and path helpers.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use tempfile::NamedTempFile;

const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_SYMLINK_DEPTH: usize = 40;

/// Ensures `dir` exists as a private (`0o700`) directory.
///
/// Creates missing directories with mode `0o700`. If `dir` already exists, rejects non-directories
/// with [`ErrorKind::AlreadyExists`], and tightens user-owned non-sticky directories whose group
/// or world permission bits are set to `0o700`.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                let dir_display = dir.display();
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("{dir_display} exists and is not a directory"),
                ));
            }
            let mode = meta.mode();
            if meta.uid() == rustix::process::geteuid().as_raw()
                && (mode & 0o1000) == 0
                && (mode & 0o077) != 0
            {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)
        }
        Err(err) => Err(err),
    }
}

/// Ensures the parent directory of `path` exists as a private (`0o700`) directory.
pub fn ensure_private_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    Ok(())
}

/// Tightens `path` to owner-only read / write (`0o600`) permissions.
pub fn set_private_file_mode(path: &Path) -> io::Result<()> {
    let mode = fs::metadata(path)?.permissions().mode();
    if (mode & 0o777) != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum AtomicWriteMode {
    CreateNew,
    PreserveExisting,
    Private,
    Explicit(u32),
}

/// Creates `path` atomically with `contents` and returns the open file.
///
/// Creates missing parent directories, retains the temporary file's `0o600` mode, and returns
/// [`ErrorKind::AlreadyExists`] if a file or symlink occupies the destination when published.
pub fn atomic_create(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<File> {
    atomic_write_with_mode(path, contents.as_ref(), AtomicWriteMode::CreateNew)
}

/// Writes `contents` to `path` atomically and returns the open file that was published.
///
/// Preserves the permissions of an existing file at `path`. When creating a new file, retains the
/// temporary file's `0o600` mode.
pub fn atomic_write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<File> {
    atomic_write_with_mode(path, contents.as_ref(), AtomicWriteMode::PreserveExisting)
}

/// Writes `contents` to `path` atomically with `mode & 0o777` applied to the temporary file before
/// renaming it into place, returning the published open file.
pub fn atomic_write_with_mode_bits(
    path: &Path,
    contents: impl AsRef<[u8]>,
    mode: u32,
) -> io::Result<File> {
    atomic_write_with_mode(
        path,
        contents.as_ref(),
        AtomicWriteMode::Explicit(mode & 0o777),
    )
}

/// Writes `contents` to `path` atomically with `0o600` permissions.
///
/// Missing parent directories are created with mode `0o700`. Pre-existing parent directories are
/// left with their existing permissions so shared directories such as `/tmp` are never altered.
pub fn atomic_write_private(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    atomic_write_with_mode(path, contents.as_ref(), AtomicWriteMode::Private).map(drop)
}

fn atomic_write_with_mode(path: &Path, contents: &[u8], mode: AtomicWriteMode) -> io::Result<File> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            match mode {
                AtomicWriteMode::CreateNew
                | AtomicWriteMode::PreserveExisting
                | AtomicWriteMode::Explicit(_) => {
                    fs::create_dir_all(parent)?;
                }
                AtomicWriteMode::Private => {
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                }
            }
            parent
        }
        _ => Path::new("."),
    };

    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(contents)?;
    temp.flush()?;
    match mode {
        AtomicWriteMode::CreateNew => {}
        AtomicWriteMode::PreserveExisting => match fs::metadata(path) {
            Ok(meta) => temp.as_file().set_permissions(meta.permissions())?,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        },
        AtomicWriteMode::Private => {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        AtomicWriteMode::Explicit(bits) => {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(bits))?;
        }
    }
    temp.as_file().sync_all()?;
    match mode {
        AtomicWriteMode::CreateNew => temp.persist_noclobber(path),
        AtomicWriteMode::PreserveExisting
        | AtomicWriteMode::Private
        | AtomicWriteMode::Explicit(_) => temp.persist(path),
    }
    .map_err(|err| err.error)
}

/// Returns the sibling lock file path (`<path>.lock`) for `path`.
#[must_use]
pub fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Opens or creates a private (`0o600`) regular file at `path` without following symlinks
/// (`O_NOFOLLOW`), tightening permissions on the open file descriptor when needed.
pub fn open_private_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    open_private_regular_file(path, &mut options)
}

/// Opens an existing private (`0o600`) regular file at `path` for read / write without following
/// symlinks (`O_NOFOLLOW`).
pub fn open_existing_private_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    open_private_regular_file(path, &mut options)
}

/// Acquires an exclusive advisory lock on a private (`0o600`, `O_NOFOLLOW`) lock file at
/// `lock_path`, polling until `timeout` elapses and returning [`ErrorKind::TimedOut`] on expiry.
pub fn acquire_private_lock(lock_path: &Path, timeout: Duration) -> io::Result<File> {
    acquire_private_lock_until(lock_path, timeout, || false)
}

/// Acquires an exclusive advisory lock on a private (`0o600`, `O_NOFOLLOW`) lock file at
/// `lock_path`, polling until `timeout` elapses or `should_cancel` returns `true`.
///
/// Returns [`ErrorKind::Interrupted`] if `should_cancel` triggers before the lock is acquired, and
/// [`ErrorKind::TimedOut`] if `timeout` expires first.
pub fn acquire_private_lock_until(
    lock_path: &Path,
    timeout: Duration,
    mut should_cancel: impl FnMut() -> bool,
) -> io::Result<File> {
    let lock_display = lock_path.display();
    let cancelled_err = || {
        io::Error::new(
            ErrorKind::Interrupted,
            format!("cancelled waiting for lock `{lock_display}`"),
        )
    };
    if should_cancel() {
        return Err(cancelled_err());
    }
    let file = open_private_lock_file(lock_path)?;
    let deadline = Instant::now() + timeout;
    loop {
        if should_cancel() {
            return Err(cancelled_err());
        }
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        format!("timed out waiting for lock `{lock_display}`"),
                    ));
                }
                std::thread::sleep(LOCK_POLL_INTERVAL);
            }
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
}

/// Opens or creates a private (`0o600`) regular file for appending without following symlinks
/// (`O_NOFOLLOW`), creating missing parent directories with mode `0o700` and tightening
/// permissions on the open file descriptor when needed.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    open_private_regular_file(path, &mut options)
}

fn open_private_regular_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let path_display = path.display();
    let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed();
    let file = options
        .mode(0o600)
        .custom_flags(flags)
        .open(path)
        .map_err(|err| {
            // `open(O_WRONLY | O_NONBLOCK)` fails with `ENXIO` on a readerless FIFO or missing
            // device node rather than blocking.
            if Errno::from_io_error(&err) == Some(Errno::NXIO) {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{path_display} must be a regular file"),
                )
            } else {
                err
            }
        })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{path_display} must be a regular file"),
        ));
    }
    let current_flags = fcntl_getfl(&file)?;
    if current_flags.contains(OFlags::NONBLOCK) {
        fcntl_setfl(&file, current_flags - OFlags::NONBLOCK)?;
    }
    if (meta.permissions().mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Opens `path` read-only with `O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW` and returns the open file
/// only if it refers to a regular file.
///
/// Rejects symlinks (mapping `ELOOP`) and non-regular files such as directories, FIFOs, or device
/// nodes with [`ErrorKind::InvalidInput`] without blocking on `open`.
pub fn open_regular_nofollow_nonblocking(path: &Path) -> io::Result<File> {
    let path_display = path.display();
    open_regular_readonly(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW,
    )
    .map_err(|err| {
        if Errno::from_io_error(&err) == Some(Errno::LOOP) {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("{path_display} must not be a symlink"),
            )
        } else {
            err
        }
    })?
    .ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("{path_display} must be a regular file"),
        )
    })
}

/// Opens `path` read-only with `O_NONBLOCK | O_CLOEXEC` and returns `Ok(Some(file))` only if it
/// refers to a regular file.
///
/// Returns `Ok(None)` for non-regular files such as directories, FIFOs, or device nodes without
/// blocking on `open`.
pub fn open_regular_nonblocking(path: &Path) -> io::Result<Option<File>> {
    open_regular_readonly(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC)
}

fn open_regular_readonly(path: &Path, flags: OFlags) -> io::Result<Option<File>> {
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
    let file = File::from(fd);
    if file.metadata()?.is_file() {
        Ok(Some(file))
    } else {
        Ok(None)
    }
}

/// Reads `path` as UTF-8 text, returning `Ok(None)` when the file does not exist.
pub fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Lists regular files in `dir` whose extension matches `ext` (ASCII case-insensitively), sorted
/// lexicographically by path.
///
/// Returns an empty vector when `dir` does not exist.
pub fn list_files_with_extension(dir: &Path, ext: &str) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case(ext))
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Lexically normalizes `.` and `..` components without filesystem access or symlink lookup.
///
/// Parent traversal (`..`) pops a preceding normal component, clamps at a root or prefix, and
/// otherwise stays relative.
#[must_use]
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    _ = normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normalized.push(component.as_os_str()),
            },
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Resolves the current executable path, canonicalizing it on a best-effort basis.
pub fn current_exe_canonical() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(canonicalize_best_effort(&exe).unwrap_or(exe))
}

/// Resolves symlinks (including broken symlinks) and normalizes `.` / `..` components even when
/// trailing path segments do not yet exist on disk.
///
/// Relative paths are anchored against the current working directory when available. Returns
/// `None` if symlink depth exceeds 40 hops or reading a link fails.
pub fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    let anchored = if path.is_relative() {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    } else {
        path.to_path_buf()
    };

    let mut pending: VecDeque<OwnedComponent> =
        anchored.components().map(OwnedComponent::from).collect();

    let mut resolved = PathBuf::new();
    let mut symlink_hops = 0usize;

    while let Some(comp) = pending.pop_front() {
        match comp {
            OwnedComponent::Prefix(prefix) => resolved.push(prefix),
            OwnedComponent::RootDir => resolved.push(Component::RootDir.as_os_str()),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                if matches!(
                    resolved.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    _ = resolved.pop();
                } else if !resolved.has_root() {
                    resolved.push(Component::ParentDir.as_os_str());
                }
            }
            OwnedComponent::Normal(seg) => {
                resolved.push(&seg);
                if let Ok(meta) = fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                {
                    symlink_hops += 1;
                    if symlink_hops > MAX_SYMLINK_DEPTH {
                        return None;
                    }
                    let link_target = fs::read_link(&resolved).ok()?;
                    _ = resolved.pop();
                    if link_target.is_absolute() {
                        resolved.clear();
                    }
                    for comp in link_target.components().rev() {
                        pending.push_front(OwnedComponent::from(comp));
                    }
                }
            }
        }
    }

    // Normalize on-disk casing for the longest existing prefix on case-insensitive filesystems.
    let mut existing = resolved.clone();
    let mut tail = Vec::new();
    while !existing.as_os_str().is_empty() {
        if let Ok(canon) = fs::canonicalize(&existing) {
            let mut out = canon;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return Some(out);
        }
        let Some(name) = existing.file_name().map(OsStr::to_os_string) else {
            break;
        };
        tail.push(name);
        if !existing.pop() {
            break;
        }
    }

    Some(resolved)
}

enum OwnedComponent {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

impl From<Component<'_>> for OwnedComponent {
    fn from(comp: Component<'_>) -> Self {
        match comp {
            Component::Prefix(p) => Self::Prefix(p.as_os_str().to_owned()),
            Component::RootDir => Self::RootDir,
            Component::CurDir => Self::CurDir,
            Component::ParentDir => Self::ParentDir,
            Component::Normal(seg) => Self::Normal(seg.to_owned()),
        }
    }
}

/// Expands a leading `~` or `~/` prefix against `home`, trimming extra leading slashes after `~/`.
///
/// Returns `None` when `path` starts with `~` or `~/` and `home` is `None`, empty, or relative.
/// Paths without a tilde prefix (including non-UTF-8 paths and `~user/...`) are returned unchanged.
pub fn expand_tilde(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let raw = path.to_str();
    if raw == Some("~") {
        return valid_home_dir(home).map(Path::to_path_buf);
    }
    if let Some(rest) = raw.and_then(|s| s.strip_prefix("~/")) {
        return valid_home_dir(home).map(|dir| dir.join(rest.trim_start_matches('/')));
    }
    Some(path.to_path_buf())
}

/// Strips a leading `home` directory prefix from `path`, returning the relative remainder.
///
/// Returns `None` if `home` is `None`, empty, relative, `/`, or not a component prefix of `path`.
#[must_use]
pub fn strip_home_prefix<'a>(path: &'a Path, home: Option<&Path>) -> Option<&'a Path> {
    let home_dir = valid_home_dir(home).filter(|dir| *dir != Path::new("/"))?;
    path.strip_prefix(home_dir).ok()
}

/// Replaces a leading `home` directory prefix on `path` with `~`.
///
/// Returns `path` unchanged if `home` is `None`, empty, relative, `/`, or not a component prefix
/// of `path`.
pub fn collapse_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    match strip_home_prefix(path, home) {
        Some(rel) if rel.as_os_str().is_empty() => PathBuf::from("~"),
        Some(rel) => Path::new("~").join(rel),
        None => path.to_path_buf(),
    }
}

fn valid_home_dir(home: Option<&Path>) -> Option<&Path> {
    home.filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
}

/// Returns `true` when `path` starts with `prefix`, comparing UTF-8 normal path components
/// case-insensitively and falling back to lossless `OsStr` equality for non-UTF-8 components.
#[must_use]
pub fn path_starts_with_case_insensitive(path: &Path, prefix: &Path) -> bool {
    let mut path_comps = path.components();
    for prefix_comp in prefix.components() {
        let Some(path_comp) = path_comps.next() else {
            return false;
        };
        if !component_eq_ignore_case(path_comp, prefix_comp) {
            return false;
        }
    }
    true
}

fn component_eq_ignore_case(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::Normal(lhs), Component::Normal(rhs)) => match (lhs.to_str(), rhs.to_str()) {
            (Some(l), Some(r)) => l.to_lowercase() == r.to_lowercase(),
            _ => lhs == rhs,
        },
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use indoc::indoc;
    use rustix::fs::{OFlags, fcntl_getfl};
    use tempfile::TempDir;

    use super::{
        acquire_private_lock, acquire_private_lock_until, atomic_create, atomic_write,
        atomic_write_private, atomic_write_with_mode_bits, canonicalize_best_effort,
        collapse_tilde, ensure_private_dir, ensure_private_parent_dir, expand_tilde,
        list_files_with_extension, lock_path_for, normalize_lexical_path,
        open_existing_private_lock_file, open_private_append, open_private_lock_file,
        open_regular_nofollow_nonblocking, open_regular_nonblocking,
        path_starts_with_case_insensitive, read_optional, set_private_file_mode,
    };

    #[test]
    fn ensure_private_dir_creates_0700_and_tightens_existing_0755() {
        let dir = TempDir::new().expect("tempdir");
        let created = dir.path().join("fresh").join("nested");

        ensure_private_dir(&created).expect("create private dir");
        assert_mode(&created, 0o777, 0o700);

        let loose = dir.path().join("loose");
        fs::create_dir(&loose).expect("create loose dir");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        ensure_private_dir(&loose).expect("tighten loose dir");
        assert_mode(&loose, 0o777, 0o700);
    }

    #[test]
    fn ensure_private_dir_preserves_sticky_dir() {
        let dir = TempDir::new().expect("tempdir");
        let sticky = dir.path().join("sticky-tmp");
        fs::create_dir(&sticky).expect("create sticky dir");
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).expect("chmod 1777");

        ensure_private_dir(&sticky).expect("sticky dir succeeds without chmod");
        assert_mode(&sticky, 0o1777, 0o1777);
    }

    #[test]
    fn ensure_private_dir_rejects_file() {
        let dir = TempDir::new().expect("tempdir");
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"data").expect("write blocker");

        let err = ensure_private_dir(&blocker).expect_err("file is not a dir");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    }

    #[test]
    fn ensure_private_parent_dir_handles_bare_filename() {
        ensure_private_parent_dir(Path::new("bare.txt")).expect("bare filename is a no-op");
    }

    #[test]
    fn set_private_file_mode_tightens_loose_file_and_keeps_0600() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("secret.log");
        fs::write(&target, "hello").expect("write file");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        set_private_file_mode(&target).expect("tighten to 0600");
        assert_mode(&target, 0o777, 0o600);

        set_private_file_mode(&target).expect("idempotent on 0600");
        assert_mode(&target, 0o777, 0o600);
    }

    #[test]
    fn atomic_create_rejects_an_existing_file_and_preserves_its_contents() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("notes");
        atomic_create(&target, b"first").expect("create file");

        let err = atomic_create(&target, b"second").expect_err("refuse overwrite");

        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).expect("read original"), b"first");
    }

    #[test]
    fn atomic_write_creates_parents_writes_and_overwrites() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("nested").join("config.toml");

        atomic_write(&target, "first").expect("initial atomic write");
        assert_eq!(fs::read_to_string(&target).expect("read first"), "first");

        atomic_write(&target, "second").expect("overwrite atomic write");
        assert_eq!(fs::read_to_string(&target).expect("read second"), "second");
    }

    #[test]
    fn atomic_write_preserves_existing_file_permissions() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("config.toml");
        let updated = indoc! {"
            [logging]
            enabled = true
        "};
        fs::write(&target, "").expect("write initial");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        atomic_write(&target, updated).expect("atomic overwrite");

        assert_mode(&target, 0o777, 0o755);
        assert_eq!(fs::read_to_string(&target).expect("read updated"), updated);
    }

    #[test]
    fn atomic_write_with_mode_bits_sets_masked_permissions_before_rename() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("restored.sh");
        fs::write(&target, "old").expect("write initial");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        atomic_write_with_mode_bits(&target, "new", 0o4750).expect("atomic write with mode");

        assert_mode(&target, 0o7777, 0o750);
        assert_eq!(fs::read_to_string(&target).expect("read"), "new");
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_when_target_is_directory() {
        let dir = TempDir::new().expect("tempdir");
        let target_dir = dir.path().join("occupied");
        fs::create_dir_all(&target_dir).expect("create target dir");

        let _err = atomic_write(&target_dir, "payload").expect_err("rename over dir must fail");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name() != "occupied")
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn atomic_write_private_creates_0700_parent_and_0600_file() {
        let dir = TempDir::new().expect("tempdir");
        let nested = dir.path().join("new-parent").join("secret.txt");

        atomic_write_private(&nested, "payload").expect("write in new parent");

        assert_mode(&dir.path().join("new-parent"), 0o777, 0o700);
        assert_mode(&nested, 0o777, 0o600);
    }

    #[test]
    fn atomic_write_private_tightens_existing_file_to_0600() {
        let dir = TempDir::new().expect("tempdir");
        let existing = dir.path().join("existing.txt");
        fs::write(&existing, "old").expect("write initial");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        atomic_write_private(&existing, "new").expect("atomic private overwrite");

        assert_mode(&existing, 0o777, 0o600);
        assert_eq!(fs::read_to_string(&existing).expect("read"), "new");
    }

    #[test]
    fn atomic_write_private_preserves_sticky_parent() {
        let dir = TempDir::new().expect("tempdir");
        let sticky = dir.path().join("sticky");
        fs::create_dir(&sticky).expect("create sticky dir");
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).expect("chmod 1777");

        let exported = sticky.join("export.md");
        atomic_write_private(&exported, "secret").expect("write in sticky dir");

        assert_mode(&exported, 0o777, 0o600);
        assert_mode(&sticky, 0o1777, 0o1777);
    }

    #[test]
    fn open_private_lock_file_creates_tightens_and_rejects_symlinks_dirs_and_fifo() {
        let dir = TempDir::new().expect("tempdir");

        let fresh = dir.path().join("fresh.lock");
        let _file = open_private_lock_file(&fresh).expect("create fresh lock file");
        assert_mode(&fresh, 0o777, 0o600);

        let loose = dir.path().join("loose.lock");
        fs::write(&loose, b"existing").expect("write loose file");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let _file = open_private_lock_file(&loose).expect("open and tighten loose lock file");
        assert_mode(&loose, 0o777, 0o600);

        let target = dir.path().join("target.txt");
        fs::write(&target, b"untouched").expect("write target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod target");
        let symlink_path = dir.path().join("link.lock");
        symlink(&target, &symlink_path).expect("create symlink");
        assert!(
            open_private_lock_file(&symlink_path).is_err(),
            "symlink lock path must be rejected via O_NOFOLLOW"
        );
        assert_mode(&target, 0o777, 0o644);
        assert_eq!(fs::read(&target).expect("read target"), b"untouched");

        assert!(
            open_private_lock_file(dir.path()).is_err(),
            "directory lock path must be rejected"
        );

        let fifo = dir.path().join("pipe.lock");
        mkfifo(&fifo);
        let err = open_private_lock_file(&fifo).expect_err("FIFO lock path must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn open_existing_private_lock_file_opens_tightens_and_rejects_missing_symlinks_dirs_and_fifo() {
        let dir = TempDir::new().expect("tempdir");

        let missing = dir.path().join("missing.lock");
        let missing_err = open_existing_private_lock_file(&missing)
            .expect_err("missing lock file must not be created");
        assert_eq!(missing_err.kind(), ErrorKind::NotFound);
        assert!(!missing.exists());

        let loose = dir.path().join("existing.lock");
        fs::write(&loose, b"existing").expect("write existing file");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let _file =
            open_existing_private_lock_file(&loose).expect("open and tighten existing lock file");
        assert_mode(&loose, 0o777, 0o600);

        let target = dir.path().join("target.txt");
        fs::write(&target, b"untouched").expect("write target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod target");
        let symlink_path = dir.path().join("link.lock");
        symlink(&target, &symlink_path).expect("create symlink");
        assert!(
            open_existing_private_lock_file(&symlink_path).is_err(),
            "symlink lock path must be rejected via O_NOFOLLOW"
        );
        assert_mode(&target, 0o777, 0o644);

        assert!(
            open_existing_private_lock_file(dir.path()).is_err(),
            "directory lock path must be rejected"
        );

        let fifo = dir.path().join("pipe.lock");
        mkfifo(&fifo);
        let err =
            open_existing_private_lock_file(&fifo).expect_err("FIFO lock path must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn acquire_private_lock_waits_times_out_sets_0600_and_rejects_symlinks() {
        let dir = TempDir::new().expect("tempdir");
        let data_path = dir.path().join("state.json");
        let lock_path = lock_path_for(&data_path);
        assert_eq!(lock_path, dir.path().join("state.json.lock"));

        let held = acquire_private_lock(&lock_path, Duration::from_millis(50))
            .expect("initial lock acquisition");
        assert_mode(&lock_path, 0o777, 0o600);

        let err = acquire_private_lock(&lock_path, Duration::from_millis(30))
            .expect_err("contended lock must time out");
        assert_eq!(err.kind(), ErrorKind::TimedOut);

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(held);
        });
        let acquired = acquire_private_lock(&lock_path, Duration::from_secs(2))
            .expect("lock acquisition succeeds once holder drops");
        releaser.join().expect("join releaser");
        drop(acquired);

        let target = dir.path().join("target.lock");
        fs::write(&target, b"").expect("write target");
        let link = dir.path().join("symlink.lock");
        symlink(&target, &link).expect("create symlink");
        assert!(acquire_private_lock(&link, Duration::from_millis(50)).is_err());
    }

    #[test]
    fn acquire_private_lock_until_honors_cancellation() {
        let dir = TempDir::new().expect("tempdir");
        let untouched = dir.path().join("pre-cancelled.lock");

        let err = acquire_private_lock_until(&untouched, Duration::from_secs(5), || true)
            .expect_err("pre-cancelled acquisition must fail");

        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(
            !untouched.exists(),
            "pre-cancelled lock must not create the lock file"
        );

        let lock_path = dir.path().join("contended.lock");
        let _held = acquire_private_lock(&lock_path, Duration::from_millis(50))
            .expect("initial lock acquisition");
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancelled);
        let trigger_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_trigger.store(true, Ordering::Release);
        });

        let start = Instant::now();
        let err = acquire_private_lock_until(&lock_path, Duration::from_secs(5), || {
            cancelled.load(Ordering::Acquire)
        })
        .expect_err("cancelled lock wait must fail");
        let elapsed = start.elapsed();

        trigger_thread.join().expect("join trigger thread");
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation should exit well before timeout, elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn open_private_append_creates_appends_tightens_and_rejects_symlinks_dirs_and_fifo() {
        let dir = TempDir::new().expect("tempdir");

        let nested = dir.path().join("state").join("daemon.log");
        let mut file = open_private_append(&nested).expect("create nested private log");
        assert!(
            !fcntl_getfl(&file)
                .expect("read open file flags")
                .contains(OFlags::NONBLOCK),
            "O_NONBLOCK should be cleared after confirming regular file"
        );
        writeln!(file, "first").expect("write first");
        drop(file);
        assert_mode(&dir.path().join("state"), 0o777, 0o700);
        assert_mode(&nested, 0o777, 0o600);

        fs::set_permissions(&nested, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let mut file = open_private_append(&nested).expect("reopen and tighten");
        writeln!(file, "second").expect("write second");
        drop(file);
        assert_mode(&nested, 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&nested).expect("read appended"),
            "first\nsecond\n"
        );

        let target = dir.path().join("target.log");
        fs::write(&target, "untouched").expect("write target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("chmod target");
        let link = dir.path().join("link.log");
        symlink(&target, &link).expect("create symlink");
        assert!(open_private_append(&link).is_err());
        assert_mode(&target, 0o777, 0o644);
        assert_eq!(
            fs::read_to_string(&target).expect("read target"),
            "untouched"
        );

        assert!(open_private_append(dir.path()).is_err());

        let fifo = dir.path().join("pipe.log");
        mkfifo(&fifo);
        let fifo_err = open_private_append(&fifo)
            .expect_err("readerless FIFO must be rejected without blocking");
        assert_eq!(fifo_err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn open_regular_nofollow_nonblocking_opens_regular_and_rejects_symlinks_dirs_and_fifo() {
        let dir = TempDir::new().expect("tempdir");

        let regular = dir.path().join("sample.txt");
        fs::write(&regular, "hello").expect("write regular");
        let mut file = open_regular_nofollow_nonblocking(&regular).expect("open regular");
        let mut buf = String::new();
        file.read_to_string(&mut buf).expect("read regular");
        assert_eq!(buf, "hello");

        let link = dir.path().join("link.txt");
        symlink(&regular, &link).expect("create symlink");
        let symlink_err = open_regular_nofollow_nonblocking(&link)
            .expect_err("symlink must be rejected via O_NOFOLLOW");
        assert_eq!(symlink_err.kind(), ErrorKind::InvalidInput);
        assert!(
            symlink_err.to_string().contains("symlink"),
            "unexpected symlink error message: {symlink_err}"
        );

        let dir_err =
            open_regular_nofollow_nonblocking(dir.path()).expect_err("directory must be rejected");
        assert_eq!(dir_err.kind(), ErrorKind::InvalidInput);

        let fifo = dir.path().join("pipe.fifo");
        mkfifo(&fifo);
        let fifo_err = open_regular_nofollow_nonblocking(&fifo)
            .expect_err("FIFO must be rejected without blocking");
        assert_eq!(fifo_err.kind(), ErrorKind::InvalidInput);

        let missing_err = open_regular_nofollow_nonblocking(&dir.path().join("missing.txt"))
            .expect_err("missing path must fail");
        assert_eq!(missing_err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn open_regular_nonblocking_handles_regular_file_dir_and_fifo() {
        let dir = TempDir::new().expect("tempdir");

        let regular = dir.path().join("sample.txt");
        fs::write(&regular, "hello").expect("write regular");
        let mut file = open_regular_nonblocking(&regular)
            .expect("open regular")
            .expect("regular file returns Some");
        let mut buf = String::new();
        file.read_to_string(&mut buf).expect("read regular");
        assert_eq!(buf, "hello");

        assert!(
            open_regular_nonblocking(dir.path())
                .expect("open dir")
                .is_none()
        );

        let fifo = dir.path().join("pipe.fifo");
        mkfifo(&fifo);

        assert!(
            open_regular_nonblocking(&fifo)
                .expect("open fifo nonblocking")
                .is_none()
        );
    }

    #[test]
    fn read_optional_returns_some_none_and_propagates_other_errors() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("hello.txt");
        fs::write(&file, "hello").expect("write file");

        assert_eq!(
            read_optional(&file).expect("read existing"),
            Some("hello".to_owned())
        );
        assert_eq!(
            read_optional(&dir.path().join("missing.txt")).expect("read missing"),
            None
        );
        assert!(read_optional(dir.path()).is_err());
    }

    #[test]
    fn list_files_with_extension_filters_case_insensitively_sorts_and_ignores_missing_dir() {
        let dir = TempDir::new().expect("tempdir");

        assert_eq!(
            list_files_with_extension(&dir.path().join("missing"), "md")
                .expect("missing dir returns empty"),
            Vec::<PathBuf>::new()
        );

        fs::write(dir.path().join("b.md"), "b").expect("write b.md");
        fs::write(dir.path().join("a.MD"), "a").expect("write a.MD");
        fs::write(dir.path().join("ignore.txt"), "txt").expect("write ignore.txt");
        fs::create_dir(dir.path().join("nested.md")).expect("create dir named nested.md");

        let files = list_files_with_extension(dir.path(), "md").expect("list md files");
        assert_eq!(
            files,
            vec![dir.path().join("a.MD"), dir.path().join("b.md")]
        );
    }

    #[test]
    fn normalize_lexical_path_handles_root_clamping_and_relative_parents() {
        let cases = [
            ("/../etc/hosts", "/etc/hosts"),
            ("/a/b/../c/./d", "/a/c/d"),
            ("../../a.txt", "../../a.txt"),
            ("./x/../y/z.rs", "y/z.rs"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                normalize_lexical_path(Path::new(input)),
                PathBuf::from(expected),
                "input: {input}"
            );
        }
    }

    #[test]
    fn canonicalize_best_effort_resolves_symlink_before_parent_dir_and_handles_missing_tails() {
        let dir = TempDir::new().expect("tempdir");
        let canonical_root = fs::canonicalize(dir.path()).expect("canonical root");
        let real_parent = dir.path().join("real_parent");
        let real_target = real_parent.join("target");
        let real_sibling = real_parent.join("sibling");
        let link = dir.path().join("link");
        let nested_holder = dir.path().join("nested");
        let rel_link = nested_holder.join("rel_link");
        let broken_link = dir.path().join("broken_link");
        fs::create_dir_all(&real_target).expect("create real_target");
        fs::create_dir_all(&real_sibling).expect("create real_sibling");
        fs::create_dir_all(&nested_holder).expect("create nested holder");
        symlink(&real_target, &link).expect("create symlink");
        symlink("../real_parent/target", &rel_link).expect("create relative symlink");
        symlink(dir.path().join("missing_target"), &broken_link).expect("create broken symlink");

        let resolved_existing =
            canonicalize_best_effort(&link.join("../sibling")).expect("resolve existing sibling");
        let resolved_missing = canonicalize_best_effort(&link.join("../missing_sibling/file.txt"))
            .expect("resolve missing sibling");
        let resolved_rel_symlink =
            canonicalize_best_effort(&rel_link.join("../sibling")).expect("resolve rel symlink");
        let resolved_broken_direct =
            canonicalize_best_effort(&broken_link).expect("resolve broken symlink");
        let resolved_broken_tail = canonicalize_best_effort(&broken_link.join("child/file.txt"))
            .expect("resolve broken symlink tail");
        let rel_probe = Path::new("nonexistent_ox_rel_probe");
        let cwd = std::env::current_dir().expect("current_dir");

        assert_eq!(
            resolved_existing,
            canonical_root.join("real_parent/sibling")
        );
        assert_eq!(
            resolved_missing,
            canonical_root.join("real_parent/missing_sibling/file.txt")
        );
        assert_eq!(
            resolved_rel_symlink,
            canonical_root.join("real_parent/sibling")
        );
        assert_eq!(
            resolved_broken_direct,
            canonical_root.join("missing_target")
        );
        assert_eq!(
            resolved_broken_tail,
            canonical_root.join("missing_target/child/file.txt")
        );
        let resolved_rel = canonicalize_best_effort(rel_probe);
        assert!(resolved_rel.is_some());
        assert_eq!(resolved_rel, canonicalize_best_effort(&cwd.join(rel_probe)));

        assert_eq!(
            canonicalize_best_effort(Path::new("/../nonexistent_ox_test_foo")),
            Some(PathBuf::from("/nonexistent_ox_test_foo"))
        );
        assert_eq!(
            canonicalize_best_effort(Path::new("/a/../../nonexistent_ox_test_b")),
            Some(PathBuf::from("/nonexistent_ox_test_b"))
        );

        let loop_a = dir.path().join("loop_a");
        let loop_b = dir.path().join("loop_b");
        symlink(&loop_b, &loop_a).expect("create loop_a");
        symlink(&loop_a, &loop_b).expect("create loop_b");

        assert_eq!(canonicalize_best_effort(&loop_a), None);
    }

    #[test]
    fn expand_tilde_handles_home_repeated_slashes_missing_home_and_literal_paths() {
        let home = Path::new("/home/u");
        let cases = [
            ("bare tilde", "~", Some(home), Some("/home/u")),
            ("tilde subpath", "~/.ssh", Some(home), Some("/home/u/.ssh")),
            (
                "tilde with extra slashes",
                "~///notes",
                Some(home),
                Some("/home/u/notes"),
            ),
            (
                "tilde with trailing slash",
                "~/",
                Some(home),
                Some("/home/u"),
            ),
            ("tilde without home", "~", None, None),
            ("tilde subpath without home", "~/.ssh", None, None),
            ("tilde with empty home", "~/.ssh", Some(Path::new("")), None),
            (
                "tilde with relative home",
                "~/.ssh",
                Some(Path::new("relative/home")),
                None,
            ),
            (
                "other user tilde unchanged",
                "~other/dir",
                Some(home),
                Some("~other/dir"),
            ),
            (
                "absolute path unchanged",
                "/var/tmp",
                None,
                Some("/var/tmp"),
            ),
            (
                "relative path unchanged",
                "src/lib.rs",
                None,
                Some("src/lib.rs"),
            ),
        ];

        for (label, input, home_opt, expected) in cases {
            let actual = expand_tilde(Path::new(input), home_opt);
            let expected = expected.map(PathBuf::from);
            assert_eq!(actual, expected, "case `{label}`");
        }
    }

    #[test]
    fn collapse_tilde_replaces_home_prefix_and_leaves_unrelated_paths_unchanged() {
        let home = Path::new("/home/u");
        let empty = Path::new("");
        let cases = [
            ("exact home", "/home/u", Some(home), "~"),
            (
                "nested path",
                "/home/u/.local/share/app",
                Some(home),
                "~/.local/share/app",
            ),
            (
                "shared string prefix different user",
                "/home/user2/notes",
                Some(home),
                "/home/user2/notes",
            ),
            ("outside home", "/var/tmp", Some(home), "/var/tmp"),
            ("missing home", "/home/u/notes", None, "/home/u/notes"),
            ("empty home", "/home/u/notes", Some(empty), "/home/u/notes"),
            (
                "relative home ignored",
                "relative/home/notes",
                Some(Path::new("relative/home")),
                "relative/home/notes",
            ),
            (
                "root home ignored",
                "/tmp/work",
                Some(Path::new("/")),
                "/tmp/work",
            ),
        ];

        for (label, input, home_opt, expected) in cases {
            let actual = collapse_tilde(Path::new(input), home_opt);
            assert_eq!(actual, PathBuf::from(expected), "case `{label}`");
        }
    }

    #[test]
    fn path_starts_with_case_insensitive_matches_utf8_and_preserves_non_utf8_bytes() {
        let cases = [
            ("exact match", "/work/.git/hooks", "/work/.git/hooks", true),
            (
                "mixed case",
                "/Work/.GIT/Hooks/pre",
                "/work/.git/hooks",
                true,
            ),
            (
                "component boundary",
                "/work/.gitignore",
                "/work/.git",
                false,
            ),
            ("shorter path", "/work", "/work/.git", false),
            ("relative vs absolute", "work/.git", "/work/.git", false),
        ];

        for (label, path, prefix, expected) in cases {
            assert_eq!(
                path_starts_with_case_insensitive(Path::new(path), Path::new(prefix)),
                expected,
                "case `{label}`"
            );
        }

        let non_utf8_a = Path::new(OsStr::from_bytes(b"/work/\xff/file"));
        let non_utf8_b = Path::new(OsStr::from_bytes(b"/work/\xfe/file"));
        let non_utf8_prefix = Path::new(OsStr::from_bytes(b"/WORK/\xff"));
        assert!(path_starts_with_case_insensitive(
            non_utf8_a,
            non_utf8_prefix
        ));
        assert!(!path_starts_with_case_insensitive(
            non_utf8_b,
            non_utf8_prefix
        ));
    }

    fn assert_mode(path: &Path, mask: u32, expected: u32) {
        let actual = fs::metadata(path).expect("metadata").permissions().mode() & mask;
        let path_display = path.display();
        assert_eq!(actual, expected, "unexpected mode for {path_display}");
    }

    fn mkfifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }
}
