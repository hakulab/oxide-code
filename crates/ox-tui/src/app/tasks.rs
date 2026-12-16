//! Unified background task state (subagents, teammates, and plugin tasks), bounded preview
//! buffers, and strip focus.

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::plugin::{PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskStartedParams};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};

use super::events::{
    StreamEntryUpdate, apply_stream_event_to_entries, cancel_running_tool_calls, message_text,
};
use super::{
    App, AppAction, FocusTarget, FullscreenMode, NormalFocus, ScrollState, TaskId,
    TaskPreviewState, TaskState, ToolCallStatus, TranscriptEntry,
};
use crate::hints::sanitize_single_line_text;
use crate::input::keymap::CommandId;
use crate::input::overlay::handle_text_cursor_key;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::MarkdownCache;

const TASK_CANCEL_ERROR_NOTICE_KEY: &str = "task.cancel.error";
const TASK_CANCEL_ERROR_TTL: Duration = Duration::from_secs(5);

/// Maximum number of transcript entries retained in a background task's live preview buffer.
pub const MAX_TASK_PREVIEW_ENTRIES: usize = 128;

/// Maximum approximate byte budget retained in a background task's live preview buffer (128 KiB).
pub const MAX_TASK_PREVIEW_BYTES: usize = 128 * 1024;

/// Maximum finished background tasks retained in the bottom strip before evicting the oldest.
pub const MAX_FINISHED_TASKS: usize = 6;

/// Kind-specific metadata for a [`BackgroundTaskRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKind {
    /// Background subagent or persistent teammate driven by [`TeamEvent`].
    Subagent {
        /// Optional named profile used to spawn the agent.
        profile: Option<String>,
        /// Resolved human-friendly model display name (falling back to wire model identifier).
        model: String,
        /// Lifecycle policy (`OneShot` or `Persistent`).
        lifecycle: SpawnLifecycle,
        /// Cumulative number of model turns executed.
        turns: usize,
        /// Persisted session identifier when backed by a session store.
        session_id: Option<String>,
    },
    /// Background task driven by [`PluginTaskEvent`] (for example background `bash`).
    PluginTask {
        /// Short task kind identifier reported by the plugin (for example `"bash"`).
        kind: String,
        /// Optional path to the task's log or output file on disk.
        output_path: Option<PathBuf>,
        /// Optional process exit code once finished.
        exit_code: Option<i32>,
        /// Optional short terminal summary reported on completion.
        summary: Option<String>,
    },
}

/// Unified live status and bounded preview transcript for a background subagent, teammate, or
/// plugin task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskRecord {
    /// Stable task identifier.
    pub id: TaskId,
    /// Display name rendered in the strip and preview header (agent name or plugin task label).
    pub name: String,
    /// Short human-readable task description for status surfaces.
    pub description: String,
    /// Kind-specific metadata (subagent or plugin task).
    pub kind: TaskKind,
    /// Current execution state.
    pub state: TaskState,
    /// Monotonic timestamp when the task started.
    pub started_at: Instant,
    /// Monotonic timestamp when the task reached a terminal state, freezing elapsed duration.
    pub finished_at: Option<Instant>,
    /// Bounded transcript entries streamed from this task for live preview.
    pub entries: Vec<TranscriptEntry>,
    preview_bytes: usize,
    finished_seq: Option<u64>,
}

