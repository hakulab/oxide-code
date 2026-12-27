//! Agent event, message, shell, transcript, and hint state transitions for [`App`].

use std::time::Instant;

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringOrigin};
use ox_core::compaction::has_leading_compaction_summary;
use ox_core::message::{ContentBlock, Message, MessageDisplay, Role};
use ox_core::plugin::PluginHint;
use ox_core::session::is_user_turn;
use ox_protocol::display::{ToolDisplay, sanitize_single_line};

use super::TrackedEntries;
use super::{App, AppStatus, FullscreenMode, ToolCallStatus, TranscriptEntry, UserMessage};
use crate::hints::{HINT_ID_CLEAR_INPUT, HintContext};
use crate::input::keymap::CommandId;

pub(super) enum StreamEntryUpdate {
    Streaming,
    Thinking,
    RunningTool(String),
    Unchanged,
}

struct ToolResultUpdate {
    call_id: String,
    name: String,
    content: String,
    is_error: bool,
    display: Option<serde_json::Value>,
}

impl App {
    pub fn submit_user_blocks(&mut self, content: Vec<ContentBlock>) -> Vec<Message> {
        self.submit_user_blocks_with_display(content, Vec::new(), None)
    }

    pub fn submit_user_blocks_with_display(
        &mut self,
        content: Vec<ContentBlock>,
        loaded_skills: Vec<String>,
        display_content: Option<Vec<ContentBlock>>,
    ) -> Vec<Message> {
        let mut message = Message::user_blocks(content).with_loaded_skills(loaded_skills);
        if let Some(display_content) = display_content {
            message = message.with_display(MessageDisplay::UserPrompt {
                content: display_content,
            });
        }
        self.record_submitted_user_message(message)
    }

    pub fn submit_user_message(
        &mut self,
        text: String,
        attachments: Vec<ContentBlock>,
    ) -> Vec<Message> {
        self.submit_user_message_with_skills(text, attachments, Vec::new())
    }

    pub fn submit_user_message_with_skills(
        &mut self,
        text: String,
        attachments: Vec<ContentBlock>,
        loaded_skills: Vec<String>,
    ) -> Vec<Message> {
        self.record_submitted_user_message(
            Message::user_with_attachments(text, attachments).with_loaded_skills(loaded_skills),
        )
    }

