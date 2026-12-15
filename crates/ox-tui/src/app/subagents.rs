//! Unified background subagent / teammate state, bounded preview buffers, and strip focus.

use std::cell::{Cell, RefCell};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};

use super::events::{
    StreamEntryUpdate, apply_stream_event_to_entries, cancel_running_tool_calls, message_text,
};
use super::{
    App, AppAction, FullscreenMode, SubagentPreviewState, SubagentState, SubagentStatus,
    ToolCallStatus, TranscriptEntry,
};
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::render::markdown::MarkdownCache;

/// Maximum number of transcript entries retained in a subagent's live preview buffer.
pub const MAX_SUBAGENT_PREVIEW_ENTRIES: usize = 128;

/// Maximum approximate byte budget retained in a subagent's live preview buffer (128 KiB).
pub const MAX_SUBAGENT_PREVIEW_BYTES: usize = 128 * 1024;

/// Maximum number of finished subagents retained in the bottom strip before evicting the oldest.
pub const MAX_FINISHED_SUBAGENTS: usize = 6;

/// Unified live status and bounded preview transcript for a background subagent or teammate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRecord {
    /// Unique agent identifier (matches [`TeammateSnapshot::name`] or [`SubagentStatus::id`]).
    pub name: String,
    /// Display label rendered in the strip (defaults to `name` for team agents or `role` for
    /// [`SubagentStatus`]).
    pub display_name: String,
    /// Short human-readable task description for status surfaces.
    pub description: String,
    /// Optional named profile used to spawn the agent.
    pub profile: Option<String>,
    /// Resolved human-friendly model display name (falling back to wire model identifier).
    pub model: String,
    /// Lifecycle policy (`OneShot` or `Persistent`).
    pub lifecycle: SpawnLifecycle,
    /// Current execution state.
    pub state: SubagentState,
    /// Cumulative number of model turns executed.
    pub turns: usize,
    /// Persisted session identifier when backed by a session store.
    pub session_id: Option<String>,
    /// Bounded transcript entries streamed from this agent for live preview.
    pub entries: Vec<TranscriptEntry>,
    preview_bytes: usize,
    finished_seq: Option<u64>,
}

impl SubagentRecord {
    /// Builds a [`SubagentRecord`] from a [`TeammateSnapshot`].
    #[must_use]
    pub fn from_snapshot(snapshot: TeammateSnapshot) -> Self {
        let display_name = snapshot.name.clone();
        Self {
            name: snapshot.name,
            display_name,
            description: snapshot.description,
            profile: snapshot.profile,
            model: snapshot.model,
            lifecycle: snapshot.lifecycle,
            state: map_teammate_state(snapshot.state),
            turns: snapshot.turns,
            session_id: snapshot.session_id,
            entries: Vec::new(),
            preview_bytes: 0,
            finished_seq: None,
        }
    }

    /// Builds a [`SubagentRecord`] from a [`SubagentStatus`] entry.
    #[must_use]
    pub fn from_status(status: SubagentStatus) -> Self {
        Self {
            name: status.id,
            display_name: status.role,
            description: String::new(),
            profile: None,
            model: String::new(),
            lifecycle: SpawnLifecycle::OneShot,
            state: status.state,
            turns: 0,
            session_id: None,
            entries: Vec::new(),
            preview_bytes: 0,
            finished_seq: None,
        }
    }

