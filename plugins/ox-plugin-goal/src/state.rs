//! Atomic `0600` per-session goal state persistence under `$XDG_STATE_HOME/ox/goals/`.

use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use ox_sys::fs::{atomic_write_private, open_regular_nofollow_nonblocking};
use ox_sys::xdg;
use serde::{Deserialize, Serialize};

use crate::config::GoalConfig;

const MAX_SESSION_ID_LEN: usize = 128;
const MAX_PROGRESS_NOTES: usize = 50;

/// Lifecycle state of a session goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    /// Goal loop is actively evaluating on `Stop`.
    Active,
    /// Goal loop is paused and will not evaluate on `Stop` until resumed.
    Paused,
    /// Goal objective has been satisfied.
    Completed,
    /// Goal loop hit a blocker or budget cap and stopped.
    Blocked,
    /// Goal objective was judged impossible and stopped.
    Impossible,
}

impl GoalStatus {
    /// Returns `true` when the goal is currently active.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    /// Returns `true` when the goal has reached a terminal state.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Blocked | Self::Impossible)
    }

    /// Returns the lowercase canonical label for this status.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Impossible => "impossible",
        }
    }
}

impl fmt::Display for GoalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional per-goal budget overrides supplied via `/goal` flags.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GoalBudgetOverrides {
    /// Optional round limit override (`--max-rounds`).
    pub max_rounds: Option<u32>,
    /// Optional wall-clock duration override in seconds (`--max-hours`).
    pub max_duration_secs: Option<u64>,
    /// Optional cumulative cost cap override in USD (`--max-cost`).
    pub max_cost_usd: Option<f64>,
}

/// Side effect produced by mutating a session goal so the server can update notices and standing
/// hook state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalLifecycleEffect {
    /// No active-goal state change.
    None,
    /// Session goal is now active.
    Activated {
        /// Session identifier.
        session_id: String,
        /// Goal start timestamp in epoch milliseconds.
        started_at_ms: i64,
        /// Rounds started so far.
        rounds_started: u32,
        /// Configured round budget, if capped.
        max_rounds: Option<u32>,
    },
    /// Session goal is no longer active.
    Deactivated {
        /// Session identifier.
        session_id: String,
    },
}

/// Persisted per-session goal loop state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalState {
    /// Natural-language objective for the goal loop.
    pub objective: String,
    /// Current lifecycle status.
    pub status: GoalStatus,
    /// Unix epoch millisecond timestamp when the goal started.
    pub started_at_ms: i64,
    /// Unix epoch millisecond timestamp when the goal reached a terminal state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// Number of continuation rounds started so far.
    #[serde(default)]
    pub rounds_started: u32,
    /// Optional maximum verification / continuation rounds permitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    /// Optional maximum wall-clock duration in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
    /// Optional maximum cumulative session cost in USD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Cumulative session spend observed via `TurnEnd` hooks in USD.
    #[serde(default)]
    pub cumulative_cost_usd: f64,
    /// Count of consecutive verifier failures (drives exponential backoff).
    #[serde(default)]
    pub consecutive_errors: u32,
    /// Chronological progress notes recorded via `goal_update` or `goal_report`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_notes: Vec<String>,
    /// Most recent verifier or tool status explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verdict_reason: Option<String>,
}

impl GoalState {
    /// Constructs a new [`GoalStatus::Active`] goal from `objective`, `config`, and optional
    /// per-goal budget overrides.
    pub fn new(
        objective: String,
        config: &GoalConfig,
        overrides: GoalBudgetOverrides,
        started_at_ms: i64,
    ) -> Self {
        Self {
            objective,
            status: GoalStatus::Active,
            started_at_ms,
            ended_at_ms: None,
            rounds_started: 0,
            max_rounds: overrides.max_rounds.or(config.max_rounds),
            max_duration_secs: overrides.max_duration_secs.or(config.max_duration_secs),
            max_cost_usd: overrides.max_cost_usd.or(config.max_cost_usd),
            cumulative_cost_usd: 0.0,
            consecutive_errors: 0,
            progress_notes: Vec::new(),
            last_verdict_reason: None,
        }
    }

    /// Transitions the goal to a terminal `status`, freezing elapsed time at `now_ms`.
    pub(crate) fn mark_terminal(
        &mut self,
        status: GoalStatus,
        reason: String,
        note: String,
        now_ms: i64,
    ) {
        debug_assert!(
            status.is_terminal(),
            "mark_terminal requires a terminal GoalStatus, got {status}"
        );
        self.status = status;
        self.ended_at_ms = Some(now_ms);
        self.last_verdict_reason = Some(reason);
        self.push_note(note);
    }

