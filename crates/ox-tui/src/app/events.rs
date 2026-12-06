//! Agent event, message, shell, transcript, and hint state transitions for [`App`].

use std::time::Instant;

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::Usage;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::plugin::PluginHint;
use ox_core::session::is_user_turn;
use ox_core::state::now_millis;

use super::{App, AppStatus, ToolCallStatus, TranscriptEntry};
use crate::hints::HintContext;

impl App {
    /// Records a submitted user prompt and attachments, transitions to thinking, and returns the
    /// conversation messages to send to the agent.
    pub fn submit_user_message(
        &mut self,
        text: String,
        attachments: Vec<ContentBlock>,
    ) -> Vec<Message> {
        let mut content = Vec::with_capacity(usize::from(!text.is_empty()) + attachments.len());
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        content.extend(attachments);
        let msg = Message {
            role: Role::User,
            content,
        };
        let display = message_text(&msg);
        self.transcript.entries.push(TranscriptEntry::User(display));
        self.transcript.messages.push(msg);
        self.status = AppStatus::Thinking;
        self.turn_started_at = Some(Instant::now());
        self.spinner_tick = 0;
        self.transcript.scroll = 0;
        self.transcript.messages.clone()
    }

    /// Applies an incremental [`AgentEvent`] to the UI state.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => self.apply_text_delta(text),
            AgentEvent::ThinkingDelta(text) => self.apply_thinking_delta(text),
            AgentEvent::ToolCallStart {
                id,
                name,
                arguments,
            } => self.apply_tool_call_start(id, name, &arguments),
            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => self.apply_tool_result(call_id, name, content, is_error),
            AgentEvent::TurnUsage(turn) => self.apply_turn_usage(turn),
            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => self.apply_done(&reason, turns, messages),
            AgentEvent::SteeringInjected { content, .. } => self.apply_steering_injected(content),
            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
            } => self.apply_compacted(
                before_messages,
                after_messages,
                summary_chars,
                trigger.as_str(),
            ),
            AgentEvent::Error(err) => self.apply_error(&err),
        }
    }

    fn set_busy_status(&mut self, status: AppStatus) {
        if self.turn_started_at.is_none() {
            self.turn_started_at = Some(Instant::now());
            self.spinner_tick = 0;
        }
        self.status = status;
    }

    fn clear_busy_status(&mut self) {
        self.status = AppStatus::Idle;
        self.turn_started_at = None;
        self.spinner_tick = 0;
    }

    fn apply_text_delta(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.set_busy_status(AppStatus::Streaming);
        if let Some(TranscriptEntry::Assistant(existing)) = self.transcript.entries.last_mut() {
            existing.push_str(&text);
        } else {
            self.transcript
                .entries
                .push(TranscriptEntry::Assistant(text));
        }
    }

    fn apply_thinking_delta(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.set_busy_status(AppStatus::Thinking);
        if let Some(TranscriptEntry::Thinking(existing)) = self.transcript.entries.last_mut() {
            existing.push_str(&text);
        } else {
            self.transcript
                .entries
                .push(TranscriptEntry::Thinking(text));
        }
    }

    fn apply_tool_call_start(&mut self, id: String, name: String, arguments: &serde_json::Value) {
        self.set_busy_status(AppStatus::RunningTool(name.clone()));
        self.transcript.entries.push(TranscriptEntry::ToolCall {
            id,
            name,
            arguments: arguments.to_string(),
            status: ToolCallStatus::Running,
        });
    }

    fn apply_done(&mut self, reason: &AgentStopReason, turns: usize, messages: Vec<Message>) {
        self.transcript.messages = messages;
        self.clear_busy_status();
        if matches!(reason, AgentStopReason::MaxTurnsReached) {
            self.transcript
                .entries
                .push(TranscriptEntry::System(format!(
                    "max turns ({turns}) reached"
                )));
        }
        self.evaluate_hints();
    }

    fn apply_steering_injected(&mut self, content: String) {
        self.transcript.entries.push(TranscriptEntry::User(content));
        self.transcript.scroll = 0;
    }

    fn apply_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger_label: &str,
    ) {
        self.usage.latest_context_tokens = 0;
        self.transcript.entries.push(TranscriptEntry::System(format!(
            "Compacted context ({trigger_label}): {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
        )));
        self.transcript.scroll = 0;
    }

    fn apply_error(&mut self, err: &str) {
        self.clear_busy_status();
        self.transcript
            .entries
            .push(TranscriptEntry::System(format!("error: {err}")));
        self.evaluate_hints();
    }

    fn apply_tool_result(
        &mut self,
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
    ) {
        let next_status = if is_error {
            ToolCallStatus::Error(content)
        } else {
            ToolCallStatus::Ok(content)
        };
        if let Some(TranscriptEntry::ToolCall { status, .. }) =
            self.transcript.entries.iter_mut().rev().find(
                |entry| matches!(entry, TranscriptEntry::ToolCall { id, .. } if id == &call_id),
            )
        {
            *status = next_status;
        } else {
            self.transcript.entries.push(TranscriptEntry::ToolCall {
                id: call_id,
                name,
                arguments: String::new(),
                status: next_status,
            });
        }
        self.set_busy_status(AppStatus::Thinking);
    }

    fn apply_turn_usage(&mut self, turn: Usage) {
        self.usage.usage.input_tokens = self
            .usage
            .usage
            .input_tokens
            .saturating_add(turn.input_tokens);
        self.usage.usage.output_tokens = self
            .usage
            .usage
            .output_tokens
            .saturating_add(turn.output_tokens);
        self.usage.usage.reasoning_tokens = self
            .usage
            .usage
            .reasoning_tokens
            .saturating_add(turn.reasoning_tokens);
        self.usage.usage.cache_read_tokens = self
            .usage
            .usage
            .cache_read_tokens
            .saturating_add(turn.cache_read_tokens);
        self.usage.usage.cache_write_tokens = self
            .usage
            .usage
            .cache_write_tokens
            .saturating_add(turn.cache_write_tokens);
        self.usage.latest_context_tokens = turn.context_fill();
    }

    /// Replaces conversation history and rebuilds transcript entries from `messages`.
    pub fn replace_messages(&mut self, messages: Vec<Message>) {
        self.transcript.entries = messages_to_transcript_entries(&messages);
        self.transcript.visible_start = 0;
        self.transcript.hidden_turns = 0;
        self.transcript.scroll = 0;
        self.transcript.messages = messages;
    }

    /// Appends a system notice to the transcript and scrolls to the bottom.
    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.transcript
            .entries
            .push(TranscriptEntry::System(msg.into()));
        self.transcript.scroll = 0;
    }

    /// Appends a Markdown document to the transcript and scrolls to the bottom.
    pub fn push_markdown_message(&mut self, msg: impl Into<String>) {
        self.transcript
            .entries
            .push(TranscriptEntry::Markdown(msg.into()));
        self.transcript.scroll = 0;
    }

    /// Records the result of a local `!` / `!!` shell command in the transcript and optionally
    /// injects its output into conversation history.
    pub fn record_shell_result(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected: bool,
    ) {
        if injected {
            let status = exit_code.map_or_else(|| "error".to_owned(), |code| code.to_string());
            let body = if output.is_empty() {
                format!("$ {command}\n(exit {status})")
            } else {
                format!("$ {command}\n(exit {status})\n{output}")
            };
            self.transcript.messages.push(Message::user(body));
        }
        self.transcript.entries.push(TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        });
        self.transcript.scroll = 0;
    }

    /// Hides earlier turns above a visual divider without mutating session history.
    ///
    /// Keeps the most recent `keep_turns` user turns visible (or [`Self::clear_keep_turns`] when
    /// `None`) and resets the transcript scroll offset to the bottom.
    pub fn clear_screen(&mut self, keep_turns: Option<usize>) {
        let keep = keep_turns.unwrap_or(self.transcript.clear_keep_turns);
        let turn_starts: Vec<usize> = self
            .transcript
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| matches!(entry, TranscriptEntry::User(_)).then_some(idx))
            .collect();
        let total_turns = turn_starts.len();

        if keep == 0 {
            self.transcript.visible_start = self.transcript.entries.len();
            self.transcript.hidden_turns = total_turns;
        } else if total_turns > keep {
            let hidden = total_turns - keep;
            self.transcript.visible_start = turn_starts[hidden];
            self.transcript.hidden_turns = hidden;
        } else {
            self.transcript.visible_start = 0;
            self.transcript.hidden_turns = 0;
        }

        self.transcript.scroll = 0;
    }

    /// Rewinds the conversation history and transcript to before the zero-based `turn_index`.
    ///
    /// When `prefill` is `true`, the input composer is populated with the rewound turn's user
    /// prompt. Returns the removed user prompt text if `turn_index` matched a user turn.
    pub fn apply_rewind(&mut self, turn_index: usize, prefill: bool) -> Option<String> {
        let (msg_idx, msg) = self
            .transcript
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| is_user_turn(message))
            .nth(turn_index)?;
        let prompt = message_text(msg);

        self.transcript.messages.truncate(msg_idx);
        if let Some((entry_idx, _)) = self
            .transcript
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, TranscriptEntry::User(_)))
            .nth(turn_index)
        {
            self.transcript.entries.truncate(entry_idx);
        }
        self.transcript.visible_start = self
            .transcript
            .visible_start
            .min(self.transcript.entries.len());
        self.transcript.hidden_turns = self
            .transcript
            .entries
            .iter()
            .take(self.transcript.visible_start)
            .filter(|entry| matches!(entry, TranscriptEntry::User(_)))
            .count();
        self.transcript.scroll = 0;

        if prefill {
            self.set_input(prompt.clone());
        }
        self.push_system_message(format!("rewound to before turn #{}", turn_index + 1));
        Some(prompt)
    }

    /// Validates, sanitizes, and queues a dynamic plugin hint for the next evaluation.
    pub fn push_plugin_hint(
        &mut self,
        plugin_name: &str,
        hint: &PluginHint,
    ) -> Result<(), &'static str> {
        self.hint_engine.push_plugin_hint(plugin_name, hint)
    }

    /// Evaluates contextual hints against the current TUI state.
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
        let has_collapsed_tools = !self.transcript.expanded
            && self
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, TranscriptEntry::ToolCall { .. }));
        let has_long_input = self.composer.input.as_str().chars().count()
            >= self.tui_config.input.paste.fold_chars
            || self.composer.input.as_str().lines().count()
                >= self.tui_config.input.paste.fold_lines;

        let ctx = HintContext {
            turn_count,
            has_tool_error,
            has_collapsed_tools,
            has_long_input,
            now_ms: u64::try_from(now_millis()).unwrap_or(0),
        };

        if let Some(store) = self.session.state_store.clone()
            && let Ok(guard) = store.lock()
        {
            _ = self.hint_engine.evaluate(&ctx, Some(&guard));
        } else {
            _ = self.hint_engine.evaluate(&ctx, None);
        }
    }

    /// Dismisses the currently active contextual hint, persisting the dismissal if a store is
    /// attached.
    pub fn dismiss_active_hint(&mut self) -> bool {
        if let Some(store) = self.session.state_store.clone()
            && let Ok(guard) = store.lock()
        {
            return self.hint_engine.dismiss_active(Some(&guard));
        }
        self.hint_engine.dismiss_active(None)
    }
}

pub(crate) fn format_attachment_label(media_type: &str, filename: Option<&str>) -> String {
    match filename {
        Some(name) => format!("[{media_type}: {name}]"),
        None => format!("[{media_type}]"),
    }
}

pub(super) fn messages_to_transcript_entries(messages: &[Message]) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for msg in messages {
        let text = message_text(msg);
        if text.is_empty() {
            continue;
        }
        match msg.role {
            Role::User => entries.push(TranscriptEntry::User(text)),
            Role::Assistant => entries.push(TranscriptEntry::Assistant(text)),
        }
    }
    entries
}

pub(super) fn message_text(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => parts.push(text.clone()),
            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            } => parts.push(format_attachment_label(media_type, filename.as_deref())),
            _ => {}
        }
    }
    parts.join("\n")
}