    pub fn submit_prebuilt_user_message(&mut self, message: Message) -> Vec<Message> {
        self.record_submitted_user_message(message)
    }

    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        let now = self.task_clock_now();
        let (prev_len, prev_rev) = {
            let entries = &self.active_session().transcript.entries;
            (entries.len(), entries.collection_rev())
        };
        let stream_update = {
            let entries = &mut self.active_session_mut().transcript.entries;
            apply_stream_event_to_entries(entries, event, now)
        };
        match stream_update {
            Ok(StreamEntryUpdate::Streaming) => {
                self.active_session_mut()
                    .activity
                    .set_busy(AppStatus::Streaming, now);
            }
            Ok(StreamEntryUpdate::Thinking) => {
                self.active_session_mut()
                    .activity
                    .set_busy(AppStatus::Thinking, now);
            }
            Ok(StreamEntryUpdate::RunningTool(name)) => {
                self.active_session_mut()
                    .activity
                    .set_busy(AppStatus::RunningTool(name), now);
            }
            Ok(StreamEntryUpdate::Unchanged) => {}
            Err(AgentEvent::TurnUsage(turn)) => {
                self.active_session_mut().usage.record_turn(turn);
                self.sync_live_overlay();
            }
            Err(AgentEvent::SteeringInjected { message, .. }) => {
                self.apply_steering_injected(message);
            }
            Err(AgentEvent::SteeringRejected { reason }) => {
                self.apply_steering_rejected(&reason);
            }
            Err(AgentEvent::PromptRejected { reason }) => {
                self.apply_prompt_rejected(&reason);
            }
            Err(AgentEvent::Compacting {
                attempt,
                max_attempts,
            }) => {
                self.active_session_mut().activity.set_busy(
                    AppStatus::Compacting {
                        attempt,
                        max_attempts,
                        manual: false,
                    },
                    now,
                );
            }
            Err(AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
                messages,
            }) => self.apply_compacted(
                before_messages,
                after_messages,
                summary_chars,
                trigger.as_str(),
                messages,
            ),
            Err(AgentEvent::CompactionFailed { error, attempts }) => {
                self.apply_compaction_failed(&error, attempts);
            }
            Err(AgentEvent::CompactionWarning(warning)) => {
                self.active_session_mut()
                    .transcript
                    .push_system_message(warning);
            }
            Err(AgentEvent::SessionModeChanged(mode)) => self.apply_session_mode(mode),
            Err(AgentEvent::Done {
                reason,
                turns,
                messages,
            }) => self.apply_done(&reason, turns, messages, now),
            Err(AgentEvent::Error(err)) => self.apply_error(&err, now),
            Err(
                AgentEvent::TextDelta(_)
                | AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolCallStart { .. }
                | AgentEvent::ToolProgress { .. }
                | AgentEvent::ToolResult { .. },
            ) => unreachable!("streaming events handled above"),
        }
        let transcript = &self.active_session().transcript;
        transcript.scroll.record_unread_delta(
            prev_len,
            transcript.entries.len(),
            prev_rev,
            transcript.entries.collection_rev(),
        );
    }

    fn apply_steering_injected(&mut self, message: Message) {
        self.push_user_message(message);
        self.sync_live_overlay();
    }

    fn apply_steering_rejected(&mut self, reason: &str) {
        self.active_session_mut()
            .transcript
            .push_system_message(format!("Blocked by hook: {reason}"));
        self.sync_live_overlay();
    }

    fn apply_prompt_rejected(&mut self, reason: &str) {
        self.active_session_mut()
            .transcript
            .discard_last_user_prompt();
        self.restore_pending_steering();
        self.active_session_mut().activity.clear_busy();
        self.active_session_mut()
            .transcript
            .push_system_message(format!("Blocked by hook: {reason}"));
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    fn record_submitted_user_message(&mut self, message: Message) -> Vec<Message> {
        self.push_user_message(message);
        let now = self.task_clock_now();
        let session = self.active_session_mut();
        session.activity.start_turn(now);
        session.transcript.messages.clone()
    }

    fn push_user_message(&mut self, message: Message) {
        let entry = user_message_to_transcript_entry(&message);
        let transcript = &mut self.active_session_mut().transcript;
        transcript.entries.push(entry);
        transcript.messages.push(message);
        transcript.scroll.reset();
    }

    fn apply_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger_label: &str,
        messages: Vec<Message>,
    ) {
        let now = self.task_clock_now();
        {
            let session = self.active_session_mut();
            if matches!(session.activity.status(), AppStatus::Compacting { .. }) {
                session.activity.set_busy(AppStatus::Thinking, now);
            }
            session.usage.reset_context();
        }
        if !messages.is_empty() {
            self.replace_transcript_from_messages(messages);
        }
        self.active_session_mut()
            .transcript
            .push_system_message(format!(
                "Compacted context ({trigger_label}): {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
            ));
        self.sync_live_overlay();
    }

    fn apply_compaction_failed(&mut self, error: &str, attempts: u32) {
        let now = self.task_clock_now();
        let session = self.active_session_mut();
        if matches!(session.activity.status(), AppStatus::Compacting { .. }) {
            session.activity.set_busy(AppStatus::Thinking, now);
        }
        let unit = crate::pluralize(
            usize::try_from(attempts).unwrap_or(usize::MAX),
            "attempt",
            "attempts",
        );
        session.transcript.push_system_message(format!(
            "Automatic compaction failed after {attempts} {unit}: {error}. Continuing without compacting, and automatic compaction is paused until context usage drops below the threshold or you run /compact."
        ));
    }

    fn apply_done(
        &mut self,
        reason: &AgentStopReason,
        turns: usize,
        messages: Vec<Message>,
        now: Instant,
    ) {
        finalize_running_tool_calls_on_done(&mut self.active_session_mut().transcript.entries, now);
        let focused = self.sessions.focused().clone();
        self.cancel_pending_permissions_for(&focused);
        if !(self.daemon_mode && messages.is_empty()) {
            self.active_session_mut().transcript.messages = messages;
        }
        self.restore_pending_steering();
        let session = self.active_session_mut();
        session.activity.clear_busy();
        if matches!(reason, AgentStopReason::MaxTurnsReached) {
            session
                .transcript
                .entries
                .push(TranscriptEntry::System(format!(
                    "max turns ({turns}) reached"
                )));
        }
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    fn apply_error(&mut self, err: &str, now: Instant) {
        finalize_running_tool_calls_on_error(
            &mut self.active_session_mut().transcript.entries,
            now,
            err,
        );
        let focused = self.sessions.focused().clone();
        self.cancel_pending_permissions_for(&focused);
        self.restore_pending_steering();
        let session = self.active_session_mut();
        session.activity.clear_busy();
        session
            .transcript
            .entries
            .push(TranscriptEntry::System(format!("error: {err}")));
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    /// Returns whether a standalone manual `/compact` is currently running.
    #[must_use]
    pub fn is_manual_compacting(&self) -> bool {
        matches!(
            self.active_session().activity.status(),
            AppStatus::Compacting { manual: true, .. }
        )
    }

    /// Marks the app busy while a manual `/compact` runs in the background.
    pub fn begin_manual_compaction(&mut self) {
        let now = self.task_clock_now();
        self.active_session_mut().activity.set_busy(
            AppStatus::Compacting {
                attempt: 1,
                max_attempts: 1,
                manual: true,
            },
            now,
        );
    }

    /// Returns to idle after a manual `/compact` completes or fails, yielding any queued submit
    /// unless plugins are still loading.
    pub(crate) fn finish_manual_compaction(&mut self) -> Option<super::PendingSubmit> {
        self.active_session_mut().activity.clear_busy();
        self.evaluate_hints();
        self.sync_live_overlay();
        (!self.is_loading_plugins())
            .then(|| self.active_session_mut().pending_submit.take())
            .flatten()
    }

    /// Transitions to idle, denies pending permissions for the focused session, cancels running
    /// tool calls, and appends an `"Interrupted."` notice.
    pub fn interrupt_active_turn(&mut self) {
        self.clear_pending_compact();
        if self.is_manual_compacting() {
            _ = self.cancel_pending_submit();
        }
        self.restore_pending_steering();
        self.active_session_mut().activity.clear_busy();
        let focused = self.sessions.focused().clone();
        self.cancel_pending_permissions_for(&focused);
        let now = self.task_clock_now();
        let transcript = &mut self.active_session_mut().transcript;
        cancel_running_tool_calls(&mut transcript.entries, now);
        transcript.push_system_message("Interrupted.");
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    /// Drains any unconsumed user steering messages from the active turn and restores them into
    /// the composer without overwriting existing composer text or attachments.
    pub(crate) fn restore_pending_steering(&mut self) {
        let session = self.sessions.active_mut();
        let pending = session.activity.take_pending_steering();
        let mut blocks = Vec::new();
        for msg in pending {
            if msg.origin == SteeringOrigin::PeerMail || msg.content.is_empty() {
                continue;
            }
            if !blocks.is_empty() {
                blocks.push(ContentBlock::Text {
                    text: "\n".to_owned(),
                });
            }
            blocks.extend(msg.into_display_content());
        }
        if !blocks.is_empty() {
            session
                .composer
                .prepend_blocks(blocks, &self.tui_config.glyphs);
        }
    }

    /// Replaces the model conversation history without rebuilding visible transcript entries.
    pub(crate) fn replace_messages(&mut self, messages: Vec<Message>) {
        self.active_session_mut().transcript.messages = messages;
    }

    /// Returns the message index of zero-based rewindable user turn `turn_index`.
    #[must_use]
    pub(crate) fn rewind_turn_message_index(&self, turn_index: usize) -> Option<usize> {
        let transcript = &self.active_session().transcript;
        let has_summary = transcript.has_leading_compaction_summary;
        transcript
            .messages
            .iter()
            .enumerate()
            .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
            .nth(turn_index)
            .map(|(idx, _)| idx)
    }

    /// Clears the active transcript and projects `messages` into transcript entries,
    /// rendering a leading compaction summary message as a collapsible summary card.
    pub fn replace_transcript_from_messages(&mut self, messages: Vec<Message>) {
        let has_compaction_summary = has_leading_compaction_summary(&messages);
        self.replace_transcript_from_messages_with_compaction(messages, has_compaction_summary);
    }

    /// Clears the active transcript and projects `messages` into transcript entries using an
    /// explicit `has_compaction_summary` flag (overriding automatic [`Message::compaction`]
    /// detection when callers already know whether the leading message is a compaction summary).
    pub fn replace_transcript_from_messages_with_compaction(
        &mut self,
        messages: Vec<Message>,
        has_compaction_summary: bool,
    ) {
        match self.fullscreen.as_ref() {
            Some(FullscreenMode::Rewind(_)) => self.cancel_rewind(),
            Some(FullscreenMode::EntryViewer(state))
                if matches!(state.return_to.as_deref(), Some(FullscreenMode::Rewind(_))) =>
            {
                self.close_entry_viewer();
                self.cancel_rewind();
            }
            _ => {}
        }
        self.active_session_mut()
            .transcript
            .replace_transcript_from_messages_with_compaction(messages, has_compaction_summary);
        self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
    }

    /// Refreshes the archive pointer after a head fork while preserving local transcript entries.
    pub(crate) fn refresh_leading_compaction_summary(&mut self, parent_id: &str, new_id: &str) {
        self.active_session_mut()
            .transcript
            .refresh_leading_compaction_summary(parent_id, new_id);
    }

    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.active_session_mut()
            .transcript
            .push_system_message(msg);
    }

    pub fn record_shell_result(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected: bool,
    ) {
        self.active_session_mut()
            .transcript
            .record_shell_result(command, output, exit_code, injected);
    }

    /// Hides earlier turns above a visual divider without mutating session history.
    pub fn clear_screen(&mut self, keep_turns: Option<usize>) {
        self.active_session_mut()
            .transcript
            .clear_screen(keep_turns);
    }

    /// Rewinds history to before zero-based `turn_index`, returning the removed user prompt if
    /// found.
    pub fn apply_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        let removed = self
            .active_session_mut()
            .transcript
            .rewind_before_turn(turn_index)?;
        let prompt = message_text(&removed);
        self.reset_usage_context();
        self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
        if prefill {
            self.load_composer_blocks(removed.into_display_content());
        }
        self.push_system_message(format!("rewound to before turn #{}", turn_index + 1));
        Some(prompt)
    }

    pub fn push_plugin_hint(
        &mut self,
        plugin_name: &str,
        hint: &PluginHint,
    ) -> Result<(), &'static str> {
        self.hint_engine.push_plugin_hint(plugin_name, hint)
    }

    pub fn evaluate_hints(&mut self) {
        let now_ms = u64::try_from(self.wall_clock_now_ms()).unwrap_or(0);
        let fold_chars = self.tui_config.input.paste.fold_chars;
        let fold_lines = self.tui_config.input.paste.fold_lines;
        let session = self.sessions.active();
        let turn_count = session
            .transcript
            .messages
            .iter()
            .filter(|msg| is_user_turn(msg))
            .count();
        let has_tool_error = session.transcript.entries.iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::ToolCall {
                    status: ToolCallStatus::Error(_),
                    ..
                }
            )
        });
        let has_collapsed_tools =
            session
                .transcript
                .entries
                .iter()
                .enumerate()
                .any(|(idx, entry)| {
                    matches!(entry, TranscriptEntry::ToolCall { .. })
                        && !session.transcript.expand.is_expanded(idx)
                });
        let has_long_input = session.composer.input.as_str().chars().count() >= fold_chars
            || session.composer.input.as_str().lines().count() >= fold_lines;

        let ctx = HintContext {
            turn_count,
            has_tool_error,
            has_collapsed_tools,
            has_long_input,
            now_ms,
        };

        _ = self
            .hint_engine
            .evaluate(&ctx, self.env.hint_store.as_mut());
    }

    pub(super) fn trigger_partial_line_kill_hint(&mut self) {
        let Some(seq) = self
            .keymap
            .sequences_for(CommandId::ClearInput)
            .into_iter()
            .next()
        else {
            return;
        };
        let now_ms = u64::try_from(self.wall_clock_now_ms()).unwrap_or(0);
        _ = self.hint_engine.try_activate_contextual(
            HINT_ID_CLEAR_INPUT,
            format!("Press {seq} to clear the entire input"),
            now_ms,
            self.env.hint_store.as_mut(),
        );
    }

    pub fn dismiss_active_hint(&mut self) -> bool {
        self.hint_engine
            .dismiss_active(self.env.hint_store.as_mut())
    }

    pub fn mark_hint_feature_used(&mut self, hint_id: &str) {
        _ = self
            .hint_engine
            .mark_demonstrated(hint_id, self.env.hint_store.as_mut());
    }
}

