//! Unified background task state (subagents, teammates, and plugin tasks), bounded preview
//! buffers, and strip focus.

use std::cell::RefCell;
use std::mem;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::plugin::{PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskStartedParams};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};

use super::events::{
    StreamEntryUpdate, apply_stream_event_to_entries, cancel_running_tool_calls, message_text,
};
use super::state::EntryRevisions;
use super::{
    App, AppAction, ExpandState, FocusTarget, FullscreenMode, NormalFocus, ScrollState, TaskId,
    TaskPreviewState, TaskState, ToolCallStatus, TranscriptEntry,
};
use crate::input::keymap::CommandId;
use crate::input::overlay::handle_text_cursor_key;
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
    pub entries: Vec<TranscriptEntry>,
    evicted_entries: usize,
    entry_revs: EntryRevisions,
    preview_bytes: usize,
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
            entries: Vec::new(),
            evicted_entries: 0,
            entry_revs: EntryRevisions::new(),
            preview_bytes: 0,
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
            entries: Vec::new(),
            evicted_entries: 0,
            entry_revs: EntryRevisions::new(),
            preview_bytes: 0,
            finished_seq: None,
        }
    }

    pub(crate) const fn entry_revs(&self) -> &EntryRevisions {
        &self.entry_revs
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
        match apply_stream_event_to_entries(&mut self.entries, &mut self.entry_revs, event, now) {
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
                let text = message_text(&message);
                if !text.is_empty() {
                    self.entries.push(TranscriptEntry::User(text));
                    self.entry_revs.push();
                }
            }
            Err(
                AgentEvent::SteeringRejected { reason } | AgentEvent::PromptRejected { reason },
            ) => {
                self.entries.push(TranscriptEntry::System(format!(
                    "Blocked by hook: {reason}"
                )));
                self.entry_revs.push();
            }
            Err(AgentEvent::CompactionWarning(warning)) => {
                self.entries.push(TranscriptEntry::System(warning));
                self.entry_revs.push();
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
                    self.entry_revs.push();
                }
            }
            Err(AgentEvent::Error(err)) => {
                self.entries
                    .push(TranscriptEntry::System(format!("error: {err}")));
                self.entry_revs.push();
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
        state: TeammateState,
        turns: usize,
        session_id: Option<String>,
        now: Instant,
    ) {
        self.state = map_teammate_state(state);
        if let TaskKind::Subagent {
            turns: cur_turns,
            session_id: cur_session_id,
            ..
        } = &mut self.kind
        {
            *cur_turns = turns;
            if session_id.is_some() {
                *cur_session_id = session_id;
            }
        }
        if self.is_finished() {
            if self.finished_at.is_none() {
                self.finished_at = Some(now);
            }
            cancel_running_tool_calls(&mut self.entries, &mut self.entry_revs, now);
            self.enforce_preview_bounds();
        } else {
            self.finished_at = None;
        }
    }

    fn apply_plugin_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if let Some(TranscriptEntry::Shell { output, .. }) = self.entries.last_mut() {
            output.push_str(chunk);
            self.entry_revs.mark_dirty(self.entries.len() - 1);
        } else {
            self.entries.push(TranscriptEntry::Shell {
                command: self.name.clone(),
                output: chunk.to_owned(),
                exit_code: None,
                injected: true,
            });
            self.entry_revs.push();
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
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if let TranscriptEntry::Shell { exit_code, .. } = entry {
                *exit_code = params.exit_code;
                self.entry_revs.mark_dirty(idx);
            }
        }
        if self.entries.is_empty()
            && let Some(summary) = params.summary
            && !summary.trim().is_empty()
        {
            self.entries.push(TranscriptEntry::System(summary));
            self.entry_revs.push();
        }
        self.enforce_preview_bounds();
    }

    fn enforce_preview_bounds(&mut self) {
        if self.entries.len() > MAX_TASK_PREVIEW_ENTRIES {
            let excess = self.entries.len() - MAX_TASK_PREVIEW_ENTRIES;
            self.entries.drain(..excess);
            self.evicted_entries = self.evicted_entries.saturating_add(excess);
            self.entry_revs.drain_prefix(excess);
        }

        let mut total_bytes: usize = self.entries.iter().map(transcript_entry_bytes).sum();
        while self.entries.len() > 1 && total_bytes > MAX_TASK_PREVIEW_BYTES {
            let removed = self.entries.remove(0);
            self.evicted_entries = self.evicted_entries.saturating_add(1);
            self.entry_revs.remove(0);
            total_bytes = total_bytes.saturating_sub(transcript_entry_bytes(&removed));
        }

        if total_bytes > MAX_TASK_PREVIEW_BYTES
            && let Some(only) = self.entries.first_mut()
        {
            truncate_entry_to_bytes(only, MAX_TASK_PREVIEW_BYTES);
            self.entry_revs.mark_dirty(0);
            total_bytes = transcript_entry_bytes(only);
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

#[derive(Debug, Default)]
pub(super) struct BackgroundTaskStripState {
    records: Vec<BackgroundTaskRecord>,
    selected: usize,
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

    pub(super) fn has_running(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.state, TaskState::Running(_)))
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        (!self.records.is_empty()).then(|| self.selected.min(self.records.len() - 1))
    }

    pub(super) fn selected(&self) -> Option<&BackgroundTaskRecord> {
        self.selected_index().and_then(|idx| self.records.get(idx))
    }

    pub(super) fn select_at(&mut self, index: usize) -> bool {
        if index >= self.records.len() {
            return false;
        }
        self.selected = index;
        true
    }

    pub(super) const fn select_prev(&mut self) -> bool {
        if self.records.is_empty() || self.selected == 0 {
            return false;
        }
        self.selected -= 1;
        true
    }

    pub(super) fn select_next(&mut self) {
        let last = self.records.len().saturating_sub(1);
        self.selected = (self.selected + 1).min(last);
    }

    pub(super) fn dismiss_selected(&mut self) -> bool {
        let Some(idx) = self.selected_index() else {
            return false;
        };
        if !self.records[idx].is_finished() {
            return false;
        }
        self.records.remove(idx);
        self.clamp_selection_after_remove(idx);
        true
    }

    pub(super) fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) -> Option<TaskId> {
        match event {
            TeamEvent::Spawned(snapshot) => {
                let mut record = BackgroundTaskRecord::from_snapshot_at(snapshot, now);
                if record.is_finished() {
                    record.finished_seq = Some(self.take_finished_seq());
                }
                let replaced = self.upsert_record(record);
                self.enforce_finished_retention();
                replaced
            }

            TeamEvent::StateChanged {
                name,
                state,
                turns,
                session_id,
            } => {
                let target_id = TaskId::Subagent(name);
                let idx = self.records.iter().position(|r| r.id == target_id)?;
                self.records[idx].apply_state_change(state, turns, session_id, now);
                if self.records[idx].is_finished() {
                    if self.records[idx].finished_seq.is_none() {
                        self.records[idx].finished_seq = Some(self.take_finished_seq());
                    }
                    self.enforce_finished_retention();
                } else {
                    self.records[idx].finished_seq = None;
                }
                None
            }

            TeamEvent::AgentEvent { name, event } => {
                let target_id = TaskId::Subagent(name);
                if let Some(record) = self.records.iter_mut().find(|r| r.id == target_id) {
                    record.apply_agent_event(event, now);
                }
                None
            }
        }
    }

    pub(super) fn apply_plugin_task_event_at(
        &mut self,
        event: PluginTaskEvent,
        now: Instant,
    ) -> Option<TaskId> {
        match event {
            PluginTaskEvent::Started {
                plugin_name,
                params,
            } => {
                let record = BackgroundTaskRecord::from_plugin_started_at(plugin_name, params, now);
                let replaced = self.upsert_record(record);
                self.enforce_finished_retention();
                replaced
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
                None
            }

            PluginTaskEvent::Finished {
                plugin_name,
                params,
            } => {
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id.clone(),
                };
                let idx = self.records.iter().position(|r| r.id == target_id)?;
                self.records[idx].apply_plugin_finished(params, now);
                if self.records[idx].finished_seq.is_none() {
                    self.records[idx].finished_seq = Some(self.take_finished_seq());
                }
                self.enforce_finished_retention();
                None
            }
        }
    }

    const fn take_finished_seq(&mut self) -> u64 {
        self.next_finished_seq = self.next_finished_seq.saturating_add(1);
        self.next_finished_seq
    }

    fn upsert_record(&mut self, record: BackgroundTaskRecord) -> Option<TaskId> {
        if let Some(existing) = self.records.iter_mut().find(|r| r.id == record.id) {
            let replaced = mem::replace(existing, record).id;
            self.clear_preview_caches();
            Some(replaced)
        } else {
            self.records.push(record);
            None
        }
    }

    fn enforce_finished_retention(&mut self) {
        let mut finished = self.records.iter().filter(|r| r.is_finished()).count();
        while finished > MAX_FINISHED_TASKS {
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
            return;
        }
        if removed_idx < self.selected {
            self.selected -= 1;
        } else if self.selected >= self.records.len() {
            self.selected = self.records.len() - 1;
        }
    }
}

