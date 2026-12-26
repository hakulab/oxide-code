//! Per-session view state and session target routing for [`super::App`].

use std::collections::BTreeMap;

use ox_core::agent::DetachHandle;
use ox_core::client::Usage;

use super::state::{ActivityState, ComposerState, SessionMeta, TranscriptState, UsageState};
use super::types::{AppStatus, PendingCompact, PendingSubmit, TranscriptEntry};

/// Identifies a session view managed by [`super::App`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionTarget {
    /// Primary in-process or primary daemon-attached root session.
    Root,
    /// Local or daemon-hosted subagent / teammate focused in place.
    Subagent(String),
    /// Secondary daemon-hosted or peer session attached via `/resume` or `ox attach`.
    Attached(String),
}

/// Per-session presentation, input, and runtime state stored per [`SessionTarget`].
#[derive(Debug)]
pub struct SessionViewState {
    pub(super) meta: SessionMeta,
    pub(super) transcript: TranscriptState,
    pub(super) composer: ComposerState,
    pub(super) usage: UsageState,
    pub(super) activity: ActivityState,
    pub(super) pending_submit: Option<PendingSubmit>,
    pub(super) pending_compact: Option<PendingCompact>,
    pub(super) active_detach: Option<DetachHandle>,
    pub(super) read_only: bool,
}

impl SessionViewState {
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            meta: SessionMeta::new(model.into()),
            transcript: TranscriptState::default(),
            composer: ComposerState::default(),
            usage: UsageState::default(),
            activity: ActivityState::default(),
            pending_submit: None,
            pending_compact: None,
            active_detach: None,
            read_only: false,
        }
    }

    #[must_use]
    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub const fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.meta.model
    }

    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.meta.session_id.as_deref()
    }

    #[must_use]
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.transcript.entries
    }

    #[must_use]
    pub fn input(&self) -> &str {
        self.composer.input.as_str()
    }

    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage.usage
    }

    #[must_use]
    pub const fn status(&self) -> &AppStatus {
        self.activity.status()
    }

    #[must_use]
    pub const fn is_busy(&self) -> bool {
        self.activity.is_busy()
    }
}

pub(super) fn active_session_in<'a>(
    sessions: &'a BTreeMap<SessionTarget, SessionViewState>,
    focused: &SessionTarget,
) -> &'a SessionViewState {
    sessions
        .get(focused)
        .or_else(|| sessions.get(&SessionTarget::Root))
        .expect("App always contains SessionTarget::Root")
}

pub(super) fn active_session_mut_in<'a>(
    sessions: &'a mut BTreeMap<SessionTarget, SessionViewState>,
    focused: &SessionTarget,
) -> &'a mut SessionViewState {
    if sessions.contains_key(focused) {
        sessions
            .get_mut(focused)
            .expect("focused session exists in App::sessions")
    } else {
        sessions
            .get_mut(&SessionTarget::Root)
            .expect("App always contains SessionTarget::Root")
    }
}
