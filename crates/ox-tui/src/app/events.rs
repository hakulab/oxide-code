//! Agent event, message, shell, transcript, and hint state transitions for [`App`].

use std::time::Instant;

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringOrigin};
use ox_core::compaction::has_leading_compaction_summary;
use ox_core::message::{
    ContentBlock, Message, MessageDisplay, Role, format_server_tool_result,
    format_server_tool_summary, render_text_with_citations,
};
use ox_core::plugin::PluginHint;
use ox_core::session::is_user_turn;
use ox_protocol::display::{ToolDisplay, sanitize_single_line};

use super::TrackedEntries;
use super::{
    App, AppStatus, FullscreenMode, SessionTarget, ToolCallStatus, TranscriptEntry, UserMessage,
};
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

struct CompactedUpdate {
    before_messages: usize,
    after_messages: usize,
    summary_chars: usize,
    trigger_label: &'static str,
    messages: Vec<Message>,
}

impl App {
    pub fn submit_user_blocks(&mut self, content: Vec<ContentBlock>) -> Vec<Message> {
        self.submit_user_blocks_with_display(content, Vec::new(), None)
    }

    pub fn submit_user_blocks_with_display(
        &mut self,
        content: Vec<ContentBlock>,
        context_tags: Vec<String>,
        display_content: Option<Vec<ContentBlock>>,
    ) -> Vec<Message> {
        let mut message = Message::user_blocks(content).with_context_tags(context_tags);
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
        self.record_submitted_user_message(Message::user_with_attachments(text, attachments))
    }