pub(super) fn apply_stream_event_to_entries(
    entries: &mut TrackedEntries,
    event: AgentEvent,
    now: Instant,
) -> Result<StreamEntryUpdate, AgentEvent> {
    match event {
        AgentEvent::TextDelta(text) => {
            if text.is_empty() {
                return Ok(StreamEntryUpdate::Unchanged);
            }
            let appended = entries.mutate_last_if(|last| {
                if let TranscriptEntry::Assistant(existing) = last {
                    existing.push_str(&text);
                    true
                } else {
                    false
                }
            });
            if !appended {
                entries.push(TranscriptEntry::Assistant(text));
            }
            Ok(StreamEntryUpdate::Streaming)
        }

        AgentEvent::ThinkingDelta(text) => {
            if text.is_empty() {
                return Ok(StreamEntryUpdate::Unchanged);
            }
            let appended = entries.mutate_last_if(|last| {
                if let TranscriptEntry::Thinking(existing) = last {
                    existing.push_str(&text);
                    true
                } else {
                    false
                }
            });
            if !appended {
                entries.push(TranscriptEntry::Thinking(text));
            }
            Ok(StreamEntryUpdate::Thinking)
        }

        AgentEvent::ToolCallStart {
            id,
            name,
            arguments,
            summary,
        } => {
            let status_name = name.clone();
            entries.push(TranscriptEntry::ToolCall {
                id,
                name,
                arguments: arguments.to_string(),
                summary,
                status: ToolCallStatus::Running(None),
                display: None,
                started_at: Some(now),
                duration: None,
            });
            Ok(StreamEntryUpdate::RunningTool(status_name))
        }

        AgentEvent::ToolProgress {
            call_id, detail, ..
        } => {
            apply_tool_progress_to_entries(entries, &call_id, &detail);
            Ok(StreamEntryUpdate::Unchanged)
        }

        AgentEvent::ToolResult {
            call_id,
            name,
            content,
            is_error,
            display,
        } => {
            apply_tool_result_to_entries(
                entries,
                ToolResultUpdate {
                    call_id,
                    name,
                    content,
                    is_error,
                    display,
                },
                now,
            );
            Ok(StreamEntryUpdate::Thinking)
        }

        other => Err(other),
    }
}