    /// Returns `true` while this subagent is running or waiting for peer messages.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.state.is_active()
    }

    /// Returns `true` once this subagent has reached a terminal state.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.state.is_finished()
    }

    /// Returns the approximate byte size of the retained preview transcript entries.
    #[must_use]
    pub const fn preview_bytes(&self) -> usize {
        self.preview_bytes
    }

    fn apply_agent_event(&mut self, event: AgentEvent) {
        match apply_stream_event_to_entries(&mut self.entries, event) {
            Ok(StreamEntryUpdate::RunningTool(tool_name)) => {
                if matches!(self.state, SubagentState::Running(_)) {
                    self.state = SubagentState::Running(tool_name);
                }
            }
            Ok(StreamEntryUpdate::Streaming | StreamEntryUpdate::Thinking) => {
                if let SubagentState::Running(activity) = &mut self.state {
                    activity.clear();
                }
            }
            Ok(StreamEntryUpdate::Unchanged)
            | Err(
                AgentEvent::TurnUsage(_)
                | AgentEvent::Compacting { .. }
                | AgentEvent::Compacted { .. }
                | AgentEvent::CompactionFailed { .. },
            ) => {}
            Err(AgentEvent::SteeringInjected { message, .. }) => {
                let text = message_text(&message);
                if !text.is_empty() {
                    self.entries.push(TranscriptEntry::User(text));
                }
            }
            Err(AgentEvent::CompactionWarning(warning)) => {
                self.entries.push(TranscriptEntry::System(warning));
            }
            Err(AgentEvent::Done { reason, turns, .. }) => {
                self.turns = self.turns.max(turns);
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    self.entries.push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
                }
            }
            Err(AgentEvent::Error(err)) => {
                self.entries
                    .push(TranscriptEntry::System(format!("error: {err}")));
            }
            Err(
                AgentEvent::TextDelta(_)
                | AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolCallStart { .. }
                | AgentEvent::ToolResult { .. },
            ) => unreachable!("streaming events handled above"),
        }
        self.enforce_preview_bounds();
    }

    fn apply_state_change(
        &mut self,
        state: TeammateState,
        turns: usize,
        session_id: Option<String>,
    ) {
        self.state = map_teammate_state(state);
        self.turns = turns;
        if session_id.is_some() {
            self.session_id = session_id;
        }
        if self.is_finished() {
            cancel_running_tool_calls(&mut self.entries);
            self.enforce_preview_bounds();
        }
    }

    fn enforce_preview_bounds(&mut self) {
        if self.entries.len() > MAX_SUBAGENT_PREVIEW_ENTRIES {
            let excess = self.entries.len() - MAX_SUBAGENT_PREVIEW_ENTRIES;
            self.entries.drain(..excess);
        }

        let mut total_bytes: usize = self.entries.iter().map(transcript_entry_bytes).sum();
        while self.entries.len() > 1 && total_bytes > MAX_SUBAGENT_PREVIEW_BYTES {
            let removed = self.entries.remove(0);
            total_bytes = total_bytes.saturating_sub(transcript_entry_bytes(&removed));
        }

        if total_bytes > MAX_SUBAGENT_PREVIEW_BYTES
            && let Some(only) = self.entries.first_mut()
        {
            truncate_entry_to_bytes(only, MAX_SUBAGENT_PREVIEW_BYTES);
            total_bytes = transcript_entry_bytes(only);
        }

        self.preview_bytes = total_bytes;
    }
}

/// Collection of background subagent / teammate records and strip focus state.
#[derive(Debug, Default)]
pub(super) struct SubagentStripState {
    records: Vec<SubagentRecord>,
    focused: bool,
    selected: usize,
    next_finished_seq: u64,
    preview_markdown_caches: RefCell<Vec<MarkdownCache>>,
}

impl SubagentStripState {
    pub(super) fn records(&self) -> &[SubagentRecord] {
        &self.records
    }