    pub fn submit_prebuilt_user_message(&mut self, message: Message) -> Vec<Message> {
        self.record_submitted_user_message(message)
    }

    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        self.apply_agent_event_for(&SessionTarget::Root, event);
    }

    pub fn apply_agent_event_for(&mut self, target: &SessionTarget, event: AgentEvent) {
        let is_focused = self.sessions.focused() == target;
        let marks_unread = !is_focused
            && matches!(
                event,
                AgentEvent::TextDelta(_)
                    | AgentEvent::ToolResult { .. }
                    | AgentEvent::ServerToolResult { .. }
                    | AgentEvent::Done { .. }
                    | AgentEvent::Error(_)
            );
        let now = self.task_clock_now();
        let (prev_len, prev_rev, stream_update) = {
            let Some(session) = self.sessions.get_mut(target) else {
                return;
            };
            if marks_unread {
                session.mark_unread();
            }
            let prev_len = session.transcript.entries.len();
            let prev_rev = session.transcript.entries.collection_rev();
            let stream_update = apply_stream_event_to_entries(
                &mut session.transcript.entries,
                &mut session.transcript.pending_citations,
                event,
                now,
            );
            match &stream_update {
                Ok(StreamEntryUpdate::Streaming) => {
                    session.activity.set_busy(AppStatus::Streaming, now);
                }
                Ok(StreamEntryUpdate::Thinking) => {
                    session.activity.set_busy(AppStatus::Thinking, now);
                }
                Ok(StreamEntryUpdate::RunningTool(name)) => {
                    session
                        .activity
                        .set_busy(AppStatus::RunningTool(name.clone()), now);
                }
                Ok(StreamEntryUpdate::Unchanged) | Err(_) => {}
            }
            (prev_len, prev_rev, stream_update)
        };
        if let Err(non_stream) = stream_update {
            self.apply_non_stream_agent_event_for(target, non_stream, now, is_focused);
        }
        if let Some(session) = self.sessions.get(target) {
            session.transcript.scroll.record_unread_delta(
                prev_len,
                session.transcript.entries.len(),
                prev_rev,
                session.transcript.entries.collection_rev(),
            );
        }
    }

    fn apply_non_stream_agent_event_for(
        &mut self,
        target: &SessionTarget,
        event: AgentEvent,
        now: Instant,
        is_focused: bool,
    ) {
        match event {
            AgentEvent::TurnUsage(turn) => {
                self.sessions
                    .get_mut(target)
                    .expect("target session exists")
                    .usage
                    .record_turn(turn);
                if is_focused {
                    self.sync_live_overlay();
                }
            }
            AgentEvent::SteeringInjected { message, .. } => {
                self.apply_steering_injected_for(target, message, is_focused);
            }
            AgentEvent::SteeringRejected { reason } => {
                self.apply_steering_rejected_for(target, &reason, is_focused);
            }
            AgentEvent::PromptRejected { reason } => {
                self.apply_prompt_rejected_for(target, &reason, is_focused);
            }
            AgentEvent::Compacting {
                attempt,
                max_attempts,
            } => {
                self.sessions
                    .get_mut(target)
                    .expect("target session exists")
                    .activity
                    .set_busy(
                        AppStatus::Compacting {
                            attempt,
                            max_attempts,
                            manual: false,
                        },
                        now,
                    );
            }
            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
                messages,
            } => self.apply_compacted_for(
                target,
                CompactedUpdate {
                    before_messages,
                    after_messages,
                    summary_chars,
                    trigger_label: trigger.as_str(),
                    messages,
                },
                is_focused,
            ),
            AgentEvent::CompactionFailed { error, attempts } => {
                self.apply_compaction_failed_for(target, &error, attempts);
            }
            AgentEvent::CompactionWarning(warning) => {
                self.sessions
                    .get_mut(target)
                    .expect("target session exists")
                    .transcript
                    .push_system_message(warning);
            }
            AgentEvent::SessionModeChanged(mode) => {
                if is_focused {
                    self.apply_session_mode(mode);
                } else if let Some(session) = self.sessions.get_mut(target) {
                    session.meta.session_mode = mode;
                    session
                        .transcript
                        .push_system_message(format!("Session mode: {}", mode.display_name()));
                }
            }
            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => self.apply_done_for(target, &reason, turns, messages, now, is_focused),
            AgentEvent::Error(err) => self.apply_error_for(target, &err, now, is_focused),
            AgentEvent::TextDelta(_)
            | AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCallStart { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::ServerToolUse { .. }
            | AgentEvent::ServerToolResult { .. }
            | AgentEvent::Citation(_) => unreachable!("streaming events handled above"),
        }
    }

    fn apply_steering_injected_for(
        &mut self,
        target: &SessionTarget,
        message: Message,
        is_focused: bool,
    ) {
        self.push_user_message_for(target, message, is_focused);
        if is_focused {
            self.sync_live_overlay();
        }
    }

    fn apply_steering_rejected_for(
        &mut self,
        target: &SessionTarget,
        reason: &str,
        is_focused: bool,
    ) {
        if let Some(session) = self.sessions.get_mut(target) {
            session
                .transcript
                .push_system_message(format!("Blocked by hook: {reason}"));
        }
        if is_focused {
            self.sync_live_overlay();
        }
    }

    fn apply_prompt_rejected_for(
        &mut self,
        target: &SessionTarget,
        reason: &str,
        is_focused: bool,
    ) {
        if let Some(session) = self.sessions.get_mut(target) {
            session.transcript.discard_last_user_prompt();
        }
        self.restore_pending_steering_for(target);
        if let Some(session) = self.sessions.get_mut(target) {
            session.activity.clear_busy();
            session
                .transcript
                .push_system_message(format!("Blocked by hook: {reason}"));
        }
        if is_focused {
            self.evaluate_hints();
            self.sync_live_overlay();
        }
    }

    fn record_submitted_user_message(&mut self, message: Message) -> Vec<Message> {
        let reset_scroll = *self.sessions.focused() == SessionTarget::Root;
        self.push_user_message_for(&SessionTarget::Root, message, reset_scroll);
        let now = self.task_clock_now();
        let session = self.sessions.root_mut();
        session.activity.start_turn(now);
        session.reseed_composer_attachment_counter();
        session.transcript.messages.clone()
    }

    fn push_user_message_for(
        &mut self,
        target: &SessionTarget,
        message: Message,
        reset_scroll: bool,
    ) {
        let Some(session) = self.sessions.get_mut(target) else {
            return;
        };
        flush_pending_citations(
            &mut session.transcript.entries,
            &mut session.transcript.pending_citations,
        );
        let start_att_idx = session.transcript.attachment_count() + 1;
        let entry = user_message_to_transcript_entry(&message, start_att_idx);
        session.transcript.entries.push(entry);
        session.transcript.messages.push(message);
        session.sync_min_composer_attachment_counter();
        if reset_scroll {
            session.transcript.scroll.reset();
        }
    }

    fn apply_compacted_for(
        &mut self,
        target: &SessionTarget,
        update: CompactedUpdate,
        is_focused: bool,
    ) {
        let CompactedUpdate {
            before_messages,
            after_messages,
            summary_chars,
            trigger_label,
            messages,
        } = update;
        let now = self.task_clock_now();
        if let Some(session) = self.sessions.get_mut(target) {
            if matches!(session.activity.status(), AppStatus::Compacting { .. }) {
                session.activity.set_busy(AppStatus::Thinking, now);
            }
            session.usage.reset_context();
        }
        if !messages.is_empty() {
            if is_focused {
                self.replace_transcript_from_messages(messages);
            } else if let Some(session) = self.sessions.get_mut(target) {
                let has_summary = has_leading_compaction_summary(&messages);
                session
                    .transcript
                    .replace_transcript_from_messages_with_compaction(messages, has_summary);
                session.reseed_composer_attachment_counter();
            }
            if let Some(session) = self.sessions.get_mut(target) {
                session.live_turn_start_entry_idx = session.transcript.entries.len();
            }
        }
        if let Some(session) = self.sessions.get_mut(target) {
            session.transcript.push_system_message(format!(
                "Compacted context ({trigger_label}): {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
            ));
        }
        if is_focused {
            self.sync_live_overlay();
        }
    }

    fn apply_compaction_failed_for(&mut self, target: &SessionTarget, error: &str, attempts: u32) {
        let now = self.task_clock_now();
        let Some(session) = self.sessions.get_mut(target) else {
            return;
        };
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

    /// Finalizes any running root tool calls and clears busy status after an out-of-band daemon
    /// turn completes.
    pub fn finish_out_of_band_daemon_turn(&mut self) {
        let now = self.task_clock_now();
        let is_focused = *self.sessions.focused() == SessionTarget::Root;
        let session = self.sessions.root_mut();
        flush_pending_citations(
            &mut session.transcript.entries,
            &mut session.transcript.pending_citations,
        );
        finalize_running_tool_calls_on_done(&mut session.transcript.entries, now);
        session.activity.clear_busy();
        session.live_turn_start_entry_idx = session.transcript.entries.len();
        if is_focused {
            self.evaluate_hints();
            self.sync_live_overlay();
        }
    }

    fn apply_done_for(
        &mut self,
        target: &SessionTarget,
        reason: &AgentStopReason,
        turns: usize,
        messages: Vec<Message>,
        now: Instant,
        is_focused: bool,
    ) {
        if let Some(session) = self.sessions.get_mut(target) {
            flush_pending_citations(
                &mut session.transcript.entries,
                &mut session.transcript.pending_citations,
            );
            finalize_running_tool_calls_on_done(&mut session.transcript.entries, now);
        }
        self.cancel_pending_permissions_for(target);
        if !(self.daemon_mode && messages.is_empty())
            && let Some(session) = self.sessions.get_mut(target)
        {
            session.transcript.messages = messages;
        }
        self.restore_pending_steering_for(target);
        if let Some(session) = self.sessions.get_mut(target) {
            session.activity.clear_busy();
            if matches!(reason, AgentStopReason::MaxTurnsReached) {
                session
                    .transcript
                    .entries
                    .push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
            }
            session.live_turn_start_entry_idx = session.transcript.entries.len();
        }
        if is_focused {
            self.evaluate_hints();
            self.sync_live_overlay();
        }
    }

    fn apply_error_for(
        &mut self,
        target: &SessionTarget,
        err: &str,
        now: Instant,
        is_focused: bool,
    ) {
        if let Some(session) = self.sessions.get_mut(target) {
            flush_pending_citations(
                &mut session.transcript.entries,
                &mut session.transcript.pending_citations,
            );
            finalize_running_tool_calls_on_error(&mut session.transcript.entries, now, err);
        }
        self.cancel_pending_permissions_for(target);
        self.restore_pending_steering_for(target);
        if let Some(session) = self.sessions.get_mut(target) {
            session.activity.clear_busy();
            session
                .transcript
                .entries
                .push(TranscriptEntry::System(format!("error: {err}")));
            session.live_turn_start_entry_idx = session.transcript.entries.len();
        }
        if is_focused {
            self.evaluate_hints();
            self.sync_live_overlay();
        }
    }

    /// Returns whether a standalone manual `/compact` is currently running on the root session.
    #[must_use]
    pub fn is_manual_compacting(&self) -> bool {
        matches!(
            self.sessions.root().activity.status(),
            AppStatus::Compacting { manual: true, .. }
        )
    }

    /// Marks the root session busy while a manual `/compact` runs in the background.
    pub fn begin_manual_compaction(&mut self) {
        let now = self.task_clock_now();
        self.sessions.root_mut().activity.set_busy(
            AppStatus::Compacting {
                attempt: 1,
                max_attempts: 1,
                manual: true,
            },
            now,
        );
    }

    /// Returns the root session to idle after a manual `/compact` completes or fails, yielding any
    /// queued submit unless plugins are still loading.
    pub(crate) fn finish_manual_compaction(&mut self) -> Option<super::PendingSubmit> {
        self.sessions.root_mut().activity.clear_busy();
        if *self.sessions.focused() == SessionTarget::Root {
            self.evaluate_hints();
            self.sync_live_overlay();
        }
        (!self.is_loading_plugins())
            .then(|| self.sessions.root_mut().pending_submit.take())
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
        let focused = self.sessions.focused().clone();
        self.restore_pending_steering_for(&focused);
    }

    /// Drains unconsumed user steering messages for the root session.
    pub(crate) fn restore_root_pending_steering(&mut self) {
        self.restore_pending_steering_for(&SessionTarget::Root);
    }

    fn restore_pending_steering_for(&mut self, target: &SessionTarget) {
        let Some(session) = self.sessions.get_mut(target) else {
            return;
        };
        let pending = session.activity.take_pending_steering();
        if session.is_read_only() {
            session.reseed_composer_attachment_counter();
            return;
        }
        let mut blocks = Vec::new();
        for msg in pending {
            if msg.origin == SteeringOrigin::PeerMail || msg.content().is_empty() {
                continue;
            }
            if !blocks.is_empty() {
                blocks.push(ContentBlock::Text {
                    text: "\n".to_owned(),
                    citations: Vec::new(),
                });
            }
            blocks.extend(msg.into_display_content());
        }
        if blocks.is_empty() {
            session.reseed_composer_attachment_counter();
        } else if session.composer.is_empty() {
            session.load_composer_blocks(blocks, &self.tui_config.glyphs);
        } else {
            session.reseed_composer_attachment_counter();
            session
                .composer
                .prepend_blocks(blocks, &self.tui_config.glyphs);
        }
    }

    /// Replaces the root session's model conversation history without rebuilding visible
    /// transcript entries.
    pub(crate) fn replace_root_messages(&mut self, messages: Vec<Message>) {
        self.sessions.root_mut().transcript.messages = messages;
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
        let session = self.active_session_mut();
        session
            .transcript
            .replace_transcript_from_messages_with_compaction(messages, has_compaction_summary);
        session.reseed_composer_attachment_counter();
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

    pub fn push_root_system_message(&mut self, msg: impl Into<String>) {
        self.sessions.root_mut().transcript.push_system_message(msg);
    }

    pub fn record_shell_result(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected: bool,
    ) {
        let injected_body = injected
            .then(|| super::state::format_injected_shell_body(&command, &output, exit_code));
        self.record_shell_result_with_body(command, output, exit_code, injected_body);
    }

    pub(crate) fn record_shell_result_with_body(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected_body: Option<String>,
    ) {
        let session = if injected_body.is_some() {
            self.sessions.root_mut()
        } else {
            self.active_session_mut()
        };
        session
            .transcript
            .record_shell_result_with_body(command, output, exit_code, injected_body);
    }

    /// Hides earlier turns above a visual divider without mutating session history.
    pub fn clear_screen(&mut self, keep_turns: Option<usize>) {
        self.active_session_mut()
            .transcript
            .clear_screen(keep_turns);
    }

    /// Rewinds history before zero-based `turn_index`, returning the removed user prompt.
    pub fn apply_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        let target = self.sessions.focused().clone();
        self.apply_rewind_for(&target, turn_index, prefill)
    }

    /// Rewinds the root session history to before zero-based `turn_index`.
    pub fn apply_root_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        self.apply_rewind_for(&SessionTarget::Root, turn_index, prefill)
    }

    fn apply_rewind_for(
        &mut self,
        target: &SessionTarget,
        turn_index: usize,
        prefill: bool,
    ) -> Option<String> {
        let removed = self
            .sessions
            .get_mut(target)?
            .transcript
            .rewind_before_turn(turn_index)?;
        let prompt = message_text(&removed);
        let is_focused = self.sessions.focused() == target;
        if let Some(session) = self.sessions.get_mut(target) {
            session.usage.reset_context();
            session.reseed_composer_attachment_counter();
        }
        if is_focused {
            self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
        }
        if prefill && let Some(session) = self.sessions.get_mut(target) {
            session.load_composer_blocks(removed.into_display_content(), &self.tui_config.glyphs);
        }
        if let Some(session) = self.sessions.get_mut(target) {
            session
                .transcript
                .push_system_message(format!("rewound to before turn #{}", turn_index + 1));
        }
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
    pending_citations: &mut Vec<serde_json::Value>,
    event: AgentEvent,
    now: Instant,
) -> Result<StreamEntryUpdate, AgentEvent> {
    flush_citations_before_stream_event(entries, pending_citations, &event);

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
        } => Ok(apply_tool_call_start_to_entries(
            entries,
            id,
            name,
            arguments.to_string(),
            summary,
            now,
        )),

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
            match latest_running_tool_name(entries) {
                Some(running_name) => Ok(StreamEntryUpdate::RunningTool(running_name.to_owned())),
                None => Ok(StreamEntryUpdate::Thinking),
            }
        }

        AgentEvent::ServerToolUse { id, name, input } => Ok(apply_server_tool_use_to_entries(
            entries, id, name, &input, now,
        )),

        AgentEvent::ServerToolResult {
            tool_use_id,
            content,
            is_error,
        } => Ok(apply_server_tool_result_to_entries(
            entries,
            tool_use_id,
            &content,
            is_error,
            now,
        )),

        AgentEvent::Citation(citation) => {
            pending_citations.push(citation);
            Ok(StreamEntryUpdate::Streaming)
        }

        other => Err(other),
    }
}

