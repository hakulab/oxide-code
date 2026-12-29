//! Unified background task state (subagents, teammates, and plugin tasks), bounded preview
//! buffers, and strip focus.

mod record;
mod strip;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::AgentEvent;
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::{TeamEvent, TeammateSnapshot, TeammateState};

use self::record::last_non_empty_line;
pub use self::record::{BackgroundTaskRecord, TaskKind, format_elapsed_compact};
#[cfg(test)]
pub(super) use self::record::{MAX_TASK_PREVIEW_BYTES, MAX_TASK_PREVIEW_ENTRIES};
pub(super) use self::strip::BackgroundTaskStripState;
#[cfg(test)]
pub(super) use self::strip::MAX_FINISHED_TASKS;
pub use self::strip::{FinishedTaskCounts, TaskStripItem};
use super::events::{
    cancel_running_tool_calls, finalize_running_tool_calls_on_error, messages_to_transcript_entries,
};
use super::{
    App, AppAction, AppStatus, ExpandState, FocusTarget, FullscreenMode, LocalNotice, NormalFocus,
    ScrollState, SessionTarget, SessionViewState, TaskId, TaskPreviewState, TaskState,
    TranscriptEntry, UserMessage, with_session_store,
};
use crate::hints::HINT_ID_COLLAPSED_TOOLS;
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;

const TASK_CANCEL_ERROR_NOTICE_KEY: &str = "task.cancel.error";
const TASK_CANCEL_ERROR_TTL: Duration = Duration::from_secs(5);

impl TaskPreviewState {
    #[must_use]
    pub fn new(task_id: TaskId, expanded: bool) -> Self {
        Self {
            task_id,
            scroll: ScrollState::new(),
            expand: ExpandState::new(expanded),
            notice: None,
        }
    }

    fn reset_for(&mut self, task_id: &TaskId, expanded: bool) {
        self.task_id.clone_from(task_id);
        self.expand.set_default(expanded);
        self.scroll.reset();
        self.notice = None;
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }
}

impl App {
    #[must_use]
    pub fn background_tasks(&self) -> &[BackgroundTaskRecord] {
        self.tasks.records()
    }

