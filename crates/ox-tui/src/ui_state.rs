//! Persistent runtime UI layout state (`$XDG_STATE_HOME/ox/ui-state.toml`).

use std::path::PathBuf;

use ox_sys::{fs as ox_fs, xdg};
use serde::{Deserialize, Serialize};

pub const UI_STATE_FILENAME: &str = "ui-state.toml";
pub const UI_STATE_SCHEMA_VERSION: u32 = 1;

#[must_use]
pub fn default_ui_state_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join(UI_STATE_FILENAME))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedDockSlot {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub open: bool,
    pub ratio: Option<f32>,
    #[serde(default)]
    pub tabs: Vec<String>,
    pub active: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedDocks {
    pub left: Option<PersistedDockSlot>,
    pub right: Option<PersistedDockSlot>,
    pub bottom: Option<PersistedDockSlot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedUiState {
    pub schema_version: u32,
    #[serde(default)]
    pub docks: PersistedDocks,
}

impl Default for PersistedUiState {
    fn default() -> Self {
        Self {
            schema_version: UI_STATE_SCHEMA_VERSION,
            docks: PersistedDocks::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiStateLoadOutcome {
    /// No persisted state file existed.
    Absent,
    /// Persisted state parsed with a supported `schema_version`.
    Loaded(PersistedUiState),
    /// Persisted state was unreadable, malformed, or used an unsupported `schema_version`.
    Fallback { reason: String },
}

#[derive(Debug, Default)]
pub struct UiStateStore {
    path: Option<PathBuf>,
    in_memory: Option<String>,
}

impl UiStateStore {
    #[must_use]
    pub fn open_default() -> Option<Self> {
        default_ui_state_path().map(Self::open)
    }

    /// Creates the file lazily on first write.
    #[must_use]
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            in_memory: None,
        }
    }

    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            in_memory: None,
        }
    }

    /// Pre-populates an in-memory store with raw TOML content for tests.
    #[cfg(test)]
    #[must_use]
    pub fn in_memory_with_raw(raw: impl Into<String>) -> Self {
        Self {
            path: None,
            in_memory: Some(raw.into()),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn raw_in_memory(&self) -> Option<&str> {
        self.in_memory.as_deref()
    }

    #[must_use]
    pub fn load(&self) -> UiStateLoadOutcome {
        let raw = match &self.path {
            Some(path) => match ox_fs::read_optional(path) {
                Ok(Some(contents)) => contents,
                Ok(None) => return UiStateLoadOutcome::Absent,
                Err(err) => {
                    return UiStateLoadOutcome::Fallback {
                        reason: format!("failed to read {UI_STATE_FILENAME}: {err}"),
                    };
                }
            },
            None => match &self.in_memory {
                Some(contents) => contents.clone(),
                None => return UiStateLoadOutcome::Absent,
            },
        };

        let parsed: PersistedUiState = match toml::from_str(&raw) {
            Ok(state) => state,
            Err(err) => {
                return UiStateLoadOutcome::Fallback {
                    reason: format!("invalid {UI_STATE_FILENAME}: {err}"),
                };
            }
        };

        if parsed.schema_version != UI_STATE_SCHEMA_VERSION {
            let version = parsed.schema_version;
            return UiStateLoadOutcome::Fallback {
                reason: format!(
                    "unsupported {UI_STATE_FILENAME} schema_version {version} (expected {UI_STATE_SCHEMA_VERSION})"
                ),
            };
        }

        UiStateLoadOutcome::Loaded(parsed)
    }

    pub fn save(&mut self, state: &PersistedUiState) {
        let Ok(encoded) = toml::to_string_pretty(state) else {
            return;
        };
        if let Some(path) = &self.path {
            _ = ox_fs::atomic_write_private(path, encoded.as_bytes());
        } else {
            self.in_memory = Some(encoded);
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::{
        PersistedDockSlot, PersistedDocks, PersistedUiState, UI_STATE_SCHEMA_VERSION,
        UiStateLoadOutcome, UiStateStore,
    };

    #[test]
    fn in_memory_store_round_trips_persisted_state() {
        let mut store = UiStateStore::in_memory();
        assert_eq!(store.load(), UiStateLoadOutcome::Absent);

        let state = PersistedUiState {
            schema_version: UI_STATE_SCHEMA_VERSION,
            docks: PersistedDocks {
                left: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.28),
                    tabs: vec!["agents".into()],
                    active: Some("agents".into()),
                }),
                right: Some(PersistedDockSlot {
                    open: false,
                    ratio: Some(0.40),
                    tabs: vec!["diff".into()],
                    active: Some("diff".into()),
                }),
                bottom: None,
            },
        };
        store.save(&state);

        assert_eq!(store.load(), UiStateLoadOutcome::Loaded(state));
    }

    #[test]
    fn file_store_performs_atomic_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("ui-state.toml");
        let mut store = UiStateStore::open(&path);
        assert_eq!(store.load(), UiStateLoadOutcome::Absent);

        let persisted = PersistedUiState {
            schema_version: UI_STATE_SCHEMA_VERSION,
            docks: PersistedDocks {
                left: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.25),
                    tabs: vec!["agents".into()],
                    active: Some("agents".into()),
                }),
                right: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.36),
                    tabs: vec!["side_chat".into()],
                    active: Some("side_chat".into()),
                }),
                bottom: None,
            },
        };
        store.save(&persisted);
        assert!(path.exists());
        assert_eq!(store.load(), UiStateLoadOutcome::Loaded(persisted));

        let restored =
            crate::test_support::test_app().with_ui_state_store(UiStateStore::open(&path));
        assert!(restored.is_agents_pane_open());
        assert!(
            !restored.dock().right.open,
            "ephemeral side_chat must not restore on launch"
        );
    }

    #[test]
    fn file_store_preserves_corrupt_file_until_explicit_reset() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui-state.toml");
        std::fs::write(&path, "not valid = = =").expect("write corrupt");

        let mut app =
            crate::test_support::test_app().with_ui_state_store(UiStateStore::open(&path));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "not valid = = ="
        );

        app.reset_dock_layout();
        let after = std::fs::read_to_string(&path).expect("read after reset");
        assert!(after.contains("schema_version = 1"));
    }

    #[test]
    fn corrupt_and_unsupported_schema_version_fall_back_without_overwriting() {
        let corrupt = UiStateStore::in_memory_with_raw("not valid toml = = =");
        assert!(matches!(
            corrupt.load(),
            UiStateLoadOutcome::Fallback { .. }
        ));
        assert_eq!(corrupt.raw_in_memory(), Some("not valid toml = = ="));

        let future = UiStateStore::in_memory_with_raw(indoc! {"
            schema_version = 99
            [docks.left]
            open = true
        "});
        assert!(matches!(
            future.load(),
            UiStateLoadOutcome::Fallback { ref reason } if reason.contains("schema_version 99")
        ));
        assert!(future.raw_in_memory().is_some_and(|raw| raw.contains("99")));
    }
}