fn apply_tool_progress_to_entries(entries: &mut TrackedEntries, call_id: &str, detail: &str) {
    if let Some(clean) = sanitize_single_line(detail) {
        _ = entries.mutate_rev_find(
            |entry| {
                matches!(
                    entry,
                    TranscriptEntry::ToolCall {
                        id,
                        status: ToolCallStatus::Running(_),
                        ..
                    } if id == call_id
                )
            },
            |entry| {
                if let TranscriptEntry::ToolCall {
                    status: ToolCallStatus::Running(progress),
                    ..
                } = entry
                {
                    *progress = Some(clean);
                }
            },
        );
    }
}

fn apply_tool_result_to_entries(
    entries: &mut TrackedEntries,
    result: ToolResultUpdate,
    now: Instant,
) {
    let next_status = if result.is_error {
        ToolCallStatus::Error(result.content)
    } else {
        ToolCallStatus::Ok(result.content)
    };
    let next_display = result
        .display
        .and_then(|raw| match ToolDisplay::from_value(raw) {
            Ok(parsed) => (!parsed.is_empty()).then_some(parsed),
            Err(err) => {
                tracing::debug!(
                    tool = %result.name,
                    error = %err,
                    "ignoring invalid tool display payload"
                );
                None
            }
        });
    if let Some(idx) = entries.iter().rposition(
        |entry| matches!(entry, TranscriptEntry::ToolCall { id, .. } if id == &result.call_id),
    ) {
        _ = entries.mutate_at(idx, |entry| {
            if let TranscriptEntry::ToolCall {
                status,
                display,
                started_at,
                duration,
                ..
            } = entry
            {
                *status = next_status;
                *display = next_display;
                *duration = started_at.map(|started| now.saturating_duration_since(started));
            }
        });
    } else {
        entries.push(TranscriptEntry::ToolCall {
            id: result.call_id,
            name: result.name,
            arguments: String::new(),
            summary: None,
            status: next_status,
            display: next_display,
            started_at: None,
            duration: None,
        });
    }
}