impl BackgroundTaskRecord {
    /// Builds a [`BackgroundTaskRecord`] from a [`TeammateSnapshot`].
    #[must_use]
    pub fn from_snapshot(snapshot: TeammateSnapshot) -> Self {
        Self::from_snapshot_at(snapshot, Instant::now())
    }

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
            preview_bytes: 0,
            finished_seq: None,
        }
    }

    /// Builds a [`BackgroundTaskRecord`] from a `task/started` plugin notification.
    #[must_use]
    pub fn from_plugin_started(plugin_name: String, params: TaskStartedParams) -> Self {
        Self::from_plugin_started_at(plugin_name, params, Instant::now())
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
            preview_bytes: 0,
            finished_seq: None,
        }
    }

    /// Returns `true` while this task is running or waiting for peer messages.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.state.is_active()
    }

    /// Returns `true` once this task has reached a terminal state.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.state.is_finished()
    }

    /// Returns `true` when this task is a subagent or persistent teammate.
    #[must_use]
    pub const fn is_subagent(&self) -> bool {
        matches!(self.kind, TaskKind::Subagent { .. })
    }

    /// Returns the non-empty model display name for subagents, or `None` for plugin tasks.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        match &self.kind {
            TaskKind::Subagent { model, .. } if !model.is_empty() => Some(model.as_str()),
            _ => None,
        }
    }

    /// Returns the elapsed duration at `now`, frozen at `finished_at` once the task completes.
    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.finished_at
            .unwrap_or(now)
            .saturating_duration_since(self.started_at)
    }

    /// Returns the elapsed duration using [`Instant::now`], frozen at `finished_at` once finished.
    #[must_use]
    pub fn elapsed_now(&self) -> Duration {
        self.elapsed(Instant::now())
    }

    /// Returns the approximate byte size of the retained preview transcript entries.
    #[must_use]
    pub const fn preview_bytes(&self) -> usize {
        self.preview_bytes
    }

    /// Returns a single-line live activity or latest output summary suitable for the strip.
    ///
    /// Precedence for active subagents: active tool call > latest non-empty streamed assistant
    /// text line > initial `description`.
    /// Precedence for active plugin tasks: latest non-empty stdout/stderr line > `description`.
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

    fn apply_agent_event(&mut self, event: AgentEvent) {
        match apply_stream_event_to_entries(&mut self.entries, event) {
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
                }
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
            cancel_running_tool_calls(&mut self.entries);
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
        } else {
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
        for entry in &mut self.entries {
            if let TranscriptEntry::Shell { exit_code, .. } = entry {
                *exit_code = params.exit_code;
            }
        }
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
            self.entries.drain(..excess);
        }

        let mut total_bytes: usize = self.entries.iter().map(transcript_entry_bytes).sum();
        while self.entries.len() > 1 && total_bytes > MAX_TASK_PREVIEW_BYTES {
            let removed = self.entries.remove(0);
            total_bytes = total_bytes.saturating_sub(transcript_entry_bytes(&removed));
        }

        if total_bytes > MAX_TASK_PREVIEW_BYTES
            && let Some(only) = self.entries.first_mut()
        {
            truncate_entry_to_bytes(only, MAX_TASK_PREVIEW_BYTES);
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

/// Collection of background task records and strip selection state.
#[derive(Debug, Default)]
pub(super) struct BackgroundTaskStripState {
    records: Vec<BackgroundTaskRecord>,
    selected: usize,
    next_finished_seq: u64,
    preview_markdown_caches: RefCell<Vec<MarkdownCache>>,
}

impl BackgroundTaskStripState {
    pub(super) fn records(&self) -> &[BackgroundTaskRecord] {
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
            .any(|r| matches!(r.state, TaskState::Running(_)))
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        (!self.records.is_empty()).then(|| self.selected.min(self.records.len() - 1))
    }

    pub(super) fn selected(&self) -> Option<&BackgroundTaskRecord> {
        self.selected_index().and_then(|idx| self.records.get(idx))
    }

    pub(super) fn ensure_valid_selection(&mut self) -> bool {
        if self.records.is_empty() {
            self.selected = 0;
            return false;
        }
        self.selected = self.selected.min(self.records.len() - 1);
        true
    }

    pub(super) fn select_at(&mut self, index: usize) -> bool {
        if index >= self.records.len() {
            return false;
        }
        self.selected = index;
        true
    }

    pub(super) fn select_prev(&mut self) {
        let len = self.records.len();
        if len == 0 {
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
            return;
        }
        self.selected = (self.selected + 1) % len;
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

    pub(super) fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                let mut record = BackgroundTaskRecord::from_snapshot_at(snapshot, now);
                if record.is_finished() {
                    record.finished_seq = Some(self.take_finished_seq());
                }
                if let Some(existing) = self.records.iter_mut().find(|r| r.id == record.id) {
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
                let target_id = TaskId::Subagent(name);
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return;
                };
                self.records[idx].apply_state_change(state, turns, session_id, now);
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
                let target_id = TaskId::Subagent(name);
                if let Some(record) = self.records.iter_mut().find(|r| r.id == target_id) {
                    record.apply_agent_event(event);
                }
            }
        }
    }

    pub(super) fn apply_plugin_task_event_at(&mut self, event: PluginTaskEvent, now: Instant) {
        match event {
            PluginTaskEvent::Started {
                plugin_name,
                params,
            } => {
                let record = BackgroundTaskRecord::from_plugin_started_at(plugin_name, params, now);
                if let Some(existing) = self.records.iter_mut().find(|r| r.id == record.id) {
                    *existing = record;
                } else {
                    self.records.push(record);
                }
                self.enforce_finished_retention();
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
            }

            PluginTaskEvent::Finished {
                plugin_name,
                params,
            } => {
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id.clone(),
                };
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return;
                };
                self.records[idx].apply_plugin_finished(params, now);
                if self.records[idx].finished_seq.is_none() {
                    self.records[idx].finished_seq = Some(self.take_finished_seq());
                }
                self.enforce_finished_retention();
            }
        }
    }

    const fn take_finished_seq(&mut self) -> u64 {
        self.next_finished_seq = self.next_finished_seq.saturating_add(1);
        self.next_finished_seq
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
    /// Creates a new fullscreen background task preview state focused on `task_id`.
    #[must_use]
    pub const fn new(task_id: TaskId, expanded: bool) -> Self {
        Self {
            task_id,
            scroll: ScrollState::new(),
            expanded,
            message_draft: None,
            message_cursor: 0,
            notice: None,
        }
    }

    /// Adjusts the preview transcript scroll offset (`up = true` scrolls toward older lines).
    pub fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    /// Returns the page scroll step derived from the last rendered body viewport height.
    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }
}