    pub(crate) const fn task_preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        self.tasks.preview_markdown_caches()
    }

    pub(crate) const fn task_preview_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        self.tasks.preview_render_cache()
    }

    #[must_use]
    pub fn task_preview_record(
        &self,
        state: &TaskPreviewState,
    ) -> Option<(usize, &BackgroundTaskRecord)> {
        self.tasks
            .records()
            .iter()
            .enumerate()
            .find(|(_, record)| record.id == state.task_id)
    }

    #[must_use]
    pub fn active_task_count(&self) -> usize {
        self.tasks.active_count()
    }

    #[must_use]
    pub fn is_task_strip_focused(&self) -> bool {
        self.focus_target() == FocusTarget::Normal(NormalFocus::TaskStrip)
    }

    #[must_use]
    pub fn task_strip_items(&self) -> Vec<TaskStripItem> {
        self.tasks.strip_items()
    }

    #[must_use]
    pub fn selected_task_strip_index(&self) -> Option<usize> {
        self.tasks.selected_strip_index()
    }

    #[must_use]
    pub fn selected_task_index(&self) -> Option<usize> {
        self.tasks.selected_task_index()
    }

    pub fn toggle_finished_tasks_group(&mut self) -> bool {
        self.tasks.toggle_finished_group()
    }

    pub fn focus_task_strip(&mut self) -> bool {
        if self.tasks.select_strip_at(0) {
            self.normal_focus = NormalFocus::TaskStrip;
            true
        } else {
            self.unfocus_task_strip();
            false
        }
    }

    pub fn unfocus_task_strip(&mut self) {
        _ = self.tasks.set_finished_expanded(false);
        if matches!(self.normal_focus, NormalFocus::TaskStrip) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    pub fn apply_team_event(&mut self, event: TeamEvent) {
        self.apply_team_event_at(event, self.task_clock_now());
    }

    pub fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                self.insert_spawned_subagent_session(&snapshot, now);
                let (replaced, evicted) = self
                    .tasks
                    .apply_team_event_at(TeamEvent::Spawned(snapshot), now);
                self.finish_task_list_mutation(replaced.as_ref(), evicted);
            }

            TeamEvent::StateChanged {
                name,
                model,
                state,
                turns,
                session_id,
            } => {
                self.update_subagent_session_state(
                    &name,
                    &model,
                    &state,
                    session_id.as_deref(),
                    now,
                );
                let (replaced, evicted) = self.tasks.apply_team_event_at(
                    TeamEvent::StateChanged {
                        name,
                        model,
                        state,
                        turns,
                        session_id,
                    },
                    now,
                );
                self.finish_task_list_mutation(replaced.as_ref(), evicted);
            }

            TeamEvent::AgentEvent { name, event } => {
                let target = SessionTarget::Subagent(name.clone());
                let refresh_summary =
                    matches!(event, AgentEvent::TextDelta(_) | AgentEvent::Done { .. });
                self.tasks.apply_subagent_agent_event(&name, &event);
                self.apply_agent_event_for(&target, event);
                if refresh_summary {
                    let line = self
                        .sessions
                        .get(&target)
                        .and_then(|s| latest_assistant_line(&s.transcript.entries));
                    self.tasks.set_subagent_latest_assistant_line(&name, line);
                }
            }

            TeamEvent::TurnCost { name, cost_micros } => {
                if let Some(root) = self.sessions.get_mut(&SessionTarget::Root) {
                    root.usage.add_cost_micros(cost_micros);
                }
                if let Some(sub) = self.sessions.get_mut(&SessionTarget::Subagent(name)) {
                    sub.usage.add_cost_micros(cost_micros);
                }
            }
        }
    }

    fn insert_spawned_subagent_session(&mut self, snapshot: &TeammateSnapshot, now: Instant) {
        let target = SessionTarget::Subagent(snapshot.name.clone());
        let mut state = SessionViewState::new(snapshot.model.clone());
        if !snapshot.model.is_empty() {
            state.meta.model_display_name = Some(snapshot.model.clone());
        }
        state.meta.reasoning_effort = snapshot.reasoning_effort;
        state.meta.session_id.clone_from(&snapshot.session_id);
        state.meta.cwd = self
            .session(&SessionTarget::Root)
            .and_then(|root| root.meta.cwd.clone());
        state.usage.context_window = snapshot.context_window;
        state.usage.usage = snapshot.usage;
        state.usage.latest_context_tokens = snapshot.usage.context_fill();
        state.read_only = is_teammate_finished(&snapshot.state) || self.is_daemon_mode();
        if matches!(snapshot.state, TeammateState::Running) {
            state.activity.set_busy(AppStatus::Thinking, now);
        }
        _ = self.pending_evicted_subagents.remove(&snapshot.name);
        _ = self.insert_session(target, state);
    }

    fn update_subagent_session_state(
        &mut self,
        name: &str,
        model: &str,
        state: &TeammateState,
        session_id: Option<&str>,
        now: Instant,
    ) {
        let target = SessionTarget::Subagent(name.to_owned());
        let daemon_mode = self.is_daemon_mode();
        if let Some(session) = self.sessions.get_mut(&target) {
            if !model.is_empty() {
                model.clone_into(&mut session.meta.model);
                session.meta.model_display_name = Some(model.to_owned());
            }
            if let Some(id) = session_id {
                session.meta.session_id = Some(id.to_owned());
            }
            match state {
                TeammateState::Running => {
                    session.read_only = daemon_mode;
                    if !session.activity.is_busy() {
                        session.activity.set_busy(AppStatus::Thinking, now);
                    }
                }
                TeammateState::Waiting => {
                    session.read_only = daemon_mode;
                    session.activity.clear_busy();
                }
                TeammateState::Completed | TeammateState::Cancelled => {
                    session.activity.clear_busy();
                    session.read_only = true;
                    cancel_running_tool_calls(&mut session.transcript.entries, now);
                    session.live_turn_start_entry_idx = session.transcript.entries.len();
                }
                TeammateState::Failed(err) => {
                    session.activity.clear_busy();
                    session.read_only = true;
                    finalize_running_tool_calls_on_error(&mut session.transcript.entries, now, err);
                    let error_line = format!("error: {err}");
                    let has_trailing_error = matches!(
                        session.transcript.entries.last(),
                        Some(TranscriptEntry::System(msg)) if msg == &error_line
                    );
                    if !has_trailing_error {
                        session
                            .transcript
                            .entries
                            .push(TranscriptEntry::System(error_line));
                    }
                    session.live_turn_start_entry_idx = session.transcript.entries.len();
                }
            }
        }
        if is_teammate_finished(state) {
            self.cancel_pending_permissions_for(&target);
        }
    }

    pub fn apply_plugin_task_event(&mut self, event: PluginTaskEvent) {
        self.apply_plugin_task_event_at(event, self.task_clock_now());
    }

    pub fn apply_plugin_task_event_at(&mut self, event: PluginTaskEvent, now: Instant) {
        let (replaced, evicted) = self.tasks.apply_plugin_task_event_at(event, now);
        self.finish_task_list_mutation(replaced.as_ref(), evicted);
    }

    fn finish_task_list_mutation(&mut self, replaced: Option<&TaskId>, evicted: Vec<TaskId>) {
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
        }
        self.sync_task_preview_target(replaced);
        self.handle_evicted_tasks(evicted);
    }

    fn handle_evicted_tasks(&mut self, evicted: Vec<TaskId>) {
        for task_id in evicted {
            if let TaskId::Subagent(name) = task_id {
                let target = SessionTarget::Subagent(name.clone());
                if self.sessions.focused() == &target {
                    _ = self.pending_evicted_subagents.insert(name);
                } else {
                    _ = self.remove_session(&target);
                }
            }
        }
    }

    pub(super) fn sweep_orphaned_subagent_sessions(&mut self) {
        if self.pending_evicted_subagents.is_empty() {
            return;
        }
        let focused = self.sessions.focused().clone();
        let to_remove: Vec<String> = self
            .pending_evicted_subagents
            .iter()
            .filter(|name| SessionTarget::Subagent((*name).clone()) != focused)
            .cloned()
            .collect();
        for name in to_remove {
            _ = self.pending_evicted_subagents.remove(&name);
            _ = self.remove_session(&SessionTarget::Subagent(name));
        }
    }

    #[must_use]
    pub fn subagent_task(&self, name: &str) -> Option<&BackgroundTaskRecord> {
        self.tasks
            .records()
            .iter()
            .find(|r| matches!(&r.id, TaskId::Subagent(n) if n == name))
    }

    pub(crate) fn record_sent_subagent_message(&mut self, name: &str, body: &str) {
        let is_running = self.subagent_task(name).map_or_else(
            || {
                self.session(&SessionTarget::Subagent(name.to_owned()))
                    .is_some_and(SessionViewState::is_busy)
            },
            |record| matches!(record.state, TaskState::Running(_)),
        );
        if is_running {
            return;
        }
        let target = SessionTarget::Subagent(name.to_owned());
        if let Some(session) = self.sessions.get_mut(&target) {
            session
                .transcript
                .entries
                .push(TranscriptEntry::User(UserMessage::from_text(
                    body.to_owned(),
                )));
            session.transcript.scroll.reset();
        }
    }

    /// Focuses the in-place session view for subagent `name`, hydrating persisted history from
    /// [`ox_core::session::SessionStore`] on first focus without duplicating in-flight live turn
    /// entries.
    pub fn focus_subagent(&mut self, name: &str) -> bool {
        let target = SessionTarget::Subagent(name.to_owned());
        if !self.sessions.contains(&target) {
            return false;
        }

        self.hydrate_subagent_session_if_needed(name, &target);
        self.unfocus_task_strip();
        self.normal_focus = NormalFocus::Composer;
        self.focus_session(target)
    }

    fn hydrate_subagent_session_if_needed(&mut self, name: &str, target: &SessionTarget) {
        let needs_hydration = self
            .sessions
            .get(target)
            .is_some_and(|session| !session.hydrated_from_store);
        if !needs_hydration {
            return;
        }
        let Some(store) = self.session_store().cloned() else {
            return;
        };
        let Some(session_id) = self
            .sessions
            .get(target)
            .and_then(|session| session.session_id().map(str::to_owned))
        else {
            return;
        };

        let loaded = with_session_store(&store, |s| s.load_hydrated_active_history(&session_id));
        match loaded {
            Ok((messages, has_summary)) => {
                let Some(session) = self.sessions.get_mut(target) else {
                    return;
                };
                if !messages.is_empty() {
                    let has_summary = has_summary && !messages.is_empty();
                    let persisted_entries = messages_to_transcript_entries(&messages, has_summary);
                    let persisted_len = persisted_entries.len();
                    if session.is_busy() {
                        let tail_start = session
                            .live_turn_start_entry_idx
                            .min(session.transcript.entries.len());
                        let mut combined = persisted_entries;
                        combined.extend(session.transcript.entries[tail_start..].iter().cloned());
                        session.transcript.replace_entries_and_messages(
                            combined,
                            messages,
                            has_summary,
                            false,
                        );
                        session.live_turn_start_entry_idx = persisted_len;
                    } else {
                        let mut trailing_system: Vec<TranscriptEntry> = session
                            .transcript
                            .entries
                            .iter()
                            .rev()
                            .take_while(|entry| matches!(entry, TranscriptEntry::System(_)))
                            .cloned()
                            .collect();
                        trailing_system.reverse();
                        let mut combined = persisted_entries;
                        for entry in trailing_system {
                            if combined.last() != Some(&entry) {
                                combined.push(entry);
                            }
                        }
                        let final_len = combined.len();
                        session.transcript.replace_entries_and_messages(
                            combined,
                            messages,
                            has_summary,
                            true,
                        );
                        session.live_turn_start_entry_idx = final_len;
                    }
                }
                session.hydrated_from_store = true;
            }
            Err(err) => {
                tracing::warn!(
                    agent = %name,
                    session_id = %session_id,
                    error = %err,
                    "failed to hydrate subagent session history"
                );
            }
        }
    }

    pub fn open_or_focus_task(&mut self, index: usize) -> bool {
        let Some(record) = self.tasks.records().get(index) else {
            return false;
        };
        if let TaskId::Subagent(name) = &record.id {
            let name = name.clone();
            return self.focus_subagent(&name);
        }
        self.open_task_preview(index)
    }

    pub fn open_task_preview(&mut self, index: usize) -> bool {
        let Some(id) = self
            .tasks
            .records()
            .get(index)
            .filter(|r| !r.is_subagent())
            .map(|r| r.id.clone())
        else {
            return false;
        };
        _ = self.tasks.select_record(index);
        self.unfocus_task_strip();
        self.clear_task_preview_caches();
        let expanded = true;
        self.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState::new(
            id, expanded,
        )));
        self.last_click = None;
        true
    }

    pub fn open_task_preview_selected(&mut self) -> bool {
        let Some(idx) = self.tasks.selected_task_index() else {
            return false;
        };
        self.open_task_preview(idx)
    }

    pub fn close_task_preview(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::TaskPreview(_))) {
            _ = self.take_fullscreen();
            self.last_click = None;
            self.clear_task_preview_caches();
        }
    }

    pub fn set_task_preview_notice(&mut self, severity: NoticeSeverity, notice: impl Into<String>) {
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(LocalNotice::new(severity, notice));
        }
    }

    /// Shows in the `TaskPreview` footer when open, or as a transient notice otherwise.
    pub fn report_task_cancel_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(LocalNotice::new(NoticeSeverity::Error, message));
        } else {
            self.upsert_notice(
                Notice::new(TASK_CANCEL_ERROR_NOTICE_KEY, NoticeSeverity::Error, message)
                    .with_default_action_hint()
                    .queued_for(TASK_CANCEL_ERROR_TTL),
            );
        }
    }

    pub(super) fn switch_task_preview(&mut self, delta: isize) {
        let plugin_indices: Vec<usize> = self
            .tasks
            .records()
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| (!r.is_subagent()).then_some(idx))
            .collect();
        let len = plugin_indices.len();
        if len == 0 {
            self.close_task_preview();
            return;
        }
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        let records = self.tasks.records();
        let current = plugin_indices
            .iter()
            .position(|&idx| records[idx].id == state.task_id)
            .unwrap_or(0);
        let next_pos = if delta < 0 {
            if current == 0 { len - 1 } else { current - 1 }
        } else {
            (current + 1) % len
        };
        if next_pos != current {
            let next_idx = plugin_indices[next_pos];
            self.reset_task_preview_to_index(next_idx);
            _ = self.tasks.select_record(next_idx);
            self.unfocus_task_strip();
        }
    }

    pub(super) fn sync_task_preview_target(&mut self, replaced_task_id: Option<&TaskId>) {
        let Some(task_id) = self
            .task_preview_state_mut()
            .map(|state| state.task_id.clone())
        else {
            return;
        };
        if let Some((idx, record)) = self
            .tasks
            .records()
            .iter()
            .enumerate()
            .find(|(_, r)| r.id == task_id && !r.is_subagent())
        {
            if replaced_task_id == Some(&task_id) {
                self.reset_task_preview_to_index(idx);
            } else {
                let evicted = record.evicted_entries();
                if let Some(state) = self.task_preview_state_mut() {
                    state.expand.prune_before(evicted);
                }
            }
            return;
        }
        let fallback_idx = self
            .tasks
            .selected_task_index()
            .filter(|&idx| {
                self.tasks
                    .records()
                    .get(idx)
                    .is_some_and(|r| !r.is_subagent())
            })
            .or_else(|| self.tasks.records().iter().position(|r| !r.is_subagent()));
        if let Some(fallback_idx) = fallback_idx {
            self.reset_task_preview_to_index(fallback_idx);
        } else if let Some(FullscreenMode::EntryViewer(ev)) = self.fullscreen.as_mut() {
            ev.return_to = None;
            self.clear_task_preview_caches();
        } else {
            self.close_task_preview();
        }
    }

    fn reset_task_preview_to_index(&mut self, index: usize) {
        let Some(id) = self
            .tasks
            .records()
            .get(index)
            .filter(|r| !r.is_subagent())
            .map(|record| record.id.clone())
        else {
            self.close_task_preview();
            return;
        };
        if let Some(state) = self.task_preview_state_mut() {
            state.reset_for(&id, true);
        }
        self.clear_task_preview_caches();
    }

    fn task_preview_state_mut(&mut self) -> Option<&mut TaskPreviewState> {
        match self.fullscreen.as_mut() {
            Some(FullscreenMode::TaskPreview(state)) => Some(state),
            Some(FullscreenMode::EntryViewer(ev)) => match ev.return_to.as_deref_mut() {
                Some(FullscreenMode::TaskPreview(state)) => Some(state),
                _ => None,
            },
            _ => None,
        }
    }

    fn clear_task_preview_caches(&mut self) {
        self.tasks.clear_preview_caches();
        self.clear_copied_code_block_for(super::CodeBlockSurface::TaskPreview);
    }

    pub(super) fn handle_task_strip_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
            return None;
        }
        if DismissPolicy::EscOrQ.matches(key) {
            self.unfocus_task_strip();
            return None;
        }
        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return None;
        }

        match key.code {
            KeyCode::Up => {
                if !self.tasks.select_prev() {
                    self.unfocus_task_strip();
                }
                None
            }
            KeyCode::Down => {
                self.tasks.select_next();
                None
            }
            KeyCode::Right => {
                if matches!(
                    self.tasks.selected_strip_item(),
                    Some(TaskStripItem::FinishedGroup {
                        expanded: false,
                        ..
                    })
                ) {
                    _ = self.tasks.set_finished_expanded(true);
                }
                None
            }
            KeyCode::Left => {
                match self.tasks.selected_strip_item() {
                    Some(TaskStripItem::FinishedGroup { expanded: true, .. }) => {
                        _ = self.tasks.set_finished_expanded(false);
                    }
                    Some(TaskStripItem::Task(idx))
                        if self.tasks.records()[idx].is_finished()
                            && self.tasks.is_finished_expanded() =>
                    {
                        _ = self.tasks.set_finished_expanded(false);
                    }
                    _ => {}
                }
                None
            }
            KeyCode::Enter => {
                match self.tasks.selected_strip_item() {
                    Some(TaskStripItem::Task(idx)) => {
                        _ = self.open_or_focus_task(idx);
                    }
                    Some(TaskStripItem::FinishedGroup { .. }) => {
                        _ = self.tasks.toggle_finished_group();
                    }
                    None => {}
                }
                None
            }
            KeyCode::Char('x') => {
                let dismissed = self.tasks.dismiss_selected();
                if !dismissed.is_empty() {
                    self.handle_evicted_tasks(dismissed);
                    if self.tasks.records().is_empty() {
                        self.unfocus_task_strip();
                    }
                }
                None
            }
            KeyCode::Char('k') => self.tasks.selected_record().and_then(|record| {
                record
                    .is_active()
                    .then(|| AppAction::CancelTask(record.id.clone()))
            }),
            _ => None,
        }
    }

    pub(super) fn handle_task_preview_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
            self.close_task_preview();
            return None;
        }

        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                state.expand.toggle_all();
                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
            }
            return None;
        }

        if DismissPolicy::EscOrQ.matches(key) {
            self.close_task_preview();
            return None;
        }

        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return None;
        }

        match key.code {
            KeyCode::Left => {
                self.switch_task_preview(-1);
                None
            }
            KeyCode::Right => {
                self.switch_task_preview(1);
                None
            }
            KeyCode::Up => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, true);
                }
                None
            }
            KeyCode::Down => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, false);
                }
                None
            }
            KeyCode::PageUp => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), true);
                }
                None
            }
            KeyCode::PageDown => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), false);
                }
                None
            }
            KeyCode::Home => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.set_offset(u16::MAX);
                }
                None
            }
            KeyCode::End => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.reset();
                }
                None
            }
            KeyCode::Char('k') => self.cancel_previewed_task(),
            _ => None,
        }
    }

    pub(super) fn cancel_previewed_task(&self) -> Option<AppAction> {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() else {
            return None;
        };
        let (_, record) = self.task_preview_record(state)?;
        record
            .is_active()
            .then(|| AppAction::CancelTask(record.id.clone()))
    }
}

const fn is_teammate_finished(state: &TeammateState) -> bool {
    matches!(
        state,
        TeammateState::Completed | TeammateState::Cancelled | TeammateState::Failed(_)
    )
}

fn latest_assistant_line(entries: &[TranscriptEntry]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Assistant(text) => last_non_empty_line(text),
        _ => None,
    })
}