fn flush_citations_before_stream_event(
    entries: &mut TrackedEntries,
    pending_citations: &mut Vec<serde_json::Value>,
    event: &AgentEvent,
) {
    if matches!(event, AgentEvent::ThinkingDelta(text) if !text.is_empty())
        || matches!(
            event,
            AgentEvent::ToolCallStart { .. }
                | AgentEvent::ServerToolUse { .. }
                | AgentEvent::ServerToolResult { .. }
        )
    {
        flush_pending_citations(entries, pending_citations);
    }
}

pub(super) fn flush_pending_citations(
    entries: &mut TrackedEntries,
    pending_citations: &mut Vec<serde_json::Value>,
) {
    if pending_citations.is_empty() {
        return;
    }
    let citations = std::mem::take(pending_citations);
    let updated = entries.mutate_last_if(|last| {
        let TranscriptEntry::Assistant(existing) = last else {
            return false;
        };
        let rendered = render_text_with_citations(existing, &citations);
        if rendered == *existing {
            return false;
        }
        *existing = rendered;
        true
    });
    if !updated {
        let rendered = render_text_with_citations("", &citations);
        if !rendered.is_empty()
            && !matches!(
                entries.as_slice().last(),
                Some(TranscriptEntry::Assistant(_))
            )
        {
            entries.push(TranscriptEntry::Assistant(rendered));
        }
    }
}