impl App {
    /// Returns all background task records (subagents, teammates, and plugin tasks) displayed in
    /// the bottom strip.
    #[must_use]
    pub fn background_tasks(&self) -> &[BackgroundTaskRecord] {
        self.tasks.records()
    }

    pub(crate) const fn task_preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        self.tasks.preview_markdown_caches()
    }

    /// Returns the `(index, record)` currently displayed by `state`, if still present.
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

    /// Returns the number of currently active (`Running` or `Waiting`) background tasks.
    #[must_use]
    pub fn active_task_count(&self) -> usize {
        self.tasks.active_count()
    }

    /// Returns `true` when keyboard focus is currently on the bottom background task strip.
    #[must_use]
    pub fn is_task_strip_focused(&self) -> bool {
        self.focus_target() == FocusTarget::Normal(NormalFocus::TaskStrip)
    }

    /// Returns the currently selected chip index in the background task strip, if any.
    #[must_use]
    pub fn selected_task_index(&self) -> Option<usize> {
        self.tasks.selected_index()
    }

    /// Returns the currently selected [`BackgroundTaskRecord`] in the strip, if any.
    #[must_use]
    pub fn selected_task(&self) -> Option<&BackgroundTaskRecord> {
        self.tasks.selected()
    }

    /// Moves keyboard focus from the composer into the background task strip when non-empty.
    pub fn focus_task_strip(&mut self) -> bool {
        if self.tasks.ensure_valid_selection() {
            self.normal_focus = NormalFocus::TaskStrip;
            true
        } else {
            self.unfocus_task_strip();
            false
        }
    }

    /// Moves keyboard focus to a specific chip `index` in the background task strip.
    pub fn focus_task_strip_at(&mut self, index: usize) -> bool {
        if self.tasks.select_at(index) {
            self.normal_focus = NormalFocus::TaskStrip;
            true
        } else {
            false
        }
    }

    /// Returns keyboard focus from the background task strip back to the composer.
    pub const fn unfocus_task_strip(&mut self) {
        if matches!(self.normal_focus, NormalFocus::TaskStrip) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    /// Applies a live [`TeamEvent`] from the attached [`ox_core::subagent::TeamHandle`].
    pub fn apply_team_event(&mut self, event: TeamEvent) {
        self.apply_team_event_at(event, Instant::now());
    }

    /// Applies a live [`TeamEvent`] at an explicit monotonic timestamp `now`.
    pub fn apply_team_event_at(&mut self, event: TeamEvent, now: Instant) {
        self.tasks.apply_team_event_at(event, now);
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
        }
        self.sync_task_preview_target();
    }

    /// Applies a live [`PluginTaskEvent`] from a plugin background task.
    pub fn apply_plugin_task_event(&mut self, event: PluginTaskEvent) {
        self.apply_plugin_task_event_at(event, Instant::now());
    }

    /// Applies a live [`PluginTaskEvent`] at an explicit monotonic timestamp `now`.
    pub fn apply_plugin_task_event_at(&mut self, event: PluginTaskEvent, now: Instant) {
        self.tasks.apply_plugin_task_event_at(event, now);
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
        }
        self.sync_task_preview_target();
    }

    /// Opens `FullscreenMode::TaskPreview` for the background task at `index`, syncing strip
    /// selection to that index.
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
        self.tasks.clear_preview_markdown_caches();
        self.fullscreen = Some(FullscreenMode::TaskPreview(TaskPreviewState::new(
            id,
            self.transcript.expanded || !is_subagent,
        )));
        self.last_click = None;
        true
    }

    /// Opens `FullscreenMode::TaskPreview` for the currently selected task chip.
    pub fn open_task_preview_selected(&mut self) -> bool {
        let Some(idx) = self.tasks.selected_index() else {
            return false;
        };
        self.open_task_preview(idx)
    }

    /// Closes `FullscreenMode::TaskPreview` if active.
    pub fn close_task_preview(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::TaskPreview(_))) {
            self.fullscreen = None;
            self.last_click = None;
            self.tasks.clear_preview_markdown_caches();
        }
    }

    /// Sets a transient footer notice inside an active `FullscreenMode::TaskPreview`.
    pub fn set_task_preview_notice(&mut self, notice: impl Into<String>) {
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(notice.into());
        }
    }

    /// Surfaces a task cancellation error in the active [`TaskPreviewState`] footer when open, or
    /// as a transient error pill in [`crate::notices::NoticeCenter`] otherwise.
    pub fn report_task_cancel_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(message);
        } else {
            self.notices.upsert(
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
            state.task_id.clone_from(&records[next].id);
            state.expanded = self.transcript.expanded || !records[next].is_subagent();
            state.scroll.reset();
            state.message_draft = None;
            state.message_cursor = 0;
            state.notice = None;
            _ = self.tasks.select_at(next);
            self.unfocus_task_strip();
            self.tasks.clear_preview_markdown_caches();
        }
    }

    fn sync_task_preview_target(&mut self) {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        if self.tasks.records().iter().any(|r| r.id == state.task_id) {
            return;
        }
        if let Some(fallback) = self
            .tasks
            .selected()
            .or_else(|| self.tasks.records().first())
        {
            state.task_id.clone_from(&fallback.id);
            state.expanded = self.transcript.expanded || !fallback.is_subagent();
            state.scroll.reset();
            state.message_draft = None;
            state.message_cursor = 0;
            state.notice = None;
            self.tasks.clear_preview_markdown_caches();
        } else {
            self.close_task_preview();
        }
    }

    pub(super) fn handle_task_strip_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
            self.unfocus_task_strip();
            return None;
        }
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Left if no_ctrl_alt => {
                self.tasks.select_prev();
                None
            }
            KeyCode::Right if no_ctrl_alt => {
                self.tasks.select_next();
                None
            }
            KeyCode::Enter if no_ctrl_alt => {
                _ = self.open_task_preview_selected();
                None
            }
            KeyCode::Up | KeyCode::Esc if no_ctrl_alt => {
                self.unfocus_task_strip();
                None
            }
            KeyCode::Char('x') if no_ctrl_alt => {
                if self.tasks.dismiss_selected() && self.tasks.records().is_empty() {
                    self.unfocus_task_strip();
                }
                None
            }
            KeyCode::Char('k') if no_ctrl_alt => self.tasks.selected().and_then(|record| {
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

        let composing = matches!(
            self.fullscreen,
            Some(FullscreenMode::TaskPreview(ref state)) if state.message_draft.is_some()
        );
        if composing {
            return self.handle_task_preview_message_key(key);
        }

        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                state.expanded = !state.expanded;
            }
            return None;
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                self.close_task_preview();
                None
            }
            KeyCode::Left if no_ctrl_alt => {
                self.switch_task_preview(-1);
                None
            }
            KeyCode::Right if no_ctrl_alt => {
                self.switch_task_preview(1);
                None
            }
            KeyCode::Up if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, true);
                }
                None
            }
            KeyCode::Down if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, false);
                }
                None
            }
            KeyCode::PageUp if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), true);
                }
                None
            }
            KeyCode::PageDown if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), false);
                }
                None
            }
            KeyCode::Home if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.set_offset(u16::MAX);
                }
                None
            }
            KeyCode::End if no_ctrl_alt => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.reset();
                }
                None
            }
            KeyCode::Char('k') if no_ctrl_alt => self.cancel_previewed_task(),
            KeyCode::Char('m') if no_ctrl_alt => {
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

    fn handle_task_preview_message_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                state.message_draft = None;
                state.message_cursor = 0;
                None
            }
            (KeyCode::Enter, mods)
                if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let draft = state.message_draft.take().unwrap_or_default();
                state.message_cursor = 0;
                let body = draft.trim().to_owned();
                if body.is_empty() {
                    return None;
                }
                let TaskId::Subagent(to) = &state.task_id else {
                    return None;
                };
                Some(AppAction::SendSubagentMessage {
                    to: to.clone(),
                    body,
                })
            }
            _ => {
                if let Some(draft) = state.message_draft.as_mut() {
                    state.message_cursor =
                        draft.floor_char_boundary(state.message_cursor.min(draft.len()));
                    _ = handle_text_cursor_key(draft, &mut state.message_cursor, key);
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
