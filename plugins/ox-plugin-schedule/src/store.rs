//! Atomic `0600` JSON persistence for scheduled timers and cron jobs.

use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use ox_sys::fs::{
    atomic_write_private, ensure_private_parent_dir, open_private_lock_file,
    open_regular_nofollow_nonblocking,
};
use ox_sys::xdg;
use serde::{Deserialize, Serialize};

/// Current on-disk JSON schema version.
pub(crate) const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Environment variable overriding the default schedule store path.
pub(crate) const ENV_SCHEDULE_STORE: &str = "OX_SCHEDULE_STORE";

const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Schedule trigger specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Trigger {
    /// Fires once at the specified Unix epoch millisecond timestamp.
    OneShot { fire_at_ms: i64 },
    /// Fires repeatedly every `every_secs` seconds.
    Interval { every_secs: u64 },
    /// Fires according to a 5-field cron expression evaluated in an optional IANA timezone
    /// (`None` uses the local system timezone).
    Cron {
        expr: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
}

/// Persisted schedule record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Schedule {
    /// Stable unique schedule identifier (such as `schedule-1`).
    pub(crate) id: String,
    /// Optional target session identifier for prompt delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    /// Optional working directory recorded when the schedule was created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cwd: Option<PathBuf>,
    /// Optional workspace scope recorded by the creating host so concurrent workspaces do not
    /// fire each other's schedules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<String>,
    /// Prompt text enqueued when the schedule fires.
    pub(crate) prompt: String,
    /// Trigger timing definition.
    pub(crate) trigger: Trigger,
    /// Whether this schedule is currently active.
    pub(crate) enabled: bool,
    /// Next scheduled fire timestamp in Unix epoch milliseconds, if active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_fire_at_ms: Option<i64>,
    /// Most recent fire timestamp in Unix epoch milliseconds, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_fired_at_ms: Option<i64>,
    /// Total number of times this schedule has fired.
    pub(crate) fire_count: u64,
    /// Creation timestamp in Unix epoch milliseconds.
    pub(crate) created_at_ms: i64,
}

/// Root JSON document stored at `schedules.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScheduleFile {
    /// Schema version (`1`).
    pub(crate) schema_version: u32,
    /// Persisted schedules in creation order.
    #[serde(default)]
    pub(crate) schedules: Vec<Schedule>,
}

impl Default for ScheduleFile {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            schedules: Vec::new(),
        }
    }
}

/// Resolves the schedule store path in precedence order:
/// 1. explicit `config_path`
/// 2. `OX_SCHEDULE_STORE` environment variable
/// 3. `$XDG_STATE_HOME/ox/schedules.json`
pub(crate) fn resolve_store_path(config_path: Option<&Path>) -> Result<PathBuf> {
    xdg::resolve_state_path(config_path, Some(ENV_SCHEDULE_STORE), "schedules.json")
        .context("could not resolve schedule store path: neither XDG_STATE_HOME nor HOME is set")
}

/// Acquires an exclusive cross-process lock on the sibling `<store_path>.lock` file, waiting up
/// to [`LOCK_TIMEOUT`] before failing.
pub(crate) fn acquire_store_lock(store_path: &Path) -> Result<File> {
    ensure_private_parent_dir(store_path)
        .with_context(|| format!("failed to prepare directory for `{}`", store_path.display()))?;
    let lock_path = lock_path_for(store_path);
    let file = open_private_lock_file(&lock_path)
        .with_context(|| format!("failed to open schedule lock `{}`", lock_path.display()))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for schedule store lock `{}`",
                        lock_path.display()
                    );
                }
                std::thread::sleep(LOCK_POLL_INTERVAL);
            }
            Err(TryLockError::Error(err)) => {
                return Err(err).with_context(|| {
                    format!("failed to lock schedule store `{}`", lock_path.display())
                });
            }
        }
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Loads `ScheduleFile` from `path`, rejecting symlinks and non-regular files, and returning an
/// empty schema-v1 document if the file does not exist.
pub(crate) fn load_store(path: &Path) -> Result<ScheduleFile> {
    let mut file = match open_regular_nofollow_nonblocking(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ScheduleFile::default()),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to open schedule store `{}`", path.display()));
        }
    };

    let mut raw = String::new();
    _ = file
        .read_to_string(&mut raw)
        .with_context(|| format!("failed to read schedule store `{}`", path.display()))?;

    if raw.trim().is_empty() {
        return Ok(ScheduleFile::default());
    }

    let parsed: ScheduleFile = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse schedule store `{}`", path.display()))?;
    if parsed.schema_version != CURRENT_SCHEMA_VERSION {
        let version = parsed.schema_version;
        let display_path = path.display();
        bail!(
            "unsupported schedule store schema_version {version} in `{display_path}` (expected {CURRENT_SCHEMA_VERSION})"
        );
    }
    Ok(parsed)
}