    pub(super) const fn preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.preview_markdown_caches
    }

    pub(super) fn clear_preview_markdown_caches(&self) {
        self.preview_markdown_caches.borrow_mut().clear();
    }

    pub(super) fn active_count(&self) -> usize {
        self.records.iter().filter(|r| r.is_active()).count()
    }

    pub(super) fn has_running(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.state, SubagentState::Running(_)))
    }

    pub(super) const fn is_focused(&self) -> bool {
        self.focused
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        (!self.records.is_empty()).then(|| self.selected.min(self.records.len() - 1))
    }

    pub(super) fn selected(&self) -> Option<&SubagentRecord> {
        self.selected_index().and_then(|idx| self.records.get(idx))
    }

    pub(super) fn focus(&mut self) -> bool {
        if self.records.is_empty() {
            self.focused = false;
            return false;
        }
        self.selected = self.selected.min(self.records.len() - 1);
        self.focused = true;
        true
    }

    pub(super) fn focus_at(&mut self, index: usize) -> bool {
        if index >= self.records.len() {
            return false;
        }
        self.selected = index;
        self.focused = true;
        true
    }

    pub(super) const fn unfocus(&mut self) {
        self.focused = false;
    }

    pub(super) fn select_prev(&mut self) {
        let len = self.records.len();
        if len == 0 {
            self.focused = false;
            return;
        }
        self.selected = if self.selected == 0 {
            len - 1
        } else {
            self.selected - 1
        };
    }

    pub(super) fn select_next(&mut self) {
        let len = self.records.len();
        if len == 0 {
            self.focused = false;
            return;
        }
        self.selected = (self.selected + 1) % len;
    }

    pub(super) fn dismiss_selected(&mut self) -> bool {
        let Some(idx) = self.selected_index() else {
            self.focused = false;
            return false;
        };
        if !self.records[idx].is_finished() {
            return false;
        }
        self.records.remove(idx);
        self.clamp_selection_after_remove(idx);
        true
    }

    pub(super) fn apply_team_event(&mut self, event: TeamEvent) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                let mut record = SubagentRecord::from_snapshot(snapshot);
                if record.is_finished() {
                    record.finished_seq = Some(self.take_finished_seq());
                }
                if let Some(existing) = self.records.iter_mut().find(|r| r.name == record.name) {
                    *existing = record;
                } else {
                    self.records.push(record);
                }
                self.enforce_finished_retention();
            }

            TeamEvent::StateChanged {
                name,
                state,
                turns,
                session_id,
            } => {
                let Some(idx) = self.records.iter().position(|r| r.name == name) else {
                    return;
                };
                self.records[idx].apply_state_change(state, turns, session_id);
                if self.records[idx].is_finished() {
                    if self.records[idx].finished_seq.is_none() {
                        self.records[idx].finished_seq = Some(self.take_finished_seq());
                    }
                    self.enforce_finished_retention();
                } else {
                    self.records[idx].finished_seq = None;
                }
            }

            TeamEvent::AgentEvent { name, event } => {
                if let Some(record) = self.records.iter_mut().find(|r| r.name == name) {
                    record.apply_agent_event(event);
                }
            }
        }
    }

    pub(super) fn upsert_status(&mut self, status: SubagentStatus) {
        if let Some(idx) = self.records.iter().position(|r| r.name == status.id) {
            self.records[idx].display_name = status.role;
            self.records[idx].state = status.state;
            if self.records[idx].is_finished() {
                if self.records[idx].finished_seq.is_none() {
                    self.records[idx].finished_seq = Some(self.take_finished_seq());
                }
            } else {
                self.records[idx].finished_seq = None;
            }
        } else {
            let mut record = SubagentRecord::from_status(status);
            if record.is_finished() {
                record.finished_seq = Some(self.take_finished_seq());
            }
            self.records.push(record);
        }
        self.enforce_finished_retention();
    }

    pub(super) fn remove(&mut self, id: &str) -> bool {
        let Some(idx) = self.records.iter().position(|r| r.name == id) else {
            return false;
        };
        self.records.remove(idx);
        self.clamp_selection_after_remove(idx);
        true
    }

    pub(super) fn clear(&mut self) {
        self.records.clear();
        self.selected = 0;
        self.focused = false;
    }

    const fn take_finished_seq(&mut self) -> u64 {
        self.next_finished_seq = self.next_finished_seq.saturating_add(1);
        self.next_finished_seq
    }

    fn enforce_finished_retention(&mut self) {
        let mut finished = self.records.iter().filter(|r| r.is_finished()).count();
        while finished > MAX_FINISHED_SUBAGENTS {
            let Some((oldest, _)) = self
                .records
                .iter()
                .enumerate()
                .filter(|(_, r)| r.is_finished())
                .min_by_key(|(idx, r)| (r.finished_seq.unwrap_or(u64::MAX), *idx))
            else {
                break;
            };
            self.records.remove(oldest);
            self.clamp_selection_after_remove(oldest);
            finished -= 1;
        }
    }

    fn clamp_selection_after_remove(&mut self, removed_idx: usize) {
        if self.records.is_empty() {
            self.selected = 0;
            self.focused = false;
            return;
        }
        if removed_idx < self.selected {
            self.selected -= 1;
        } else if self.selected >= self.records.len() {
            self.selected = self.records.len() - 1;
        }
    }
}

