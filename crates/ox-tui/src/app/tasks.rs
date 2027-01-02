//! Unified background task state, subagent session orchestration, and task strip navigation.

mod preview;
mod record;
mod strip;

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::AgentEvent;
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::{TeamEvent, TeammateSnapshot, TeammateState};

pub use self::record::{BackgroundTaskRecord, SubagentActivity, TaskKind, format_elapsed_compact};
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
    App, AppAction, AppStatus, FocusTarget, NormalFocus, SessionTarget, SessionViewState, TaskId,
    TaskState, ToolCallStatus, TranscriptEntry, UserMessage, with_session_store,
};
use crate::input::dismiss::DismissPolicy;
use crate::sanitize_single_line_text;

impl App {
    #[must_use]
    pub fn background_tasks(&self) -> &[BackgroundTaskRecord] {
        self.tasks.records()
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
        if self
            .last_dock_layout
            .get()
            .is_some_and(|l| l.agents_docked_visible)
        {
            self.unfocus_task_strip();
            return false;
        }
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
            self.normal_focus = NormalFocus::Primary;
        }
    }

    pub fn apply_team_event(&mut self, event: TeamEvent) {
        self.apply_team_event_at(event, self.task_clock_now());
    }

    pub fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                self.insert_spawned_subagent_session(&snapshot, now);
                let (replaced, evicted) = self.tasks.apply_subagent_spawned(snapshot, now);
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
                let evicted = self
                    .tasks
                    .apply_subagent_state_change(name, model, state, turns, session_id, now);
                self.finish_task_list_mutation(None, evicted);
            }

            TeamEvent::AgentEvent { name, event } => {
                let target = SessionTarget::Subagent(name.clone());
                let turn_completed = matches!(event, AgentEvent::TurnUsage(_));
                let done_turns = match &event {
                    AgentEvent::Done { turns, .. } => Some(*turns),
                    _ => None,
                };
                self.apply_agent_event_for(&target, event);
                if let Some(session) = self.sessions.get(&target) {
                    let activity =
                        derive_subagent_activity(session.status(), &session.transcript.entries);
                    self.tasks
                        .sync_subagent_activity(&name, activity, turn_completed, done_turns);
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
            state.meta.model_display_name = Some(self.resolve_model_display_name(&snapshot.model));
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
        let resolved_display_name =
            (!model.is_empty()).then(|| self.resolve_model_display_name(model));
        if let Some(session) = self.sessions.get_mut(&target) {
            if let Some(display_name) = resolved_display_name {
                model.clone_into(&mut session.meta.model);
                session.meta.model_display_name = Some(display_name);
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

    pub(super) fn finish_task_list_mutation(
        &mut self,
        replaced: Option<&TaskId>,
        evicted: Vec<TaskId>,
    ) {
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
    /// [`ox_core::session::SessionStore`] once without duplicating in-flight live turn entries.
    pub fn focus_subagent(&mut self, name: &str) -> bool {
        let target = SessionTarget::Subagent(name.to_owned());
        if !self.sessions.contains(&target) {
            return false;
        }

        self.hydrate_subagent_session_if_needed(name, &target);
        self.unfocus_task_strip();
        self.normal_focus = NormalFocus::Primary;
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
                    session.reseed_composer_attachment_counter();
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
            KeyCode::Char('?') => {
                self.open_help_overlay(None);
                None
            }
            _ => None,
        }
    }
}

const fn is_teammate_finished(state: &TeammateState) -> bool {
    matches!(
        state,
        TeammateState::Completed | TeammateState::Cancelled | TeammateState::Failed(_)
    )
}

fn derive_subagent_activity(status: &AppStatus, entries: &[TranscriptEntry]) -> SubagentActivity {
    match status {
        AppStatus::Idle => SubagentActivity::Idle,
        AppStatus::Thinking => SubagentActivity::Thinking,
        AppStatus::Streaming => SubagentActivity::WritingResponse,
        AppStatus::Compacting { .. } => SubagentActivity::Compacting,
        AppStatus::RunningTool(fallback) => {
            let (name, detail) = entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    TranscriptEntry::ToolCall {
                        name,
                        summary,
                        status: ToolCallStatus::Running(progress),
                        ..
                    } => {
                        let detail = progress
                            .as_deref()
                            .and_then(sanitize_single_line_text)
                            .or_else(|| summary.as_deref().and_then(sanitize_single_line_text));
                        Some((name.clone(), detail))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| (fallback.clone(), None));
            SubagentActivity::RunningTool { name, detail }
        }
    }
}

#[cfg(test)]
mod tests;