    /// Returns elapsed whole seconds since [`Self::started_at_ms`], frozen at
    /// [`Self::ended_at_ms`] once the goal terminates.
    pub fn elapsed_secs(&self, now_ms: i64) -> u64 {
        let end_ms = self
            .ended_at_ms
            .filter(|_| self.status.is_terminal())
            .unwrap_or(now_ms);
        let delta_ms = end_ms.saturating_sub(self.started_at_ms).max(0);
        u64::try_from(delta_ms / 1_000).unwrap_or(0)
    }

    /// Computes the verifier delay in seconds, applying exponential backoff on consecutive errors.
    ///
    /// Returns `0` when `max_backoff_secs == 0`.
    pub fn verifier_delay_secs(&self, cooldown_secs: u64, max_backoff_secs: u64) -> u64 {
        if max_backoff_secs == 0 {
            return 0;
        }
        if self.consecutive_errors == 0 {
            return cooldown_secs.min(max_backoff_secs);
        }
        let base = cooldown_secs.max(1);
        let shift = self.consecutive_errors.saturating_sub(1).min(30);
        let multiplier = 1_u64.checked_shl(shift).unwrap_or(u64::MAX);
        base.saturating_mul(multiplier)
            .min(max_backoff_secs.max(base))
    }

    /// Appends a progress note, retaining a bounded history of the most recent notes.
    pub fn push_note(&mut self, note: String) {
        self.progress_notes.push(note);
        if self.progress_notes.len() > MAX_PROGRESS_NOTES {
            let overflow = self.progress_notes.len() - MAX_PROGRESS_NOTES;
            self.progress_notes.drain(..overflow);
        }
    }
}

/// Returns the current wall-clock time in Unix epoch milliseconds.
pub fn now_epoch_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Trims an optional string slice and filters out empty results.
pub fn trim_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Validates that `session_id` is safe to embed as a single filename stem with no path traversal.
pub fn validate_session_id(session_id: &str) -> Result<&str> {
    if session_id.is_empty() {
        bail!("session_id must not be empty");
    }
    if session_id.len() > MAX_SESSION_ID_LEN {
        bail!("session_id exceeds maximum length of {MAX_SESSION_ID_LEN} characters");
    }
    if session_id == "." || session_id == ".." || session_id.starts_with('.') {
        bail!("session_id `{session_id}` must not be a dot or hidden filename");
    }
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!(
            "session_id `{session_id}` contains invalid characters (allowed: ASCII letters, digits, '.', '-', '_')"
        );
    }
    Ok(session_id)
}

/// Persistent per-session JSON store backed by atomic `0600` files.
#[derive(Debug, Clone)]
pub struct GoalStore {
    root: PathBuf,
}

impl GoalStore {
    /// Creates a store rooted at `root`.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Resolves the store root from `override_dir` or `$XDG_STATE_HOME/ox/goals`.
    pub fn resolve(override_dir: Option<&Path>) -> Result<Self> {
        let root = xdg::resolve_state_path(override_dir, None, "goals")
            .context("unable to resolve XDG state directory (set XDG_STATE_HOME or HOME)")?;
        Ok(Self { root })
    }

    /// Returns the validated state file path for `session_id`.
    pub fn path_for(&self, session_id: &str) -> Result<PathBuf> {
        let safe_id = validate_session_id(session_id)?;
        Ok(self.root.join(format!("{safe_id}.json")))
    }