pub(super) fn finalize_running_tool_calls_on_done(entries: &mut TrackedEntries, now: Instant) {
    finalize_running_tool_calls(entries, now, "Turn ended before tool completed");
}

pub(super) fn finalize_running_tool_calls_on_error(
    entries: &mut TrackedEntries,
    now: Instant,
    err: &str,
) {
    let reason = if err.trim().is_empty() {
        "Turn failed before tool completed"
    } else {
        err
    };
    finalize_running_tool_calls(entries, now, reason);
}

pub(super) fn cancel_running_tool_calls(entries: &mut TrackedEntries, now: Instant) {
    finalize_running_tool_calls(entries, now, ox_core::CANCELLED_BY_USER_MESSAGE);
}

fn finalize_running_tool_calls(entries: &mut TrackedEntries, now: Instant, reason: &str) {
    entries.mutate_each_if(|entry| {
        if let TranscriptEntry::ToolCall {
            status,
            started_at,
            duration,
            ..
        } = entry
            && matches!(status, ToolCallStatus::Running(_))
        {
            *status = ToolCallStatus::Error(reason.to_owned());
            *duration = started_at.map(|started| now.saturating_duration_since(started));
            true
        } else {
            false
        }
    });
}

pub(super) fn is_rewindable_user_turn(
    index: usize,
    message: &Message,
    has_leading_compaction_summary: bool,
) -> bool {
    is_user_turn(message) && !(index == 0 && has_leading_compaction_summary)
}

