//! Per-session view state and session target routing for [`super::App`].

use std::collections::BTreeMap;
use std::sync::Arc;

use ox_core::agent::DetachHandle;
use ox_core::client::Usage;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionPermissionCache;

use super::state::{ActivityState, ComposerState, SessionMeta, TranscriptState, UsageState};
use super::types::{AppStatus, PendingCompact, PendingSubmit, TranscriptEntry};
use crate::style::config::TuiGlyphsConfig;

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
    pub(super) permission_cache: Arc<SessionPermissionCache>,
    pub(super) read_only: bool,
    pub(super) has_unread: bool,
    pub(super) hydrated_from_store: bool,
    pub(super) live_turn_start_entry_idx: usize,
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
            permission_cache: Arc::new(SessionPermissionCache::new()),
            read_only: false,
            has_unread: false,
            hydrated_from_store: false,
            live_turn_start_entry_idx: 0,
        }
    }

    #[must_use]
    pub const fn has_unread(&self) -> bool {
        self.has_unread
    }

    pub const fn mark_unread(&mut self) {
        self.has_unread = true;
    }

    pub const fn clear_unread(&mut self) {
        self.has_unread = false;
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

    pub(super) fn committed_attachment_count(&self) -> usize {
        self.transcript.attachment_count() + self.activity.pending_steering_attachment_count()
    }

    pub(super) fn sync_min_composer_attachment_counter(&mut self) {
        let committed = self.committed_attachment_count();
        self.composer.attachment_store.sync_min(committed);
    }

    pub(super) fn reseed_composer_attachment_counter(&mut self) {
        let committed = self.committed_attachment_count();
        self.composer.attachment_store.reseed(committed);
    }

    pub(super) fn reset_composer_attachment_counters(&mut self) {
        let committed = self.committed_attachment_count();
        self.composer.attachment_store.reset_for_session(committed);
    }

    pub(super) fn load_composer_blocks(
        &mut self,
        blocks: Vec<ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) {
        let base = self.committed_attachment_count();
        self.composer.load_blocks(blocks, base, glyphs);
    }
}

/// Encapsulates the session map and focused target, preserving the invariant that
/// [`SessionTarget::Root`] is always present and `focused` always refers to an existing entry.
#[derive(Debug)]
pub(super) struct SessionViews {
    sessions: BTreeMap<SessionTarget, SessionViewState>,
    focused: SessionTarget,
}

impl SessionViews {
    pub(super) fn new(root_model: String) -> Self {
        let mut sessions = BTreeMap::new();
        _ = sessions.insert(SessionTarget::Root, SessionViewState::new(root_model));
        Self {
            sessions,
            focused: SessionTarget::Root,
        }
    }

    pub(super) const fn focused(&self) -> &SessionTarget {
        &self.focused
    }

    pub(super) fn root(&self) -> &SessionViewState {
        self.sessions
            .get(&SessionTarget::Root)
            .expect("root session exists")
    }

    pub(super) fn root_mut(&mut self) -> &mut SessionViewState {
        self.sessions
            .get_mut(&SessionTarget::Root)
            .expect("root session exists")
    }

    pub(super) fn active(&self) -> &SessionViewState {
        self.sessions
            .get(&self.focused)
            .expect("focused session exists")
    }

    pub(super) fn active_mut(&mut self) -> &mut SessionViewState {
        self.sessions
            .get_mut(&self.focused)
            .expect("focused session exists")
    }

    pub(super) fn get(&self, target: &SessionTarget) -> Option<&SessionViewState> {
        self.sessions.get(target)
    }

    pub(super) fn get_mut(&mut self, target: &SessionTarget) -> Option<&mut SessionViewState> {
        self.sessions.get_mut(target)
    }

    pub(super) fn contains(&self, target: &SessionTarget) -> bool {
        self.sessions.contains_key(target)
    }

    #[cfg(test)]
    pub(super) fn ensure(
        &mut self,
        target: SessionTarget,
        state: SessionViewState,
    ) -> &mut SessionViewState {
        self.sessions.entry(target).or_insert(state)
    }

    pub(super) fn insert(
        &mut self,
        target: SessionTarget,
        state: SessionViewState,
    ) -> Option<SessionViewState> {
        if matches!(target, SessionTarget::Root) {
            return None;
        }
        self.sessions.insert(target, state)
    }

    pub(super) fn remove(&mut self, target: &SessionTarget) -> Option<SessionViewState> {
        if matches!(target, SessionTarget::Root) {
            return None;
        }
        debug_assert!(
            &self.focused != target,
            "caller must refocus before removing the focused session"
        );
        self.sessions.remove(target)
    }

    pub(super) fn attached_targets(&self) -> Vec<String> {
        self.sessions
            .keys()
            .filter_map(|target| match target {
                SessionTarget::Attached(id) => Some(id.clone()),
                SessionTarget::Root | SessionTarget::Subagent(_) => None,
            })
            .collect()
    }

    pub(super) fn set_focused(&mut self, target: SessionTarget) -> bool {
        if !self.sessions.contains_key(&target) {
            return false;
        }
        self.focused = target;
        true
    }
}
