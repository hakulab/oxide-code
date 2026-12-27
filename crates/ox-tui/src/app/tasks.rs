//! Unified background task state (subagents, teammates, and plugin tasks), bounded preview
//! buffers, and strip focus.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::mem;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::message::BackgroundNotification;
use ox_core::plugin::{PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskStartedParams};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};

use super::events::{
    StreamEntryUpdate, apply_stream_event_to_entries, cancel_running_tool_calls,
    finalize_running_tool_calls_on_error, messages_to_transcript_entries,
    non_empty_user_message_to_transcript_entry,
};
use super::{
    App, AppAction, AppStatus, ExpandState, FocusTarget, FullscreenMode, LocalNotice, NormalFocus,
    ScrollState, SessionTarget, SessionViewState, TaskId, TaskPreviewState, TaskState,
    ToolCallStatus, TrackedEntries, TranscriptEntry, with_session_store,
};
use crate::hints::HINT_ID_COLLAPSED_TOOLS;
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;
use crate::sanitize_single_line_text;

const TASK_CANCEL_ERROR_NOTICE_KEY: &str = "task.cancel.error";
const TASK_CANCEL_ERROR_TTL: Duration = Duration::from_secs(5);

pub const MAX_TASK_PREVIEW_ENTRIES: usize = 128;

pub const MAX_TASK_PREVIEW_BYTES: usize = 128 * 1024;