pub(super) fn compaction_summary_entry(message: &Message) -> TranscriptEntry {
    if let Some(meta) = message.compaction_metadata() {
        TranscriptEntry::CompactionSummary {
            summary: meta.summary.clone(),
            archived_session_id: meta.archived_session_id.clone(),
            archived_seq_range: meta.archived_seq_range,
        }
    } else {
        TranscriptEntry::CompactionSummary {
            summary: message_text(message),
            archived_session_id: None,
            archived_seq_range: None,
        }
    }
}

pub(super) fn user_message_to_transcript_entry(message: &Message) -> TranscriptEntry {
    if let Some(MessageDisplay::BackgroundNotifications { notifications }) =
        message.display_metadata()
        && !notifications.is_empty()
    {
        return TranscriptEntry::BackgroundNotification {
            notifications: notifications.clone(),
        };
    }
    TranscriptEntry::User(UserMessage::from_blocks(message.display_content()))
}

pub(super) fn non_empty_user_message_to_transcript_entry(
    message: &Message,
) -> Option<TranscriptEntry> {
    let entry = user_message_to_transcript_entry(message);
    (!matches!(&entry, TranscriptEntry::User(msg) if msg.is_empty())).then_some(entry)
}

pub(super) fn messages_to_transcript_entries(
    messages: &[Message],
    has_leading_compaction_summary: bool,
) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if idx == 0 && has_leading_compaction_summary && msg.role == Role::User {
            entries.push(compaction_summary_entry(msg));
            continue;
        }
        match msg.role {
            Role::User => {
                if let Some(entry) = non_empty_user_message_to_transcript_entry(msg) {
                    entries.push(entry);
                }
            }
            Role::Assistant => {
                let text = message_text(msg);
                if !text.is_empty() {
                    entries.push(TranscriptEntry::Assistant(text));
                }
            }
        }
    }
    entries
}

pub(super) fn message_text(message: &Message) -> String {
    UserMessage::from_blocks(message.display_content()).plain_text()
}