/// Persists `file` atomically with `0o600` permissions, ensuring the parent directory is private
/// (`0o700`) when owned by the user and non-sticky.
pub(crate) fn save_store(path: &Path, file: &ScheduleFile) -> Result<()> {
    ensure_private_parent_dir(path)
        .with_context(|| format!("failed to prepare directory for `{}`", path.display()))?;
    let mut bytes =
        serde_json::to_vec_pretty(file).context("failed to serialize schedule store")?;
    bytes.push(b'\n');
    atomic_write_private(path, &bytes).with_context(|| {
        format!(
            "failed to atomically write schedule store `{}`",
            path.display()
        )
    })
}

/// Generates the next unique `schedule-<n>` identifier that does not collide with any existing
/// schedule in `schedules`.
pub(crate) fn next_schedule_id(schedules: &[Schedule]) -> String {
    let max_num = schedules
        .iter()
        .filter_map(|schedule| schedule.id.strip_prefix("schedule-"))
        .filter_map(|suffix| suffix.parse::<u64>().ok())
        .max()
        .unwrap_or(0);

    if let Some(next) = max_num.checked_add(1) {
        return format!("schedule-{next}");
    }

    for candidate in 1..=u64::MAX {
        let id = format!("schedule-{candidate}");
        if !schedules.iter().any(|schedule| schedule.id == id) {
            return id;
        }
    }

    unreachable!("in-memory schedule vector cannot contain u64::MAX entries")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::{
        CURRENT_SCHEMA_VERSION, Schedule, ScheduleFile, Trigger, load_store, next_schedule_id,
        save_store,
    };

    #[test]
    fn missing_and_empty_store_load_as_default() {
        let dir = TempDir::new().expect("tempdir");
        let missing = dir.path().join("schedules.json");
        assert_eq!(
            load_store(&missing).expect("missing"),
            ScheduleFile::default()
        );

        let empty = dir.path().join("empty.json");
        fs::write(&empty, "   \n").expect("write empty");
        assert_eq!(load_store(&empty).expect("empty"), ScheduleFile::default());
    }

    #[test]
    fn save_and_reload_round_trip_with_0600_permissions() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("state").join("schedules.json");

        let file = ScheduleFile {
            schema_version: CURRENT_SCHEMA_VERSION,
            schedules: vec![
                Schedule {
                    id: "schedule-1".into(),
                    session_id: Some("session-a".into()),
                    cwd: Some(PathBuf::from("/workspace")),
                    workspace: Some("/workspace".into()),
                    prompt: "Check CI".into(),
                    trigger: Trigger::OneShot {
                        fire_at_ms: 1_800_000_000_000,
                    },
                    enabled: true,
                    next_fire_at_ms: Some(1_800_000_000_000),
                    last_fired_at_ms: None,
                    fire_count: 0,
                    created_at_ms: 1_799_999_000_000,
                },
                Schedule {
                    id: "schedule-2".into(),
                    session_id: None,
                    cwd: None,
                    workspace: None,
                    prompt: "Daily digest".into(),
                    trigger: Trigger::Cron {
                        expr: "0 9 * * 1-5".into(),
                        tz: Some("UTC".into()),
                    },
                    enabled: true,
                    next_fire_at_ms: Some(1_800_010_000_000),
                    last_fired_at_ms: Some(1_799_920_000_000),
                    fire_count: 3,
                    created_at_ms: 1_799_000_000_000,
                },
            ],
        };

        save_store(&store_path, &file).expect("save store");

        let parent_mode = fs::metadata(store_path.parent().expect("parent"))
            .expect("parent metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700);

        let file_mode = fs::metadata(&store_path)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let reloaded = load_store(&store_path).expect("reload store");
        assert_eq!(reloaded, file);
        assert_eq!(next_schedule_id(&reloaded.schedules), "schedule-3");
    }

    #[test]
    fn corrupt_json_symlink_and_unknown_schema_version_return_errors() {
        let dir = TempDir::new().expect("tempdir");

        let corrupt = dir.path().join("corrupt.json");
        fs::write(&corrupt, "{ not valid json").expect("write corrupt");
        let err = load_store(&corrupt).expect_err("corrupt JSON must fail");
        assert!(err.to_string().contains("failed to parse schedule store"));

        let wrong_version = dir.path().join("v99.json");
        fs::write(&wrong_version, r#"{"schema_version":99,"schedules":[]}"#)
            .expect("write wrong version");
        let err = load_store(&wrong_version).expect_err("unknown schema version must fail");
        assert!(
            err.to_string()
                .contains("unsupported schedule store schema_version 99")
        );

        let target = dir.path().join("target.json");
        fs::write(&target, r#"{"schema_version":1,"schedules":[]}"#).expect("write target");
        let link = dir.path().join("link.json");
        symlink(&target, &link).expect("create symlink");
        let err = load_store(&link).expect_err("symlink store must be rejected");
        assert!(err.to_string().contains("failed to open schedule store"));
    }

    #[test]
    fn next_schedule_id_avoids_u64_max_collision() {
        let existing = vec![Schedule {
            id: format!("schedule-{}", u64::MAX),
            session_id: None,
            cwd: None,
            workspace: None,
            prompt: "max".into(),
            trigger: Trigger::Interval { every_secs: 60 },
            enabled: true,
            next_fire_at_ms: None,
            last_fired_at_ms: None,
            fire_count: 0,
            created_at_ms: 0,
        }];
        assert_eq!(next_schedule_id(&existing), "schedule-1");
    }
}
