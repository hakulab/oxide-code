//! Shared filesystem helpers for directory creation, atomic writes, and optional reads.

use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::Path;

use tempfile::NamedTempFile;

/// Creates missing parent directories for `path`.
pub(crate) fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Writes `contents` to `path` atomically via a temporary file in the same directory and rename.
pub(crate) fn atomic_write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent)?;
            parent
        }
        _ => Path::new("."),
    };
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(contents.as_ref())?;
    temp.flush()?;
    match fs::metadata(path) {
        Ok(meta) => temp.as_file().set_permissions(meta.permissions())?,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Reads `path` as UTF-8 text, returning `Ok(None)` when the file does not exist.
pub(crate) fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::{atomic_write, ensure_parent_dir, read_optional};

    #[test]
    fn ensure_parent_dir_creates_nested_parents_and_handles_bare_filename() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("a").join("b").join("file.txt");

        ensure_parent_dir(&target).expect("create nested parent dirs");
        assert!(dir.path().join("a").join("b").is_dir());

        ensure_parent_dir(Path::new("bare.txt")).expect("bare filename is a no-op");
    }

    #[test]
    fn ensure_parent_dir_errors_when_parent_is_a_file() {
        let dir = TempDir::new().expect("tempdir");
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"data").expect("write blocker");

        let err = ensure_parent_dir(&blocker.join("child.txt")).expect_err("parent is a file");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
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
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("script.sh");
        fs::write(&target, "#!/bin/sh\necho old\n").expect("write initial");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        atomic_write(&target, "#!/bin/sh\necho new\n").expect("atomic overwrite");

        let mode = fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(
            fs::read_to_string(&target).expect("read updated"),
            "#!/bin/sh\necho new\n"
        );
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
}