pub const MAX_FINISHED_TASKS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKind {
    Subagent {
        profile: Option<String>,
        model: String,
        lifecycle: SpawnLifecycle,
        turns: usize,
        session_id: Option<String>,
    },
    PluginTask {
        kind: String,
        output_path: Option<PathBuf>,
        exit_code: Option<i32>,
        summary: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskRecord {
    pub id: TaskId,
    pub name: String,
    pub description: String,
    pub kind: TaskKind,
    pub state: TaskState,
    pub started_at: Instant,
    /// Freezes elapsed duration once the task reaches a terminal state.
    pub finished_at: Option<Instant>,
    pub entries: TrackedEntries,
    evicted_entries: usize,
    preview_bytes: usize,
    spawn_seq: u64,
    finished_seq: Option<u64>,
}

impl BackgroundTaskRecord {
    pub(crate) fn from_snapshot_at(snapshot: TeammateSnapshot, now: Instant) -> Self {
        let state = map_teammate_state(snapshot.state);
        let finished_at = state.is_finished().then_some(now);
        Self {
            id: TaskId::Subagent(snapshot.name.clone()),
            name: snapshot.name,
            description: snapshot.description,
            kind: TaskKind::Subagent {
                profile: snapshot.profile,
                model: snapshot.model,
                lifecycle: snapshot.lifecycle,
                turns: snapshot.turns,
                session_id: snapshot.session_id,
            },
            state,
            started_at: now,
            finished_at,
            entries: TrackedEntries::new(),
            evicted_entries: 0,
            preview_bytes: 0,
            spawn_seq: 0,
            finished_seq: None,
        }
    }

    pub(crate) fn from_plugin_started_at(
        plugin_name: String,
        params: TaskStartedParams,
        now: Instant,
    ) -> Self {
        let name = if !params.label.trim().is_empty() {
            params.label
        } else if !params.kind.trim().is_empty() {
            params.kind.clone()
        } else {
            params.task_id.clone()
        };
        Self {
            id: TaskId::Plugin {
                plugin_name,
                task_id: params.task_id,
            },
            name,
            description: params.description.unwrap_or_default(),
            kind: TaskKind::PluginTask {
                kind: params.kind,
                output_path: params.output_path,
                exit_code: None,
                summary: None,
            },
            state: TaskState::Running(String::new()),
            started_at: now,
            finished_at: None,
            entries: TrackedEntries::new(),
            evicted_entries: 0,
            preview_bytes: 0,
            spawn_seq: 0,
            finished_seq: None,
        }
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.state.is_active()
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.state.is_finished()
    }

    #[must_use]
    pub const fn is_subagent(&self) -> bool {
        matches!(self.kind, TaskKind::Subagent { .. })
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        match &self.kind {
            TaskKind::Subagent { model, .. } if !model.is_empty() => Some(model.as_str()),
            _ => None,
        }
    }

    /// Frozen at `finished_at` once the task reaches a terminal state.
    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.finished_at
            .unwrap_or(now)
            .saturating_duration_since(self.started_at)
    }

    #[must_use]
    pub const fn evicted_entries(&self) -> usize {
        self.evicted_entries
    }

    #[must_use]
    pub const fn preview_bytes(&self) -> usize {
        self.preview_bytes
    }

    /// Active subagents prefer active tool > latest assistant line > `description`.
    /// Active plugin tasks prefer latest output line > `description`.
    #[must_use]
    pub fn live_summary(&self) -> Option<String> {
        match (&self.kind, &self.state) {
            (TaskKind::Subagent { .. }, TaskState::Running(activity)) => {
                if let Some(clean) = sanitize_single_line_text(activity) {
                    return Some(clean);
                }
                if let Some(line) = latest_assistant_line(&self.entries) {
                    return Some(line);
                }
                sanitize_single_line_text(&self.description)
            }

            (TaskKind::PluginTask { .. }, TaskState::Running(_)) => {
                if let Some(line) = latest_shell_output_line(&self.entries) {
                    return Some(line);
                }
                sanitize_single_line_text(&self.description)
            }

            (_, TaskState::Failed(err)) => sanitize_single_line_text(err),

            (TaskKind::PluginTask { summary, .. }, TaskState::Completed) => {
                summary.as_deref().and_then(sanitize_single_line_text)
            }

            _ => None,
        }
    }

    fn apply_agent_event(&mut self, event: AgentEvent, now: Instant) {
        match apply_stream_event_to_entries(&mut self.entries, event, now) {
            Ok(StreamEntryUpdate::RunningTool(tool_name)) => {
                if matches!(self.state, TaskState::Running(_)) {
                    self.state = TaskState::Running(tool_name);
                }
            }
            Ok(StreamEntryUpdate::Streaming | StreamEntryUpdate::Thinking) => {
                if let TaskState::Running(activity) = &mut self.state {
                    activity.clear();
                }
            }
            Ok(StreamEntryUpdate::Unchanged)
            | Err(
                AgentEvent::TurnUsage(_)
                | AgentEvent::Compacting { .. }
                | AgentEvent::Compacted { .. }
                | AgentEvent::CompactionFailed { .. }
                | AgentEvent::SessionModeChanged(_),
            ) => {}
            Err(AgentEvent::SteeringInjected { message, .. }) => {
                if let Some(entry) = non_empty_user_message_to_transcript_entry(&message) {
                    self.entries.push(entry);
                }
            }
            Err(
                AgentEvent::SteeringRejected { reason } | AgentEvent::PromptRejected { reason },
            ) => {
                self.entries.push(TranscriptEntry::System(format!(
                    "Blocked by hook: {reason}"
                )));
            }
            Err(AgentEvent::CompactionWarning(warning)) => {
                self.entries.push(TranscriptEntry::System(warning));
            }
            Err(AgentEvent::Done { reason, turns, .. }) => {
                if let TaskKind::Subagent {
                    turns: cur_turns, ..
                } = &mut self.kind
                {
                    *cur_turns = (*cur_turns).max(turns);
                }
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
                | AgentEvent::ToolProgress { .. }
                | AgentEvent::ToolResult { .. },
            ) => unreachable!("streaming events handled above"),
        }
        self.enforce_preview_bounds();
    }

    fn apply_state_change(
        &mut self,
        model: String,
        state: TeammateState,
        turns: usize,
        session_id: Option<String>,
        now: Instant,
    ) {
        self.state = map_teammate_state(state);
        if let TaskKind::Subagent {
            model: cur_model,
            turns: cur_turns,
            session_id: cur_session_id,
            ..
        } = &mut self.kind
        {
            *cur_model = model;
            *cur_turns = turns;
            if session_id.is_some() {
                *cur_session_id = session_id;
            }
        }
        if self.is_finished() {
            if self.finished_at.is_none() {
                self.finished_at = Some(now);
            }
            cancel_running_tool_calls(&mut self.entries, now);
            self.enforce_preview_bounds();
        } else {
            self.finished_at = None;
        }
    }

    fn apply_plugin_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let appended = self.entries.mutate_last_if(|last| {
            if let TranscriptEntry::Shell { output, .. } = last {
                output.push_str(chunk);
                true
            } else {
                false
            }
        });
        if !appended {
            self.entries.push(TranscriptEntry::Shell {
                command: self.name.clone(),
                output: chunk.to_owned(),
                exit_code: None,
                injected: true,
            });
        }
        self.enforce_preview_bounds();
    }

    fn apply_plugin_finished(&mut self, params: TaskFinishedParams, now: Instant) {
        self.state = match params.state {
            TaskFinalState::Completed => TaskState::Completed,
            TaskFinalState::Cancelled => TaskState::Cancelled,
            TaskFinalState::Failed => TaskState::Failed(params.summary.clone().unwrap_or_default()),
        };
        if self.finished_at.is_none() {
            self.finished_at = Some(now);
        }
        if let TaskKind::PluginTask {
            exit_code, summary, ..
        } = &mut self.kind
        {
            *exit_code = params.exit_code;
            summary.clone_from(&params.summary);
        }
        self.entries.mutate_each_if(|entry| {
            if let TranscriptEntry::Shell { exit_code, .. } = entry {
                *exit_code = params.exit_code;
                true
            } else {
                false
            }
        });
        if self.entries.is_empty()
            && let Some(summary) = params.summary
            && !summary.trim().is_empty()
        {
            self.entries.push(TranscriptEntry::System(summary));
        }
        self.enforce_preview_bounds();
    }

    fn enforce_preview_bounds(&mut self) {
        if self.entries.len() > MAX_TASK_PREVIEW_ENTRIES {
            let excess = self.entries.len() - MAX_TASK_PREVIEW_ENTRIES;
            self.entries.drain_prefix(excess);
            self.evicted_entries = self.evicted_entries.saturating_add(excess);
        }

        let mut total_bytes: usize = self.entries.iter().map(transcript_entry_bytes).sum();
        while self.entries.len() > 1 && total_bytes > MAX_TASK_PREVIEW_BYTES {
            let removed = self.entries.remove(0);
            self.evicted_entries = self.evicted_entries.saturating_add(1);
            total_bytes = total_bytes.saturating_sub(transcript_entry_bytes(&removed));
        }

        if total_bytes > MAX_TASK_PREVIEW_BYTES
            && let Some(new_bytes) = self.entries.mutate_at(0, |only| {
                truncate_entry_to_bytes(only, MAX_TASK_PREVIEW_BYTES);
                transcript_entry_bytes(only)
            })
        {
            // The metadata alone may exceed the budget even after trimming the body.
            if new_bytes > MAX_TASK_PREVIEW_BYTES {
                _ = self.entries.remove(0);
                self.evicted_entries = self.evicted_entries.saturating_add(1);
                total_bytes = 0;
            } else {
                total_bytes = new_bytes;
            }
        }

        self.preview_bytes = total_bytes;
    }
}

