//! Atomic file writing helper preserving existing permissions.

use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::{ToolContext, ToolError};

/// Writes `contents` to `path` atomically via a temporary file in the same directory and rename.
pub fn atomic_write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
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
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Validates that `path` is non-empty and resolves it against `ctx.cwd`.
pub(crate) fn resolve_non_empty_path(ctx: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    if path.trim().is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".into()));
    }
    Ok(ctx.resolve_path(path))
}

/// Atomically writes `content` to `write_path` on a blocking thread and records the updated
/// metadata stamp for `tracked_path` in `ctx.file_tracker`.
pub(crate) async fn commit_tracked_write(
    ctx: &ToolContext,
    tracked_path: &Path,
    write_path: PathBuf,
    content: String,
) -> Result<(), ToolError> {
    tokio::task::spawn_blocking(move || atomic_write(&write_path, content))
        .await
        .map_err(|err| ToolError::Io(io::Error::other(err)))??;
    ctx.file_tracker.record_read(tracked_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::atomic_write;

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

        _ = atomic_write(&target_dir, "payload").expect_err("rename over dir must fail");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name() != "occupied")
            .collect();
        assert!(leftovers.is_empty());
    }
}