impl SubagentPreviewState {
    /// Creates a new fullscreen subagent preview state focused on `agent_name`.
    #[must_use]
    pub const fn new(agent_name: String, expanded: bool) -> Self {
        Self {
            agent_name,
            scroll: Cell::new(0),
            viewport_height: Cell::new(0),
            expanded,
            message_draft: None,
            notice: None,
        }
    }

    /// Adjusts the preview transcript scroll offset (`up = true` scrolls toward older lines).
    pub fn scroll_by(&self, lines: u16, up: bool) {
        let current = self.scroll.get();
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        };
        self.scroll.set(next);
    }

    /// Returns the page scroll step derived from the last rendered body viewport height.
    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        self.viewport_height.get().saturating_sub(2).max(1)
    }
}

impl App {
    /// Returns all subagent / teammate records displayed in the bottom strip.
    #[must_use]
    pub fn subagents(&self) -> &[SubagentRecord] {
        self.subagents.records()
    }

    pub(crate) const fn subagent_preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        self.subagents.preview_markdown_caches()
    }

    /// Returns the `(index, record)` currently displayed by `state`, if still present.
    #[must_use]
    pub fn subagent_preview_record(
        &self,
        state: &SubagentPreviewState,
    ) -> Option<(usize, &SubagentRecord)> {
        self.subagents
            .records()
            .iter()
            .enumerate()
            .find(|(_, record)| record.name == state.agent_name)
    }

    /// Returns the number of currently active (`Running` or `Waiting`) subagents.
    #[must_use]
    pub fn active_subagent_count(&self) -> usize {
        self.subagents.active_count()
    }

    /// Returns `true` when keyboard focus is currently on the bottom subagent strip.
    #[must_use]
    pub const fn is_subagent_strip_focused(&self) -> bool {
        self.subagents.is_focused()
    }

    /// Returns the currently selected chip index in the subagent strip, if any.
    #[must_use]
    pub fn selected_subagent_index(&self) -> Option<usize> {
        self.subagents.selected_index()
    }

    /// Returns the currently selected [`SubagentRecord`] in the strip, if any.
    #[must_use]
    pub fn selected_subagent(&self) -> Option<&SubagentRecord> {
        self.subagents.selected()
    }

    /// Moves keyboard focus from the composer into the subagent strip when non-empty.
    pub fn focus_subagent_strip(&mut self) -> bool {
        self.subagents.focus()
    }

    /// Moves keyboard focus to a specific chip `index` in the subagent strip.
    pub fn focus_subagent_strip_at(&mut self, index: usize) -> bool {
        self.subagents.focus_at(index)
    }

    /// Returns keyboard focus from the subagent strip back to the composer.
    pub const fn unfocus_subagent_strip(&mut self) {
        self.subagents.unfocus();
    }

    /// Applies a live [`TeamEvent`] from the attached [`ox_core::subagent::TeamHandle`].
    pub fn apply_team_event(&mut self, event: TeamEvent) {
        self.subagents.apply_team_event(event);
        self.sync_subagent_preview_target();
    }

    /// Inserts or updates a subagent entry by its stable [`SubagentStatus::id`].
    pub fn upsert_subagent(&mut self, status: SubagentStatus) {
        self.subagents.upsert_status(status);
        self.sync_subagent_preview_target();
    }

    /// Removes the subagent with `id` from the live strip, returning `true` if one was removed.
    pub fn remove_subagent(&mut self, id: &str) -> bool {
        let removed = self.subagents.remove(id);
        if removed {
            self.sync_subagent_preview_target();
        }
        removed
    }

    /// Clears all subagent entries from the live strip.
    pub fn clear_subagents(&mut self) {
        self.subagents.clear();
        self.sync_subagent_preview_target();
    }

    /// Opens `FullscreenMode::SubagentPreview` for the subagent at `index`, syncing strip
    /// selection to that index.
    pub fn open_subagent_preview(&mut self, index: usize) -> bool {
        let Some(name) = self.subagents.records().get(index).map(|r| r.name.clone()) else {
            return false;
        };
        _ = self.subagents.focus_at(index);
        self.subagents.unfocus();
        self.subagents.clear_preview_markdown_caches();
        self.fullscreen = Some(FullscreenMode::SubagentPreview(SubagentPreviewState::new(
            name,
            self.transcript.expanded,
        )));
        self.last_click = None;
        true
    }

    /// Opens `FullscreenMode::SubagentPreview` for the currently selected subagent chip.
    pub fn open_subagent_preview_selected(&mut self) -> bool {
        let Some(idx) = self.subagents.selected_index() else {
            return false;
        };
        self.open_subagent_preview(idx)
    }

    /// Closes `FullscreenMode::SubagentPreview` if active.
    pub fn close_subagent_preview(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::SubagentPreview(_))) {
            self.fullscreen = None;
            self.last_click = None;
            self.subagents.clear_preview_markdown_caches();
        }
    }

    /// Sets a transient footer notice inside an active `FullscreenMode::SubagentPreview`.
    pub fn set_subagent_preview_notice(&mut self, notice: impl Into<String>) {
        if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(notice.into());
        }
    }

    pub(super) fn switch_subagent_preview(&mut self, delta: isize) {
        let records = self.subagents.records();
        let len = records.len();
        if len == 0 {
            self.close_subagent_preview();
            return;
        }
        let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        let current = records
            .iter()
            .position(|r| r.name == state.agent_name)
            .unwrap_or(0);
        let next = if delta < 0 {
            if current == 0 { len - 1 } else { current - 1 }
        } else {
            (current + 1) % len
        };
        if next != current {
            state.agent_name.clone_from(&records[next].name);
            state.scroll.set(0);
            state.message_draft = None;
            state.notice = None;
            _ = self.subagents.focus_at(next);
            self.subagents.unfocus();
            self.subagents.clear_preview_markdown_caches();
        }
    }

    fn sync_subagent_preview_target(&mut self) {
        let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        if self
            .subagents
            .records()
            .iter()
            .any(|r| r.name == state.agent_name)
        {
            return;
        }
        if let Some(fallback) = self
            .subagents
            .selected()
            .or_else(|| self.subagents.records().first())
        {
            state.agent_name.clone_from(&fallback.name);
            state.scroll.set(0);
            state.message_draft = None;
            state.notice = None;
            self.subagents.clear_preview_markdown_caches();
        } else {
            self.close_subagent_preview();
        }
    }

    pub(super) fn handle_subagent_strip_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.subagents.records().is_empty() {
            self.subagents.unfocus();
            return None;
        }
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Left if no_ctrl_alt => {
                self.subagents.select_prev();
                None
            }
            KeyCode::Right if no_ctrl_alt => {
                self.subagents.select_next();
                None
            }
            KeyCode::Enter if no_ctrl_alt => {
                _ = self.open_subagent_preview_selected();
                None
            }
            KeyCode::Up | KeyCode::Esc if no_ctrl_alt => {
                self.subagents.unfocus();
                None
            }
            KeyCode::Char('x') if no_ctrl_alt => {
                _ = self.subagents.dismiss_selected();
                None
            }
            KeyCode::Char('k') if no_ctrl_alt => self.subagents.selected().and_then(|record| {
                record
                    .is_active()
                    .then(|| AppAction::CancelSubagent(record.name.clone()))
            }),
            _ => None,
        }
    }

    pub(super) fn handle_subagent_preview_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.subagents.records().is_empty() {
            self.close_subagent_preview();
            return None;
        }

        let composing = matches!(
            self.fullscreen,
            Some(FullscreenMode::SubagentPreview(ref state)) if state.message_draft.is_some()
        );
        if composing {
            return self.handle_subagent_preview_message_key(key);
        }

        if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() {
            state.notice = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() {
                state.expanded = !state.expanded;
            }
            return None;
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                self.close_subagent_preview();
                None
            }
            KeyCode::Left if no_ctrl_alt => {
                self.switch_subagent_preview(-1);
                None
            }
            KeyCode::Right if no_ctrl_alt => {
                self.switch_subagent_preview(1);
                None
            }
            KeyCode::Up if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, true);
                }
                None
            }
            KeyCode::Down if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, false);
                }
                None
            }
            KeyCode::PageUp if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), true);
                }
                None
            }
            KeyCode::PageDown if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), false);
                }
                None
            }
            KeyCode::Home if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.set(u16::MAX);
                }
                None
            }
            KeyCode::End if no_ctrl_alt => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.set(0);
                }
                None
            }
            KeyCode::Char('k') if no_ctrl_alt => self.cancel_previewed_subagent(),
            KeyCode::Char('m') if no_ctrl_alt => {
                self.start_subagent_preview_message();
                None
            }
            _ => None,
        }
    }

    pub(super) fn cancel_previewed_subagent(&self) -> Option<AppAction> {
        let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() else {
            return None;
        };
        let (_, record) = self.subagent_preview_record(state)?;
        record
            .is_active()
            .then(|| AppAction::CancelSubagent(record.name.clone()))
    }

    pub(super) fn start_subagent_preview_message(&mut self) {
        let is_active = match self.fullscreen.as_ref() {
            Some(FullscreenMode::SubagentPreview(state)) => self
                .subagent_preview_record(state)
                .is_some_and(|(_, record)| record.is_active()),
            _ => false,
        };
        if !is_active {
            return;
        }
        if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() {
            state.message_draft = Some(String::new());
            state.notice = None;
        }
    }

    fn handle_subagent_preview_message_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                state.message_draft = None;
                None
            }
            (KeyCode::Enter, mods)
                if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let draft = state.message_draft.take().unwrap_or_default();
                let body = draft.trim().to_owned();
                if body.is_empty() {
                    return None;
                }
                Some(AppAction::SendSubagentMessage {
                    to: state.agent_name.clone(),
                    body,
                })
            }
            (KeyCode::Backspace, _) => {
                if let Some(draft) = state.message_draft.as_mut() {
                    draft.pop();
                }
                None
            }
            (KeyCode::Char('u'), mods) if mods == KeyModifiers::CONTROL => {
                if let Some(draft) = state.message_draft.as_mut() {
                    draft.clear();
                }
                None
            }
            _ => {
                if let Some(ch) = plain_char(key)
                    && let Some(draft) = state.message_draft.as_mut()
                {
                    draft.push(ch);
                }
                None
            }
        }
    }
}