impl TaskPreviewState {
    #[must_use]
    pub fn new(task_id: TaskId, expanded: bool) -> Self {
        Self {
            task_id,
            scroll: ScrollState::new(),
            expand: ExpandState::new(expanded),
            message_draft: None,
            message_cursor: 0,
            notice: None,
        }
    }

    fn reset_for(&mut self, task_id: &TaskId, expanded: bool) {
        self.task_id.clone_from(task_id);
        self.expand.set_default(expanded);
        self.scroll.reset();
        self.message_draft = None;
        self.message_cursor = 0;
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
    pub fn selected_task_index(&self) -> Option<usize> {
        self.tasks.selected_index()
    }

    pub fn focus_task_strip(&mut self) -> bool {
        if self.tasks.select_at(0) {
            self.normal_focus = NormalFocus::TaskStrip;
            true
        } else {
            self.unfocus_task_strip();
            false
        }
    }

    pub const fn unfocus_task_strip(&mut self) {
        if matches!(self.normal_focus, NormalFocus::TaskStrip) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    pub fn apply_team_event(&mut self, event: TeamEvent) {
        self.apply_team_event_at(event, self.task_clock_now());
    }

    pub fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) {
        let replaced = self.tasks.apply_team_event_at(event, now);
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
        }
        self.sync_task_preview_target(replaced.as_ref());
    }

