//! Agent event, message, shell, transcript, and hint state transitions for [`App`].

use std::borrow::Borrow;
use std::time::Instant;

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringOrigin};
use ox_core::compaction::has_leading_compaction_summary;
use ox_core::message::{ContentBlock, Message, MessageDisplay, Role};
use ox_core::plugin::PluginHint;
use ox_core::session::is_user_turn;
use ox_protocol::display::{ToolDisplay, sanitize_single_line};

use super::TrackedEntries;
use super::{App, AppStatus, FullscreenMode, ToolCallStatus, TranscriptEntry};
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
        let prev_len = self.transcript.entries.len();
        let prev_rev = self.transcript.entries.collection_rev();
        match apply_stream_event_to_entries(&mut self.transcript.entries, event, now) {
            Ok(StreamEntryUpdate::Streaming) => self.activity.set_busy(AppStatus::Streaming),
            Ok(StreamEntryUpdate::Thinking) => self.activity.set_busy(AppStatus::Thinking),
            Ok(StreamEntryUpdate::RunningTool(name)) => {
                self.activity.set_busy(AppStatus::RunningTool(name));
            }
            Ok(StreamEntryUpdate::Unchanged) => {}
            Err(AgentEvent::TurnUsage(turn)) => {
                self.usage.record_turn(turn);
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
                self.activity.set_busy(AppStatus::Compacting {
                    attempt,
                    max_attempts,
                    manual: false,
                });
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
                self.transcript.push_system_message(warning);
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
        self.transcript.scroll.record_unread_delta(
            prev_len,
            self.transcript.entries.len(),
            prev_rev,
            self.transcript.entries.collection_rev(),
        );
    }

    fn apply_steering_injected(&mut self, message: Message) {
        self.push_user_message(message);
        self.sync_live_overlay();
    }

    fn apply_steering_rejected(&mut self, reason: &str) {
        self.transcript
            .push_system_message(format!("Blocked by hook: {reason}"));
        self.sync_live_overlay();
    }

    fn apply_prompt_rejected(&mut self, reason: &str) {
        self.transcript.discard_last_user_prompt();
        self.restore_pending_steering();
        self.activity.clear_busy();
        self.transcript
            .push_system_message(format!("Blocked by hook: {reason}"));
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    fn record_submitted_user_message(&mut self, message: Message) -> Vec<Message> {
        self.push_user_message(message);
        self.activity.start_turn();
        self.transcript.messages.clone()
    }

    fn push_user_message(&mut self, message: Message) {
        let entry = user_message_to_transcript_entry(&message);
        self.transcript.entries.push(entry);
        self.transcript.messages.push(message);
        self.transcript.scroll.reset();
    }

    fn apply_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger_label: &str,
        messages: Vec<Message>,
    ) {
        if matches!(self.activity.status(), AppStatus::Compacting { .. }) {
            self.activity.set_busy(AppStatus::Thinking);
        }
        self.usage.reset_context();
        if !messages.is_empty() {
            self.replace_transcript_from_messages(messages);
        }
        self.transcript.push_system_message(format!(
            "Compacted context ({trigger_label}): {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
        ));
        self.sync_live_overlay();
    }

    fn apply_compaction_failed(&mut self, error: &str, attempts: u32) {
        if matches!(self.activity.status(), AppStatus::Compacting { .. }) {
            self.activity.set_busy(AppStatus::Thinking);
        }
        let unit = crate::pluralize(
            usize::try_from(attempts).unwrap_or(usize::MAX),
            "attempt",
            "attempts",
        );
        self.transcript.push_system_message(format!(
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
        finalize_running_tool_calls_on_done(&mut self.transcript.entries, now);
        self.cancel_pending_permissions();
        self.transcript.messages = messages;
        self.restore_pending_steering();
        self.activity.clear_busy();
        if matches!(reason, AgentStopReason::MaxTurnsReached) {
            self.transcript
                .entries
                .push(TranscriptEntry::System(format!(
                    "max turns ({turns}) reached"
                )));
        }
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    fn apply_error(&mut self, err: &str, now: Instant) {
        finalize_running_tool_calls_on_error(&mut self.transcript.entries, now, err);
        self.cancel_pending_permissions();
        self.restore_pending_steering();
        self.activity.clear_busy();
        self.transcript
            .entries
            .push(TranscriptEntry::System(format!("error: {err}")));
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    /// Returns whether a standalone manual `/compact` is currently running.
    #[must_use]
    pub const fn is_manual_compacting(&self) -> bool {
        matches!(
            self.activity.status(),
            AppStatus::Compacting { manual: true, .. }
        )
    }

    /// Marks the app busy while a manual `/compact` runs in the background.
    pub fn begin_manual_compaction(&mut self) {
        self.activity.set_busy(AppStatus::Compacting {
            attempt: 1,
            max_attempts: 1,
            manual: true,
        });
    }

    /// Returns to idle after a manual `/compact` completes or fails, yielding any queued submit
    /// unless plugins are still loading.
    pub(crate) fn finish_manual_compaction(&mut self) -> Option<super::PendingSubmit> {
        self.activity.clear_busy();
        self.evaluate_hints();
        self.sync_live_overlay();
        (!self.is_loading_plugins())
            .then(|| self.pending_submit.take())
            .flatten()
    }

    /// Transitions to idle, denies pending permissions, cancels running tool calls, and appends
    /// an `"Interrupted."` notice.
    pub fn interrupt_active_turn(&mut self) {
        self.clear_pending_compact();
        if self.is_manual_compacting() {
            _ = self.cancel_pending_submit();
        }
        self.restore_pending_steering();
        self.activity.clear_busy();
        self.cancel_pending_permissions();
        let now = self.task_clock_now();
        cancel_running_tool_calls(&mut self.transcript.entries, now);
        self.transcript.push_system_message("Interrupted.");
        self.evaluate_hints();
        self.sync_live_overlay();
    }

    /// Drains any unconsumed user steering messages from the active turn and restores them into
    /// the composer without overwriting existing composer text or attachments.
    pub(crate) fn restore_pending_steering(&mut self) {
        let pending = self.activity.take_pending_steering();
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
            self.composer
                .prepend_blocks(blocks, &self.tui_config.glyphs);
        }
    }

    /// Replaces the model conversation history without rebuilding visible transcript entries.
    pub(crate) fn replace_messages(&mut self, messages: Vec<Message>) {
        self.transcript.messages = messages;
    }

    /// Returns the message index of zero-based rewindable user turn `turn_index`.
    #[must_use]
    pub(crate) fn rewind_turn_message_index(&self, turn_index: usize) -> Option<usize> {
        let has_summary = self.transcript.has_leading_compaction_summary;
        self.transcript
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
        self.transcript
            .replace_transcript_from_messages_with_compaction(messages, has_compaction_summary);
        self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
    }

    /// Refreshes the archive pointer after a head fork while preserving local transcript entries.
    pub(crate) fn refresh_leading_compaction_summary(&mut self, parent_id: &str, new_id: &str) {
        self.transcript
            .refresh_leading_compaction_summary(parent_id, new_id);
    }

    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.transcript.push_system_message(msg);
    }

    pub fn push_markdown_message(&mut self, msg: impl Into<String>) {
        self.transcript.push_markdown_message(msg);
    }

    pub fn record_shell_result(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected: bool,
    ) {
        self.transcript
            .record_shell_result(command, output, exit_code, injected);
    }

    /// Hides earlier turns above a visual divider without mutating session history.
    pub fn clear_screen(&mut self, keep_turns: Option<usize>) {
        self.transcript.clear_screen(keep_turns);
    }

    /// Rewinds history to before zero-based `turn_index`, returning the removed user prompt if
    /// found.
    pub fn apply_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        let removed = self.transcript.rewind_before_turn(turn_index)?;
        let prompt = message_text(&removed);
        self.reset_usage_context();
        self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
        if prefill {
            self.composer
                .load_blocks(removed.into_display_content(), &self.tui_config.glyphs);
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
        let turn_count = self
            .transcript
            .messages
            .iter()
            .filter(|msg| is_user_turn(msg))
            .count();
        let has_tool_error = self.transcript.entries.iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::ToolCall {
                    status: ToolCallStatus::Error(_),
                    ..
                }
            )
        });
        let has_collapsed_tools = self
            .transcript
            .entries
            .iter()
            .enumerate()
            .any(|(idx, entry)| {
                matches!(entry, TranscriptEntry::ToolCall { .. })
                    && !self.transcript.expand.is_expanded(idx)
            });
        let has_long_input = self.composer.input.as_str().chars().count()
            >= self.tui_config.input.paste.fold_chars
            || self.composer.input.as_str().lines().count()
                >= self.tui_config.input.paste.fold_lines;

        let ctx = HintContext {
            turn_count,
            has_tool_error,
            has_collapsed_tools,
            has_long_input,
            now_ms: u64::try_from(self.wall_clock_now_ms()).unwrap_or(0),
        };

        _ = self
            .hint_engine
            .evaluate(&ctx, self.session.hint_store.as_mut());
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
            self.session.hint_store.as_mut(),
        );
    }

    pub fn dismiss_active_hint(&mut self) -> bool {
        self.hint_engine
            .dismiss_active(self.session.hint_store.as_mut())
    }

    pub fn mark_hint_feature_used(&mut self, hint_id: &str) {
        _ = self
            .hint_engine
            .mark_demonstrated(hint_id, self.session.hint_store.as_mut());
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

pub(crate) fn format_attachment_label(media_type: &str, filename: Option<&str>) -> String {
    let media_type = crate::sanitize_body_line(media_type);
    match filename.and_then(crate::sanitize_single_line_text) {
        Some(clean) => format!("[{media_type}: {clean}]"),
        None => format!("[{media_type}]"),
    }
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
    TranscriptEntry::User(message_text(message))
}

pub(super) fn non_empty_user_message_to_transcript_entry(
    message: &Message,
) -> Option<TranscriptEntry> {
    let entry = user_message_to_transcript_entry(message);
    (!matches!(&entry, TranscriptEntry::User(text) if text.is_empty())).then_some(entry)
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
    format_blocks_inline(message.display_content(), |block| match block {
        ContentBlock::Attachment {
            media_type,
            filename,
            ..
        } => Some(format_attachment_label(media_type, filename.as_deref())),
        _ => None,
    })
}

pub(super) fn format_blocks_inline<B: Borrow<ContentBlock>>(
    blocks: impl IntoIterator<Item = B>,
    mut format_attachment: impl FnMut(B) -> Option<String>,
) -> String {
    let mut out = String::new();
    let mut prev_was_text: Option<bool> = None;
    for block in blocks {
        if let ContentBlock::Text { text } = block.borrow() {
            if text.is_empty() {
                continue;
            }
            match prev_was_text {
                Some(true) if !out.ends_with('\n') && !text.starts_with('\n') => {
                    out.push('\n');
                }
                Some(false) if !text.chars().next().is_some_and(char::is_whitespace) => {
                    out.push(' ');
                }
                _ => {}
            }
            out.push_str(text);
            prev_was_text = Some(true);
        } else if matches!(block.borrow(), ContentBlock::Attachment { .. })
            && let Some(token) = format_attachment(block)
        {
            match prev_was_text {
                Some(true) if !out.chars().next_back().is_some_and(char::is_whitespace) => {
                    out.push(' ');
                }
                Some(false) => out.push(' '),
                _ => {}
            }
            out.push_str(&token);
            prev_was_text = Some(false);
        }
    }
    out
}