fn map_teammate_state(state: TeammateState) -> SubagentState {
    match state {
        TeammateState::Running => SubagentState::Running(String::new()),
        TeammateState::Waiting => SubagentState::Waiting,
        TeammateState::Completed => SubagentState::Completed,
        TeammateState::Cancelled => SubagentState::Cancelled,
        TeammateState::Failed(err) => SubagentState::Failed(err),
    }
}

fn transcript_entry_bytes(entry: &TranscriptEntry) -> usize {
    match entry {
        TranscriptEntry::User(s)
        | TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Markdown(s) => s.len(),
        TranscriptEntry::ToolCall {
            id,
            name,
            arguments,
            summary,
            status,
            ..
        } => {
            let status_bytes = match status {
                ToolCallStatus::Running => 0,
                ToolCallStatus::Ok(s) | ToolCallStatus::Error(s) => s.len(),
            };
            id.len()
                + name.len()
                + arguments.len()
                + summary.as_deref().map_or(0, str::len)
                + status_bytes
        }
        TranscriptEntry::Shell {
            command, output, ..
        } => command.len() + output.len(),
    }
}

fn truncate_entry_to_bytes(entry: &mut TranscriptEntry, max_bytes: usize) {
    match entry {
        TranscriptEntry::User(s)
        | TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Markdown(s) => truncate_tail_utf8(s, max_bytes),
        TranscriptEntry::ToolCall {
            id,
            name,
            arguments,
            summary,
            status,
            ..
        } => {
            let fixed = id.len() + name.len() + summary.as_deref().map_or(0, str::len);
            let budget = max_bytes.saturating_sub(fixed);
            let args_budget = budget.min(arguments.len());
            truncate_head_utf8(arguments, args_budget);
            let status_budget = budget.saturating_sub(arguments.len());
            match status {
                ToolCallStatus::Running => {}
                ToolCallStatus::Ok(s) | ToolCallStatus::Error(s) => {
                    truncate_head_utf8(s, status_budget);
                }
            }
        }
        TranscriptEntry::Shell {
            command, output, ..
        } => {
            let output_budget = max_bytes.saturating_sub(command.len());
            truncate_tail_utf8(output, output_budget);
        }
    }
}

fn truncate_tail_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let start = s.ceil_char_boundary(s.len() - max_bytes);
    s.drain(..start);
}

fn truncate_head_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let end = s.floor_char_boundary(max_bytes);
    s.truncate(end);
}