    pub fn apply_plugin_task_event(&mut self, event: PluginTaskEvent) {
        self.apply_plugin_task_event_at(event, self.task_clock_now());
    }

    pub fn apply_plugin_task_event_at(&mut self, event: PluginTaskEvent, now: Instant) {
        let replaced = self.tasks.apply_plugin_task_event_at(event, now);
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
        }
        self.sync_task_preview_target(replaced.as_ref());
    }

    pub fn open_task_preview(&mut self, index: usize) -> bool {
        let Some((id, is_subagent)) = self
            .tasks
            .records()
            .get(index)
            .map(|r| (r.id.clone(), r.is_subagent()))
        else {
            return false;
        };
        _ = self.tasks.select_at(index);
        self.unfocus_task_strip();
        self.tasks.clear_preview_caches();
        self.clear_copied_code_block_for(super::CodeBlockSurface::TaskPreview);
        self.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState::new(
            id,
            self.transcript.expand.default_expanded() || !is_subagent,
        )));
        self.last_click = None;
        true
    }

    pub fn open_task_preview_selected(&mut self) -> bool {
        let Some(idx) = self.tasks.selected_index() else {
            return false;
        };
        self.open_task_preview(idx)
    }

    pub fn close_task_preview(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::TaskPreview(_))) {
            _ = self.take_fullscreen();
            self.last_click = None;
            self.tasks.clear_preview_caches();
            self.clear_copied_code_block_for(super::CodeBlockSurface::TaskPreview);
        }
    }

    pub fn set_task_preview_notice(&mut self, notice: impl Into<String>) {
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(notice.into());
        }
    }

    /// Shows in the `TaskPreview` footer when open, or as a transient notice otherwise.
    pub fn report_task_cancel_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(message);
        } else {
            self.upsert_notice(
                Notice::new(TASK_CANCEL_ERROR_NOTICE_KEY, NoticeSeverity::Error, message)
                    .with_default_action_hint()
                    .queued_for(TASK_CANCEL_ERROR_TTL),
            );
        }
    }

    pub(super) fn switch_task_preview(&mut self, delta: isize) {
        let records = self.tasks.records();
        let len = records.len();
        if len == 0 {
            self.close_task_preview();
            return;
        }
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        let current = records
            .iter()
            .position(|r| r.id == state.task_id)
            .unwrap_or(0);
        let next = if delta < 0 {
            if current == 0 { len - 1 } else { current - 1 }
        } else {
            (current + 1) % len
        };
        if next != current {
            self.reset_task_preview_to_index(next);
            _ = self.tasks.select_at(next);
            self.unfocus_task_strip();
        }
    }

    fn sync_task_preview_target(&mut self, replaced_task_id: Option<&TaskId>) {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        if let Some((idx, record)) = self
            .tasks
            .records()
            .iter()
            .enumerate()
            .find(|(_, r)| r.id == state.task_id)
        {
            if replaced_task_id == Some(&state.task_id) {
                self.reset_task_preview_to_index(idx);
            } else {
                state.expand.prune_before(record.evicted_entries());
            }
            return;
        }
        if let Some(fallback_idx) = self.tasks.selected_index() {
            self.reset_task_preview_to_index(fallback_idx);
        } else {
            self.close_task_preview();
        }
    }

    fn reset_task_preview_to_index(&mut self, index: usize) {
        let Some((id, is_subagent)) = self
            .tasks
            .records()
            .get(index)
            .map(|record| (record.id.clone(), record.is_subagent()))
        else {
            self.close_task_preview();
            return;
        };
        let expanded = self.transcript.expand.default_expanded() || !is_subagent;
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.reset_for(&id, expanded);
        }
        self.tasks.clear_preview_caches();
        self.clear_copied_code_block_for(super::CodeBlockSurface::TaskPreview);
    }

    pub(super) fn handle_task_strip_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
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
            KeyCode::Enter => {
                _ = self.open_task_preview_selected();
                None
            }
            KeyCode::Esc => {
                self.unfocus_task_strip();
                None
            }
            KeyCode::Char('x') => {
                if self.tasks.dismiss_selected() && self.tasks.records().is_empty() {
                    self.unfocus_task_strip();
                }
                None
            }
            KeyCode::Char('k') => self.tasks.selected().and_then(|record| {
                record
                    .is_active()
                    .then(|| AppAction::CancelTask(record.id.clone()))
            }),
            _ => None,
        }
    }

    pub(super) fn handle_task_preview_key(
        &mut self,
        key: KeyEvent,
        now: Instant,
    ) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
            self.close_task_preview();
            return None;
        }

        let composing = matches!(
            self.fullscreen,
            Some(FullscreenMode::TaskPreview(ref state)) if state.message_draft.is_some()
        );
        if composing {
            return self.handle_task_preview_message_key(key, now);
        }

        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                state.expand.toggle_all();
            }
            return None;
        }

        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return None;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.close_task_preview();
                None
            }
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
            KeyCode::Char('m') => {
                self.start_task_preview_message();
                None
            }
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

    pub(super) fn start_task_preview_message(&mut self) {
        let can_message = match self.fullscreen.as_ref() {
            Some(FullscreenMode::TaskPreview(state)) => self
                .task_preview_record(state)
                .is_some_and(|(_, record)| record.is_active() && record.is_subagent()),
            _ => false,
        };
        if !can_message {
            return;
        }
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.message_draft = Some(String::new());
            state.message_cursor = 0;
            state.notice = None;
        }
    }

    fn handle_task_preview_message_key(
        &mut self,
        key: KeyEvent,
        now: Instant,
    ) -> Option<AppAction> {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                state.message_draft = None;
                state.message_cursor = 0;
                None
            }
            (KeyCode::Enter, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                let draft = state.message_draft.take().unwrap_or_default();
                state.message_cursor = 0;
                let body = draft.trim().to_owned();
                if body.is_empty() {
                    return None;
                }
                let TaskId::Subagent(to) = &state.task_id else {
                    return None;
                };
                self.activity.clear_typing();
                Some(AppAction::SendSubagentMessage {
                    to: to.clone(),
                    body,
                })
            }
            _ => {
                if let Some(draft) = state.message_draft.as_mut()
                    && handle_text_cursor_key(draft, &mut state.message_cursor, key)
                {
                    self.activity.record_typing(now);
                }
                None
            }
        }
    }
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
        TranscriptEntry::User(s)
        | TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Markdown(s)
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
    }
}

fn truncate_entry_to_bytes(entry: &mut TranscriptEntry, max_bytes: usize) {
    match entry {
        TranscriptEntry::User(s)
        | TranscriptEntry::Thinking(s)
        | TranscriptEntry::Assistant(s)
        | TranscriptEntry::System(s)
        | TranscriptEntry::Markdown(s)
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
    use ox_core::plugin::{PluginTaskEvent, TaskStartedParams};
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
    use ox_core::test_support::TEST_MODEL;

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
            },
        });
        assert!(app.open_task_preview(0));

        if let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() {
            state.scroll.set_viewport_height(10);
        }

        let now = app.task_clock_now();
        _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), now);
        let after_up = match app.fullscreen() {
            Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
            other => panic!("expected TaskPreview, got {other:?}"),
        };
        assert!(after_up > 0, "PageUp should scroll upward from bottom");

        _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), now);
        let after_down = match app.fullscreen() {
            Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
            other => panic!("expected TaskPreview, got {other:?}"),
        };
        assert_eq!(after_down, 0, "PageDown should scroll back toward bottom");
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
}