fn apply_tool_call_start_to_entries(
    entries: &mut TrackedEntries,
    id: String,
    name: String,
    arguments: String,
    summary: Option<String>,
    now: Instant,
) -> StreamEntryUpdate {
    let status_name = name.clone();
    entries.push(TranscriptEntry::ToolCall {
        id,
        name,
        arguments,
        summary,
        status: ToolCallStatus::Running(None),
        display: None,
        started_at: Some(now),
        duration: None,
    });
    StreamEntryUpdate::RunningTool(status_name)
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
    let next_status = tool_result_status(result.content, result.is_error);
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

fn apply_server_tool_use_to_entries(
    entries: &mut TrackedEntries,
    id: String,
    name: String,
    input: &serde_json::Value,
    now: Instant,
) -> StreamEntryUpdate {
    let summary = format_server_tool_summary(input);
    let arguments = summary.clone().unwrap_or_default();
    apply_tool_call_start_to_entries(entries, id, name, arguments, summary, now)
}

fn apply_server_tool_result_to_entries(
    entries: &mut TrackedEntries,
    tool_use_id: String,
    content: &serde_json::Value,
    is_error: bool,
    now: Instant,
) -> StreamEntryUpdate {
    let rendered = format_server_tool_result(content, is_error);
    apply_tool_result_to_entries(
        entries,
        ToolResultUpdate {
            call_id: tool_use_id,
            name: "server_tool".to_owned(),
            content: rendered,
            is_error,
            display: None,
        },
        now,
    );
    match latest_running_tool_name(entries) {
        Some(running_name) => StreamEntryUpdate::RunningTool(running_name.to_owned()),
        None => StreamEntryUpdate::Thinking,
    }
}

fn tool_result_status(content: String, is_error: bool) -> ToolCallStatus {
    if is_error {
        ToolCallStatus::Error(content)
    } else {
        ToolCallStatus::Ok(content)
    }
}

fn latest_running_tool_name(entries: &[TranscriptEntry]) -> Option<&str> {
    current_turn_running_tools(entries)
        .next()
        .map(|(name, _)| name)
}

/// Yields `(name, started_at)` for each running tool call in the current turn, newest first.
pub(crate) fn current_turn_running_tools(
    entries: &[TranscriptEntry],
) -> impl Iterator<Item = (&str, Option<Instant>)> {
    entries
        .iter()
        .rev()
        .take_while(|entry| !entry.is_user_turn_entry())
        .filter_map(|entry| match entry {
            TranscriptEntry::ToolCall {
                name,
                started_at,
                status: ToolCallStatus::Running(_),
                ..
            } => Some((name.as_str(), *started_at)),
            _ => None,
        })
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

pub(super) fn user_message_to_transcript_entry(
    message: &Message,
    start_attachment_index: usize,
) -> TranscriptEntry {
    if let Some(MessageDisplay::BackgroundNotifications { notifications }) =
        message.display_metadata()
        && !notifications.is_empty()
    {
        return TranscriptEntry::BackgroundNotification {
            notifications: notifications.clone(),
        };
    }
    TranscriptEntry::User(UserMessage::from_blocks_starting_at(
        message.display_content(),
        start_attachment_index,
    ))
}

pub(super) fn non_empty_user_message_to_transcript_entry(
    message: &Message,
    next_attachment_index: &mut usize,
) -> Option<TranscriptEntry> {
    let entry = user_message_to_transcript_entry(message, *next_attachment_index);
    match &entry {
        TranscriptEntry::User(msg) if msg.is_empty() => None,
        TranscriptEntry::User(msg) => {
            *next_attachment_index += msg.attachment_count();
            Some(entry)
        }
        _ => Some(entry),
    }
}

pub(super) fn messages_to_transcript_entries(
    messages: &[Message],
    has_leading_compaction_summary: bool,
) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    let mut next_att_idx = 1usize;
    for (idx, msg) in messages.iter().enumerate() {
        if idx == 0 && has_leading_compaction_summary && msg.role == Role::User {
            entries.push(compaction_summary_entry(msg));
            continue;
        }
        match msg.role {
            Role::User => {
                if let Some(entry) =
                    non_empty_user_message_to_transcript_entry(msg, &mut next_att_idx)
                {
                    entries.push(entry);
                }
            }
            Role::Assistant => {
                for block in msg.display_content() {
                    match block {
                        ContentBlock::Text { text, citations } => {
                            let rendered = render_text_with_citations(text, citations);
                            if !rendered.is_empty() {
                                entries.push(TranscriptEntry::Assistant(rendered));
                            }
                        }
                        ContentBlock::ServerToolUse {
                            id, name, input, ..
                        } => {
                            let summary = format_server_tool_summary(input);
                            entries.push(TranscriptEntry::ToolCall {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: summary.clone().unwrap_or_default(),
                                summary,
                                status: ToolCallStatus::Running(None),
                                display: None,
                                started_at: None,
                                duration: None,
                            });
                        }
                        ContentBlock::ServerToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } => {
                            let rendered = format_server_tool_result(content, *is_error);
                            let next_status = tool_result_status(rendered, *is_error);
                            if let Some(TranscriptEntry::ToolCall { status, .. }) =
                                entries.iter_mut().rev().find(|entry| {
                                    matches!(
                                        entry,
                                        TranscriptEntry::ToolCall { id, .. } if id == tool_use_id
                                    )
                                })
                            {
                                *status = next_status;
                            } else {
                                entries.push(TranscriptEntry::ToolCall {
                                    id: tool_use_id.clone(),
                                    name: "server_tool".to_owned(),
                                    arguments: String::new(),
                                    summary: None,
                                    status: next_status,
                                    display: None,
                                    started_at: None,
                                    duration: None,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    entries
}

pub(super) fn message_text(message: &Message) -> String {
    UserMessage::from_blocks(message.display_content()).plain_text()
}