/// Formats an elapsed duration compactly (`0s`, `14s`, `2m15s`, `1h05m`).
#[must_use]
pub fn format_elapsed_compact(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m{secs:02}s")
        }
    } else {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{mins:02}m")
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FinishedTaskCounts {
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStripItem {
    Task(usize),
    FinishedGroup {
        expanded: bool,
        counts: FinishedTaskCounts,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskStripSelection {
    Task(TaskId),
    FinishedToggle,
}

#[derive(Debug, Default)]
pub(super) struct BackgroundTaskStripState {
    records: Vec<BackgroundTaskRecord>,
    selected: usize,
    finished_expanded: bool,
    next_spawn_seq: u64,
    next_finished_seq: u64,
    preview_markdown_caches: RefCell<Vec<MarkdownCache>>,
    preview_render_cache: RefCell<TranscriptRenderCache>,
}

impl BackgroundTaskStripState {
    pub(super) fn records(&self) -> &[BackgroundTaskRecord] {
        &self.records
    }

    pub(super) const fn preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.preview_markdown_caches
    }

    pub(super) const fn preview_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        &self.preview_render_cache
    }

    pub(super) fn clear_preview_caches(&self) {
        self.preview_markdown_caches.borrow_mut().clear();
        self.preview_render_cache.borrow_mut().clear();
    }

    pub(super) fn active_count(&self) -> usize {
        self.records.iter().filter(|r| r.is_active()).count()
    }

    pub(super) fn finished_counts(&self) -> FinishedTaskCounts {
        let mut counts = FinishedTaskCounts::default();
        for record in &self.records {
            match record.state {
                TaskState::Completed => counts.completed += 1,
                TaskState::Failed(_) => counts.failed += 1,
                TaskState::Cancelled => counts.cancelled += 1,
                TaskState::Running(_) | TaskState::Waiting => {}
            }
        }
        counts
    }

    pub(super) fn has_running(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.state, TaskState::Running(_)))
    }

    pub(super) fn strip_items(&self) -> Vec<TaskStripItem> {
        if !self.has_finished_group() {
            return (0..self.records.len()).map(TaskStripItem::Task).collect();
        }
        let active_count = self.active_count();
        let finished_count = self.records.len().saturating_sub(active_count);
        let extra = if self.finished_expanded {
            finished_count
        } else {
            0
        };
        let mut items = Vec::with_capacity(active_count + 1 + extra);
        items.extend((0..active_count).map(TaskStripItem::Task));
        items.push(TaskStripItem::FinishedGroup {
            expanded: self.finished_expanded,
            counts: self.finished_counts(),
        });
        if self.finished_expanded {
            items.extend((active_count..self.records.len()).map(TaskStripItem::Task));
        }
        items
    }

    pub(super) fn selected_strip_index(&self) -> Option<usize> {
        let len = self.strip_items().len();
        (len > 0).then(|| self.selected.min(len - 1))
    }

    pub(super) fn selected_strip_item(&self) -> Option<TaskStripItem> {
        let items = self.strip_items();
        if items.is_empty() {
            return None;
        }
        items.get(self.selected.min(items.len() - 1)).copied()
    }

    pub(super) fn selected_task_index(&self) -> Option<usize> {
        match self.selected_strip_item() {
            Some(TaskStripItem::Task(idx)) => Some(idx),
            Some(TaskStripItem::FinishedGroup { .. }) | None => None,
        }
    }

    pub(super) fn selected_record(&self) -> Option<&BackgroundTaskRecord> {
        self.selected_task_index()
            .and_then(|idx| self.records.get(idx))
    }

    pub(super) fn select_strip_at(&mut self, index: usize) -> bool {
        let len = self.strip_items().len();
        if index >= len {
            return false;
        }
        self.selected = index;
        true
    }

    pub(super) fn select_record(&mut self, record_idx: usize) -> bool {
        if record_idx >= self.records.len() {
            return false;
        }
        let items = self.strip_items();
        if let Some(strip_idx) = items
            .iter()
            .position(|item| *item == TaskStripItem::Task(record_idx))
        {
            self.selected = strip_idx;
            return true;
        }
        false
    }

    pub(super) fn select_prev(&mut self) -> bool {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
            return false;
        }
        self.selected = self.selected.min(len - 1);
        if self.selected == 0 {
            return false;
        }
        self.selected -= 1;
        true
    }

    pub(super) fn select_next(&mut self) {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1).min(len - 1);
    }

    pub(super) fn toggle_finished_group(&mut self) -> bool {
        self.set_finished_expanded(!self.finished_expanded)
    }

    pub(super) fn set_finished_expanded(&mut self, expanded: bool) -> bool {
        if !self.has_finished_group() {
            self.finished_expanded = false;
            return false;
        }
        if self.finished_expanded == expanded {
            return false;
        }
        let prev = self.capture_selection();
        self.finished_expanded = expanded;
        self.restore_selection(prev);
        true
    }

    pub(super) const fn is_finished_expanded(&self) -> bool {
        self.finished_expanded
    }

    pub(super) fn dismiss_selected(&mut self) -> Vec<TaskId> {
        match self.selected_strip_item() {
            Some(TaskStripItem::Task(idx)) => {
                if !self.records[idx].is_finished() {
                    return Vec::new();
                }
                let removed = self.records.remove(idx).id;
                self.normalize_finished_expanded();
                self.clamp_selection();
                vec![removed]
            }
            Some(TaskStripItem::FinishedGroup { .. }) => self.dismiss_all_finished(),
            None => Vec::new(),
        }
    }

    pub(super) fn dismiss_all_finished(&mut self) -> Vec<TaskId> {
        let mut removed = Vec::new();
        self.records.retain(|record| {
            if record.is_active() {
                true
            } else {
                removed.push(record.id.clone());
                false
            }
        });
        if removed.is_empty() {
            return removed;
        }
        self.finished_expanded = false;
        self.clamp_selection();
        removed
    }

    pub(super) fn apply_team_event_at(
        &mut self,
        event: TeamEvent,
        now: Instant,
    ) -> (Option<TaskId>, Vec<TaskId>) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                let prev = self.capture_selection();
                let mut record = BackgroundTaskRecord::from_snapshot_at(snapshot, now);
                if record.is_finished() {
                    record.finished_seq = Some(self.take_finished_seq());
                }
                let replaced = self.upsert_record(record);
                let evicted = self.sort_records_preserving_selection(prev);
                (replaced, evicted)
            }

            TeamEvent::StateChanged {
                name,
                model,
                state,
                turns,
                session_id,
            } => {
                let prev = self.capture_selection();
                let target_id = TaskId::Subagent(name);
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return (None, Vec::new());
                };
                self.records[idx].apply_state_change(model, state, turns, session_id, now);
                if self.records[idx].is_finished() {
                    if self.records[idx].finished_seq.is_none() {
                        self.records[idx].finished_seq = Some(self.take_finished_seq());
                    }
                } else {
                    self.records[idx].finished_seq = None;
                }
                let evicted = self.sort_records_preserving_selection(prev);
                (None, evicted)
            }

            TeamEvent::AgentEvent { name, event } => {
                let target_id = TaskId::Subagent(name);
                if let Some(record) = self.records.iter_mut().find(|r| r.id == target_id) {
                    record.apply_agent_event(event, now);
                }
                (None, Vec::new())
            }
            TeamEvent::TurnCost { .. } => (None, Vec::new()),
        }
    }

    pub(super) fn apply_plugin_task_event_at(
        &mut self,
        event: PluginTaskEvent,
        now: Instant,
    ) -> (Option<TaskId>, Vec<TaskId>) {
        match event {
            PluginTaskEvent::Started {
                plugin_name,
                params,
            } => {
                let prev = self.capture_selection();
                let record = BackgroundTaskRecord::from_plugin_started_at(plugin_name, params, now);
                let replaced = self.upsert_record(record);
                let evicted = self.sort_records_preserving_selection(prev);
                (replaced, evicted)
            }

            PluginTaskEvent::Output {
                plugin_name,
                params,
            } => {
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id,
                };
                if let Some(record) = self.records.iter_mut().find(|r| r.id == target_id) {
                    record.apply_plugin_output(&params.chunk);
                }
                (None, Vec::new())
            }

            PluginTaskEvent::Finished {
                plugin_name,
                params,
            } => {
                let prev = self.capture_selection();
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id.clone(),
                };
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return (None, Vec::new());
                };
                self.records[idx].apply_plugin_finished(params, now);
                if self.records[idx].finished_seq.is_none() {
                    self.records[idx].finished_seq = Some(self.take_finished_seq());
                }
                let evicted = self.sort_records_preserving_selection(prev);
                (None, evicted)
            }
        }
    }

    fn has_finished_group(&self) -> bool {
        let active_count = self.active_count();
        let finished_count = self.records.len().saturating_sub(active_count);
        finished_count > 0 && (active_count > 0 || finished_count > 1)
    }

    fn normalize_finished_expanded(&mut self) {
        if !self.has_finished_group() {
            self.finished_expanded = false;
        }
    }

    const fn take_spawn_seq(&mut self) -> u64 {
        self.next_spawn_seq = self.next_spawn_seq.saturating_add(1);
        self.next_spawn_seq
    }

    const fn take_finished_seq(&mut self) -> u64 {
        self.next_finished_seq = self.next_finished_seq.saturating_add(1);
        self.next_finished_seq
    }

    fn upsert_record(&mut self, mut record: BackgroundTaskRecord) -> Option<TaskId> {
        if let Some(existing) = self.records.iter_mut().find(|r| r.id == record.id) {
            record.spawn_seq = existing.spawn_seq;
            let replaced = mem::replace(existing, record).id;
            self.clear_preview_caches();
            Some(replaced)
        } else {
            record.spawn_seq = self.take_spawn_seq();
            self.records.push(record);
            None
        }
    }

    fn sort_records_preserving_selection(
        &mut self,
        prev: Option<TaskStripSelection>,
    ) -> Vec<TaskId> {
        self.records.sort_by(compare_task_records);
        let active_count = self.active_count();
        let max_len = active_count.saturating_add(MAX_FINISHED_TASKS);
        let evicted = if self.records.len() > max_len {
            self.records.drain(max_len..).map(|r| r.id).collect()
        } else {
            Vec::new()
        };
        self.restore_selection(prev);
        evicted
    }

    fn capture_selection(&self) -> Option<TaskStripSelection> {
        match self.selected_strip_item()? {
            TaskStripItem::Task(idx) => self
                .records
                .get(idx)
                .map(|r| TaskStripSelection::Task(r.id.clone())),
            TaskStripItem::FinishedGroup { .. } => Some(TaskStripSelection::FinishedToggle),
        }
    }

    fn restore_selection(&mut self, prev: Option<TaskStripSelection>) {
        self.normalize_finished_expanded();
        let items = self.strip_items();
        if items.is_empty() {
            self.selected = 0;
            return;
        }
        let finished_group_pos = || {
            items
                .iter()
                .position(|item| matches!(item, TaskStripItem::FinishedGroup { .. }))
        };
        match prev {
            Some(TaskStripSelection::Task(id)) => {
                if let Some(pos) = items.iter().position(
                    |item| matches!(item, TaskStripItem::Task(idx) if self.records[*idx].id == id),
                ) {
                    self.selected = pos;
                } else if self.records.iter().any(|r| r.id == id)
                    && let Some(group_pos) = finished_group_pos()
                {
                    self.selected = group_pos;
                } else {
                    self.selected = self.selected.min(items.len() - 1);
                }
            }
            Some(TaskStripSelection::FinishedToggle) => {
                if let Some(group_pos) = finished_group_pos() {
                    self.selected = group_pos;
                } else {
                    self.selected = self.selected.min(items.len() - 1);
                }
            }
            None => {
                self.selected = self.selected.min(items.len() - 1);
            }
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

fn compare_task_records(a: &BackgroundTaskRecord, b: &BackgroundTaskRecord) -> Ordering {
    const fn tier(state: &TaskState) -> u8 {
        match state {
            TaskState::Running(_) => 0,
            TaskState::Waiting => 1,
            TaskState::Failed(_) | TaskState::Completed | TaskState::Cancelled => 2,
        }
    }
    let ta = tier(&a.state);
    let tb = tier(&b.state);
    ta.cmp(&tb).then_with(|| {
        if ta < 2 {
            a.spawn_seq.cmp(&b.spawn_seq)
        } else {
            b.finished_seq
                .unwrap_or(0)
                .cmp(&a.finished_seq.unwrap_or(0))
                .then_with(|| b.spawn_seq.cmp(&a.spawn_seq))
        }
    })
}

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
                let (replaced, evicted) = self.tasks.apply_team_event_at(
                    TeamEvent::AgentEvent {
                        name,
                        event: event.clone(),
                    },
                    now,
                );
                self.apply_agent_event_for(&target, event);
                self.finish_task_list_mutation(replaced.as_ref(), evicted);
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
        state.read_only =
            is_teammate_finished(&snapshot.state) || !self.supports_subagent_messaging;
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
                    session.read_only = !self.supports_subagent_messaging;
                    if !session.activity.is_busy() {
                        session.activity.set_busy(AppStatus::Thinking, now);
                    }
                }
                TeammateState::Waiting => {
                    session.read_only = !self.supports_subagent_messaging;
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

    /// Focuses the in-place session view for subagent `name`, hydrating persisted history from
    /// [`SessionStore`] on first focus without duplicating in-flight live turn entries.
    pub fn focus_subagent(&mut self, name: &str) -> bool {
        let target = SessionTarget::Subagent(name.to_owned());
        if !self.sessions.contains(&target) {
            let Some(record) = self
                .tasks
                .records()
                .iter()
                .find(|r| matches!(&r.id, TaskId::Subagent(n) if n == name))
                .cloned()
            else {
                return false;
            };
            let now = self.task_clock_now();
            let state = self.seed_session_from_task_record(&record, now);
            _ = self.insert_session(target.clone(), state);
        }

        self.hydrate_subagent_session_if_needed(name, &target);
        self.unfocus_task_strip();
        self.normal_focus = NormalFocus::Composer;
        self.focus_session(target)
    }

    fn seed_session_from_task_record(
        &self,
        record: &BackgroundTaskRecord,
        now: Instant,
    ) -> SessionViewState {
        let (model, session_id) = match &record.kind {
            TaskKind::Subagent {
                model, session_id, ..
            } => (model.clone(), session_id.clone()),
            TaskKind::PluginTask { .. } => (String::new(), None),
        };
        let mut state = SessionViewState::new(model.clone());
        if !model.is_empty() {
            state.meta.model_display_name = Some(model);
        }
        state.meta.session_id = session_id;
        state.meta.cwd = self
            .session(&SessionTarget::Root)
            .and_then(|root| root.meta.cwd.clone());
        state.read_only = record.is_finished() || !self.supports_subagent_messaging;
        if matches!(record.state, TaskState::Running(_)) {
            state.activity.set_busy(AppStatus::Thinking, now);
        }
        if !record.entries.is_empty() {
            state
                .transcript
                .entries
                .replace_all(record.entries.iter().cloned().collect());
        }
        state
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
                        session.transcript.replace_entries_and_messages(
                            persisted_entries,
                            messages,
                            has_summary,
                            true,
                        );
                        session.live_turn_start_entry_idx = persisted_len;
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

fn map_teammate_state(state: TeammateState) -> TaskState {
    match state {
        TeammateState::Running => TaskState::Running(String::new()),
        TeammateState::Waiting => TaskState::Waiting,
        TeammateState::Completed => TaskState::Completed,
        TeammateState::Cancelled => TaskState::Cancelled,
        TeammateState::Failed(err) => TaskState::Failed(err),
    }
}

fn latest_assistant_line(entries: &[TranscriptEntry]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Assistant(text) => last_non_empty_line(text),
        _ => None,
    })
}

fn latest_shell_output_line(entries: &[TranscriptEntry]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Shell { output, .. } => last_non_empty_line(output),
        _ => None,
    })
}

