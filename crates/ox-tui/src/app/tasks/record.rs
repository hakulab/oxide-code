//! Background task records, compact elapsed formatting, and bounded preview buffers.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ox_core::agent::AgentEvent;
use ox_core::message::BackgroundNotification;
use ox_core::plugin::{TaskFinalState, TaskFinishedParams, TaskStartedParams};
use ox_core::subagent::{SpawnLifecycle, TeammateSnapshot, TeammateState};

use crate::app::events::{cancel_running_tool_calls, latest_running_tool_name_excluding};
use crate::app::{TaskId, TaskState, ToolCallStatus, TrackedEntries, TranscriptEntry};
use crate::sanitize_single_line_text;

pub(in crate::app) const MAX_TASK_PREVIEW_ENTRIES: usize = 128;
pub(in crate::app) const MAX_TASK_PREVIEW_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKind {
    Subagent {
        profile: Option<String>,
        model: String,
        lifecycle: SpawnLifecycle,
        turns: usize,
        session_id: Option<String>,
        latest_assistant_line: Option<String>,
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
    pub(super) spawn_seq: u64,
    pub(super) finished_seq: Option<u64>,
}

impl BackgroundTaskRecord {
    pub(super) fn from_snapshot_at(snapshot: TeammateSnapshot, now: Instant) -> Self {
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
                latest_assistant_line: None,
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

    pub(super) fn from_plugin_started_at(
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
            (
                TaskKind::Subagent {
                    latest_assistant_line,
                    ..
                },
                TaskState::Running(activity),
            ) => {
                if let Some(clean) = sanitize_single_line_text(activity) {
                    return Some(clean);
                }
                if let Some(line) = latest_assistant_line {
                    return Some(line.clone());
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

    pub(super) fn apply_subagent_agent_event(
        &mut self,
        event: &AgentEvent,
        session_entries: Option<&[TranscriptEntry]>,
    ) {
        match event {
            AgentEvent::ToolCallStart { name, .. } => {
                self.set_running_tool_activity(Some(name));
            }
            AgentEvent::ToolResult { call_id, .. } => {
                let entries = session_entries.unwrap_or(&self.entries);
                let remaining =
                    latest_running_tool_name_excluding(entries, Some(call_id)).map(str::to_owned);
                self.set_running_tool_activity(remaining.as_deref());
            }
            AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_) => {
                self.set_running_tool_activity(None);
            }
            AgentEvent::Done { turns, .. } => {
                if let TaskKind::Subagent {
                    turns: cur_turns, ..
                } = &mut self.kind
                {
                    *cur_turns = (*cur_turns).max(*turns);
                }
            }
            _ => {}
        }
    }

    fn set_running_tool_activity(&mut self, tool_name: Option<&str>) {
        if let TaskState::Running(activity) = &mut self.state {
            match tool_name {
                Some(name) => name.clone_into(activity),
                None => activity.clear(),
            }
        }
    }

    pub(super) fn set_latest_assistant_line(&mut self, line: Option<String>) {
        if let TaskKind::Subagent {
            latest_assistant_line,
            ..
        } = &mut self.kind
        {
            *latest_assistant_line = line;
        }
    }

    pub(super) fn apply_state_change(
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

    pub(super) fn apply_plugin_output(&mut self, chunk: &str) {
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

    pub(super) fn apply_plugin_finished(&mut self, params: TaskFinishedParams, now: Instant) {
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

fn map_teammate_state(state: TeammateState) -> TaskState {
    match state {
        TeammateState::Running => TaskState::Running(String::new()),
        TeammateState::Waiting => TaskState::Waiting,
        TeammateState::Completed => TaskState::Completed,
        TeammateState::Cancelled => TaskState::Cancelled,
        TeammateState::Failed(err) => TaskState::Failed(err),
    }
}

fn latest_shell_output_line(entries: &[TranscriptEntry]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Shell { output, .. } => last_non_empty_line(output),
        _ => None,
    })
}

pub(super) fn last_non_empty_line(text: &str) -> Option<String> {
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

    use ox_core::agent::AgentEvent;
    use ox_core::client::Usage;
    use ox_core::message::{AttachmentSource, ContentBlock};
    use ox_core::plugin::TaskStartedParams;
    use ox_core::subagent::{SpawnLifecycle, TeammateSnapshot, TeammateState};

    use super::{
        BackgroundTaskRecord, transcript_entry_bytes, truncate_entry_to_bytes, truncate_head_utf8,
    };
    use crate::app::{TaskState, ToolCallStatus, TranscriptEntry, UserMessage, UserMessagePart};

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

    #[test]
    fn apply_subagent_agent_event_preserves_remaining_running_tool_in_record_entries() {
        let now = Instant::now();
        let mut record = BackgroundTaskRecord::from_snapshot_at(
            TeammateSnapshot {
                name: "worker-1".into(),
                description: "audit".into(),
                profile: None,
                model: "test-model".into(),
                reasoning_effort: None,
                context_window: None,
                usage: Usage::default(),
                lifecycle: SpawnLifecycle::OneShot,
                state: TeammateState::Running,
                turns: 0,
                session_id: None,
            },
            now,
        );
        record.entries.push(TranscriptEntry::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: String::new(),
            summary: None,
            status: ToolCallStatus::Running(None),
            display: None,
            started_at: Some(now),
            duration: None,
        });
        record.entries.push(TranscriptEntry::ToolCall {
            id: "c2".into(),
            name: "grep".into(),
            arguments: String::new(),
            summary: None,
            status: ToolCallStatus::Running(None),
            display: None,
            started_at: Some(now),
            duration: None,
        });
        record.state = TaskState::Running("grep".into());

        record.apply_subagent_agent_event(
            &AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "grep".into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
            None,
        );
        assert_eq!(record.state, TaskState::Running("read".into()));

        _ = record.entries.mutate_at(1, |entry| {
            if let TranscriptEntry::ToolCall { status, .. } = entry {
                *status = ToolCallStatus::Ok("ok".into());
            }
        });
        record.apply_subagent_agent_event(
            &AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
            None,
        );
        assert_eq!(record.state, TaskState::Running(String::new()));
    }
}