    /// Loads the goal state for `session_id`, returning `Ok(None)` when absent.
    pub fn load(&self, session_id: &str) -> Result<Option<GoalState>> {
        let path = self.path_for(session_id)?;
        let mut file = match open_regular_nofollow_nonblocking(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to open goal state {}", path.display()));
            }
        };
        let mut raw = String::new();
        file.read_to_string(&mut raw)
            .with_context(|| format!("failed to read goal state {}", path.display()))?;
        let state: GoalState = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse goal state {}", path.display()))?;
        Ok(Some(state))
    }

    /// Persists `state` atomically with `0600` permissions.
    pub fn save(&self, session_id: &str, state: &GoalState) -> Result<()> {
        let path = self.path_for(session_id)?;
        let mut bytes =
            serde_json::to_vec_pretty(state).context("failed to serialize goal state to JSON")?;
        bytes.push(b'\n');
        atomic_write_private(&path, &bytes)
            .with_context(|| format!("failed to persist goal state {}", path.display()))
    }

    /// Deletes the persisted goal state for `session_id`, returning whether a file was removed.
    pub fn delete(&self, session_id: &str) -> Result<bool> {
        let path = self.path_for(session_id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => {
                Err(err).with_context(|| format!("failed to remove goal state {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use tempfile::TempDir;

    use super::{GoalBudgetOverrides, GoalState, GoalStatus, GoalStore, validate_session_id};
    use crate::config::GoalConfig;

    #[test]
    fn persists_atomically_with_0600_mode_and_roundtrips() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().join("goals"));
        let config = GoalConfig {
            max_rounds: Some(12),
            max_duration_secs: Some(3_600),
            max_cost_usd: Some(2.5),
            ..GoalConfig::default()
        };

        let mut state = GoalState::new(
            "Make all tests pass".to_owned(),
            &config,
            GoalBudgetOverrides::default(),
            1_700_000_000_000,
        );
        state.rounds_started = 2;
        state.cumulative_cost_usd = 0.42;
        state.push_note("Fixed parser bug".to_owned());

        store.save("session-abc_1.2", &state).expect("save state");

        let path = store.path_for("session-abc_1.2").expect("path");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = store
            .load("session-abc_1.2")
            .expect("load state")
            .expect("state present");
        assert_eq!(loaded, state);

        assert!(store.delete("session-abc_1.2").expect("delete"));
        assert!(!store.delete("session-abc_1.2").expect("delete missing"));
        assert_eq!(store.load("session-abc_1.2").expect("load missing"), None);
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_session_ids() {
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "../escape",
            "a/b",
            "a\\b",
            "id with spaces",
            "id\0null",
            &"a".repeat(129),
        ] {
            assert!(
                validate_session_id(bad).is_err(),
                "expected rejection for session_id `{bad:?}`"
            );
        }

        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let state = GoalState::new(
            "Objective".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            1_000,
        );
        assert!(store.save("../escape", &state).is_err());
        assert!(store.load("../escape").is_err());
        assert!(store.delete("../escape").is_err());
    }

    #[test]
    fn load_rejects_symlink_state_file() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("outside.json");
        fs::write(&target, "{}").expect("write target");
        let link = dir.path().join("session-link.json");
        symlink(&target, &link).expect("create symlink");

        let store = GoalStore::new(dir.path().to_path_buf());
        assert!(store.load("session-link").is_err());
    }

    #[test]
    fn verifier_delay_applies_exponential_backoff_and_respects_zero_cap() {
        let mut state = GoalState::new(
            "Goal".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            0,
        );
        assert_eq!(state.status, GoalStatus::Active);
        assert_eq!(state.verifier_delay_secs(5, 0), 0);
        assert_eq!(state.verifier_delay_secs(5, 60), 5);

        state.consecutive_errors = 1;
        assert_eq!(state.verifier_delay_secs(5, 60), 5);
        assert_eq!(state.verifier_delay_secs(5, 0), 0);
        state.consecutive_errors = 2;
        assert_eq!(state.verifier_delay_secs(5, 60), 10);
        state.consecutive_errors = 3;
        assert_eq!(state.verifier_delay_secs(5, 60), 20);
        state.consecutive_errors = 6;
        assert_eq!(state.verifier_delay_secs(5, 60), 60);
    }

    #[test]
    fn push_note_caps_history_at_50_most_recent_entries() {
        let mut state = GoalState::new(
            "Goal".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            0,
        );
        for i in 1..=60 {
            state.push_note(format!("note-{i}"));
        }
        assert_eq!(state.progress_notes.len(), 50);
        assert_eq!(
            state.progress_notes.first().map(String::as_str),
            Some("note-11")
        );
        assert_eq!(
            state.progress_notes.last().map(String::as_str),
            Some("note-60")
        );
    }

    #[test]
    fn mark_terminal_freezes_elapsed_secs_and_serde_defaults_missing_ended_at_ms() {
        let mut state = GoalState::new(
            "Finish release".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            10_000,
        );
        assert_eq!(state.ended_at_ms, None);
        assert_eq!(state.elapsed_secs(25_500), 15);

        state.mark_terminal(
            GoalStatus::Completed,
            "All checks pass".to_owned(),
            "[completed] All checks pass".to_owned(),
            40_000,
        );
        assert_eq!(state.status, GoalStatus::Completed);
        assert_eq!(state.ended_at_ms, Some(40_000));
        assert_eq!(
            state.last_verdict_reason.as_deref(),
            Some("All checks pass")
        );
        assert_eq!(
            state.progress_notes.last().map(String::as_str),
            Some("[completed] All checks pass")
        );
        assert_eq!(state.elapsed_secs(40_000), 30);
        assert_eq!(state.elapsed_secs(999_000), 30);

        let serialized = serde_json::to_string(&state).expect("serialize");
        let roundtripped: GoalState = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(roundtripped.ended_at_ms, Some(40_000));

        let legacy_json = r#"{"objective":"Legacy","status":"completed","started_at_ms":10000}"#;
        let legacy: GoalState = serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert_eq!(legacy.ended_at_ms, None);
        assert_eq!(legacy.elapsed_secs(50_000), 40);
    }
}