fn last_non_empty_line(text: &str) -> Option<String> {
    text.lines().rev().find_map(sanitize_single_line_text)
}

fn transcript_entry_bytes(entry: &TranscriptEntry) -> usize {
    match entry {
        TranscriptEntry::User(message) => message.byte_len(),
        TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Recap { content: s } => s.len(),
        TranscriptEntry::ToolCall {
            id,
            name,
            arguments,
            summary,
            status,
            ..
        } => {
            let status_bytes = match status {
                ToolCallStatus::Running(progress) => progress.as_deref().map_or(0, str::len),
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
        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            ..
        } => summary.len() + archived_session_id.as_deref().map_or(0, str::len),
        TranscriptEntry::BackgroundNotification { notifications } => notifications
            .iter()
            .map(|item| {
                let detail = match item {
                    BackgroundNotification::Subagent(agent) => &agent.detail,
                    BackgroundNotification::Task(task) => &task.detail,
                };
                notification_metadata_bytes(item) + detail.len()
            })
            .sum(),
    }
}

fn notification_metadata_bytes(item: &BackgroundNotification) -> usize {
    match item {
        BackgroundNotification::Subagent(agent) => {
            agent.agent_name.len() + agent.description.len() + agent.summary.len()
        }
        BackgroundNotification::Task(task) => {
            task.task_id.len()
                + task.kind.len()
                + task.label.len()
                + task.output_path.as_deref().map_or(0, str::len)
        }
    }
}

fn truncate_entry_to_bytes(entry: &mut TranscriptEntry, max_bytes: usize) {
    match entry {
        TranscriptEntry::User(message) => message.truncate_to_bytes(max_bytes),
        TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Recap { content: s } => truncate_tail_utf8(s, max_bytes),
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
                ToolCallStatus::Running(None) => {}
                ToolCallStatus::Running(Some(s))
                | ToolCallStatus::Ok(s)
                | ToolCallStatus::Error(s) => {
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
        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            ..
        } => {
            let fixed = archived_session_id.as_deref().map_or(0, str::len);
            truncate_tail_utf8(summary, max_bytes.saturating_sub(fixed));
        }
        TranscriptEntry::BackgroundNotification { notifications } => {
            let fixed: usize = notifications.iter().map(notification_metadata_bytes).sum();
            let mut remaining = max_bytes.saturating_sub(fixed);
            for item in notifications {
                let detail = match item {
                    BackgroundNotification::Subagent(n) => &mut n.detail,
                    BackgroundNotification::Task(t) => &mut t.detail,
                };
                let budget = remaining.min(detail.len());
                truncate_head_utf8(detail, budget);
                remaining = remaining.saturating_sub(detail.len());
            }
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::message::{AttachmentSource, ContentBlock};
    use ox_core::plugin::{PluginTaskEvent, TaskStartedParams};
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
    use ox_core::test_support::TEST_MODEL;

    use super::super::{UserMessage, UserMessagePart};
    use super::{
        App, BackgroundTaskRecord, FullscreenMode, TaskKind, ToolCallStatus, TranscriptEntry,
        transcript_entry_bytes, truncate_entry_to_bytes, truncate_head_utf8,
    };

    #[test]
    fn from_plugin_started_falls_back_from_blank_label_to_kind_then_task_id() {
        let now = Instant::now();
        let with_kind = BackgroundTaskRecord::from_plugin_started_at(
            "demo".into(),
            TaskStartedParams {
                task_id: "task-1".into(),
                kind: "build".into(),
                label: "   ".into(),
                description: None,
                agent_id: None,
                output_path: None,
                session_id: None,
            },
            now,
        );
        assert_eq!(with_kind.name, "build");

        let with_id_fallback = BackgroundTaskRecord::from_plugin_started_at(
            "demo".into(),
            TaskStartedParams {
                task_id: "task-2".into(),
                kind: " \t ".into(),
                label: String::new(),
                description: None,
                agent_id: None,
                output_path: None,
                session_id: None,
            },
            now,
        );
        assert_eq!(with_id_fallback.name, "task-2");
    }

    #[test]
    fn team_event_max_turns_reached_surfaces_in_app_task_record() {
        let mut app = App::new(TEST_MODEL);
        app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
            name: "worker-2".into(),
            profile: None,
            model: TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            description: "run".into(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        }));
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-2".into(),
            event: AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 3,
                messages: Vec::new(),
            },
        });
        assert!(matches!(
            app.tasks.records()[0].kind,
            TaskKind::Subagent { turns: 3, .. }
        ));
        assert!(matches!(
            app.tasks.records()[0].entries.last(),
            Some(TranscriptEntry::System(msg)) if msg == "max turns (3) reached"
        ));
    }

    #[test]
    fn handle_task_preview_page_up_and_page_down_scroll_viewport() {
        let mut app = App::new(TEST_MODEL);
        app.apply_plugin_task_event(PluginTaskEvent::Started {
            plugin_name: "demo".into(),
            params: TaskStartedParams {
                task_id: "t-scroll".into(),
                kind: "shell".into(),
                label: "scroll-demo".into(),
                description: None,
                agent_id: None,
                output_path: None,
                session_id: None,
            },
        });
        assert!(app.open_task_preview(0));

        if let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() {
            state.scroll.set_viewport_height(10);
        }

        _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let after_up = match app.fullscreen() {
            Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
            other => panic!("expected TaskPreview, got {other:?}"),
        };
        assert!(after_up > 0, "PageUp should scroll upward from bottom");

        _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let after_down = match app.fullscreen() {
            Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
            other => panic!("expected TaskPreview, got {other:?}"),
        };
        assert_eq!(after_down, 0, "PageDown should scroll back toward bottom");
    }

    #[test]
    fn entry_viewer_propagates_same_id_task_replacement_to_return_preview() {
        let mut app = crate::test_support::test_app();
        app.apply_plugin_task_event(PluginTaskEvent::Started {
            plugin_name: "demo".into(),
            params: TaskStartedParams {
                task_id: "t-reuse".into(),
                kind: "shell".into(),
                label: "run-1".into(),
                description: None,
                session_id: None,
                agent_id: None,
                output_path: None,
            },
        });
        app.apply_plugin_task_event(PluginTaskEvent::Output {
            plugin_name: "demo".into(),
            params: ox_protocol::plugin::TaskOutputParams {
                task_id: "t-reuse".into(),
                stream: ox_protocol::plugin::TaskOutputStream::Stdout,
                chunk: "first run output".into(),
                session_id: None,
            },
        });
        assert!(app.open_task_preview(0));

        if let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen_mut() {
            state.scroll.set_viewport_height(10);
            state.scroll.scroll_by(5, true);
            state.expand.toggle_entry(0);
        }
        assert!(app.open_entry_viewer(crate::app::EntryViewerSource::TaskPreview, 0));

        app.apply_plugin_task_event(PluginTaskEvent::Started {
            plugin_name: "demo".into(),
            params: TaskStartedParams {
                task_id: "t-reuse".into(),
                kind: "shell".into(),
                label: "run-2".into(),
                description: None,
                session_id: None,
                agent_id: None,
                output_path: None,
            },
        });

        app.close_entry_viewer();
        let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
            panic!("expected TaskPreview after closing EntryViewer");
        };
        assert_eq!(
            state.scroll.offset(),
            0,
            "scroll must reset on same-ID replacement"
        );
        assert!(
            state.expand.is_expanded(0),
            "expand state must reset to default on same-ID replacement"
        );
    }

    #[test]
    fn entry_viewer_switches_return_preview_when_finished_task_is_evicted() {
        let mut app = crate::test_support::test_app();
        let start_and_finish = |app: &mut App, id: &str| {
            app.apply_plugin_task_event(PluginTaskEvent::Started {
                plugin_name: "demo".into(),
                params: TaskStartedParams {
                    task_id: id.into(),
                    kind: "shell".into(),
                    label: id.into(),
                    description: None,
                    session_id: None,
                    agent_id: None,
                    output_path: None,
                },
            });
            app.apply_plugin_task_event(PluginTaskEvent::Output {
                plugin_name: "demo".into(),
                params: ox_protocol::plugin::TaskOutputParams {
                    task_id: id.into(),
                    stream: ox_protocol::plugin::TaskOutputStream::Stdout,
                    chunk: format!("output for {id}"),
                    session_id: None,
                },
            });
            app.apply_plugin_task_event(PluginTaskEvent::Finished {
                plugin_name: "demo".into(),
                params: ox_protocol::plugin::TaskFinishedParams {
                    task_id: id.into(),
                    state: ox_protocol::plugin::TaskFinalState::Completed,
                    exit_code: Some(0),
                    summary: None,
                    session_id: None,
                },
            });
        };

        start_and_finish(&mut app, "t-0");
        assert!(app.open_task_preview(0));
        assert!(app.open_entry_viewer(crate::app::EntryViewerSource::TaskPreview, 0));

        for idx in 1..=super::MAX_FINISHED_TASKS {
            start_and_finish(&mut app, &format!("t-{idx}"));
        }

        app.close_entry_viewer();
        let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
            panic!("expected TaskPreview after closing EntryViewer");
        };
        assert_ne!(
            state.task_id,
            super::TaskId::Plugin {
                plugin_name: "demo".into(),
                task_id: "t-0".into(),
            },
            "evicted task must switch return_to preview to a remaining task"
        );
        assert!(
            app.tasks
                .records()
                .iter()
                .any(|record| record.id == state.task_id),
            "switched return_to preview must point to an existing task record"
        );
    }

    #[test]
    fn truncate_entry_to_bytes_and_head_utf8_preserve_multibyte_char_boundaries() {
        let mut head = "é🦀abc".to_owned();
        truncate_head_utf8(&mut head, 5);
        assert_eq!(head, "é");

        let mut assistant = TranscriptEntry::Assistant("aé🦀z".into());
        truncate_entry_to_bytes(&mut assistant, 5);
        assert_eq!(assistant, TranscriptEntry::Assistant("🦀z".into()));

        let mut tool = TranscriptEntry::ToolCall {
            id: "1".into(),
            name: "t".into(),
            arguments: "é🦀".into(),
            summary: None,
            status: ToolCallStatus::Ok("🦀ok".into()),
            display: None,
            started_at: None,
            duration: None,
        };
        truncate_entry_to_bytes(&mut tool, 8);
        match tool {
            TranscriptEntry::ToolCall {
                arguments,
                status: ToolCallStatus::Ok(out),
                ..
            } => {
                assert_eq!(arguments, "é🦀");
                assert_eq!(out, "");
            }
            other => panic!("unexpected tool entry: {other:?}"),
        }

        let mut running_tool = TranscriptEntry::ToolCall {
            id: "1".into(),
            name: "t".into(),
            arguments: "ab".into(),
            summary: None,
            status: ToolCallStatus::Running(Some("é🦀".into())),
            display: None,
            started_at: None,
            duration: None,
        };
        assert_eq!(transcript_entry_bytes(&running_tool), 10);
        truncate_entry_to_bytes(&mut running_tool, 8);
        assert_eq!(transcript_entry_bytes(&running_tool), 6);
        assert!(matches!(
            &running_tool,
            TranscriptEntry::ToolCall {
                status: ToolCallStatus::Running(Some(progress)),
                ..
            } if progress == "é"
        ));

        let mut shell = TranscriptEntry::Shell {
            command: "cmd".into(),
            output: "x🦀y".into(),
            exit_code: None,
            injected: false,
        };
        truncate_entry_to_bytes(&mut shell, 8);
        assert_eq!(
            shell,
            TranscriptEntry::Shell {
                command: "cmd".into(),
                output: "🦀y".into(),
                exit_code: None,
                injected: false,
            }
        );
    }

    #[test]
    fn user_message_truncate_to_bytes_handles_attachments_and_multibyte_boundaries() {
        let img = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("a.png".into()),
            source: AttachmentSource::Base64 {
                data: "AAAA".into(),
            },
        };

        let mut user = TranscriptEntry::User(UserMessage::from_blocks(&[
            img.clone(),
            ContentBlock::Text {
                text: "aé🦀z".into(),
            },
        ]));
        assert!(transcript_entry_bytes(&user) > 5);
        truncate_entry_to_bytes(&mut user, 5);
        assert!(transcript_entry_bytes(&user) <= 5);
        assert_eq!(user, TranscriptEntry::User("🦀z".into()));

        // Partial-excess attachment drop preserves trailing text intact.
        let mut att_drop =
            UserMessage::from_blocks(&[img.clone(), ContentBlock::Text { text: " ok".into() }]);
        assert_eq!(att_drop.byte_len(), 17);
        att_drop.truncate_to_bytes(10);
        assert_eq!(att_drop, UserMessage::from_text(" ok".into()));

        // Mid-multibyte excess rounds up via `ceil_char_boundary`, and full drain leaves empty.
        let mut multibyte = UserMessage::from_text("é🦀".into());
        multibyte.truncate_to_bytes(5);
        assert_eq!(multibyte, UserMessage::from_text("🦀".into()));
        multibyte.truncate_to_bytes(3);
        assert!(multibyte.is_empty());

        // Partial leading-text truncation keeps a surviving trailing attachment.
        let mut keep_att = UserMessage::from_blocks(&[
            ContentBlock::Text {
                text: "prefix ".into(),
            },
            img,
        ]);
        keep_att.truncate_to_bytes(17);
        assert_eq!(
            keep_att.parts(),
            &[
                UserMessagePart::Text("ix ".into()),
                UserMessagePart::Attachment {
                    media_type: "image/png".into(),
                    filename: Some("a.png".into()),
                },
            ]
        );
    }
}
