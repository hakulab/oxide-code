//! Concurrent multi-turn Side Chat pane state and key handling for [`App`].

use std::cell::RefCell;
use std::time::Instant;

use crossterm::event::KeyEvent;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::message::Message;

use super::dispatch::{apply_text_input_command, is_help_shortcut};
use super::dock::PaneKind;
use super::events::{
    apply_stream_event_to_entries, cancel_running_tool_calls, finalize_running_tool_calls_on_done,
    finalize_running_tool_calls_on_error, flush_pending_citations, messages_to_transcript_entries,
};
use super::{
    App, AppAction, ExpandOverrides, FocusTarget, NormalFocus, ScrollState, TrackedEntries,
    TranscriptEntry,
};
use crate::hints::{HINT_ID_CLEAR_INPUT, HINT_ID_COLLAPSED_TOOLS};
use crate::input::keymap::CommandId;
use crate::input::paste::normalize_pasted_text;
use crate::input::plain_char;
use crate::input::text_input::TextInput;
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;

#[derive(Debug)]
pub struct SideChatState {
    /// `None` in ephemeral fallback mode.
    pub session_id: Option<String>,
    pub title: String,
    pub messages: Vec<Message>,
    /// Starts with the fork divider followed by side-chat turns only.
    pub entries: TrackedEntries,
    pending_citations: Vec<serde_json::Value>,
    pub(crate) input: TextInput,
    pub scroll: ScrollState,
    expand_overrides: ExpandOverrides,
    pub(crate) markdown_caches: RefCell<Vec<MarkdownCache>>,
    pub(crate) render_cache: RefCell<TranscriptRenderCache>,
    turn_started_at: Option<Instant>,
}

impl SideChatState {
    /// Summarizes the first `forked_prefix_len` messages behind a fork divider.
    #[must_use]
    pub fn new(
        session_id: Option<String>,
        title: String,
        messages: Vec<Message>,
        forked_prefix_len: usize,
        has_leading_compaction_summary: bool,
    ) -> Self {
        let clamped_prefix = forked_prefix_len.min(messages.len());
        let mut entries = vec![TranscriptEntry::System(forked_divider_label(
            clamped_prefix,
        ))];
        entries.extend(messages_to_transcript_entries(
            &messages[clamped_prefix..],
            clamped_prefix == 0 && has_leading_compaction_summary,
        ));
        Self {
            session_id,
            title,
            messages,
            entries: TrackedEntries::from_vec(entries),
            pending_citations: Vec::new(),
            input: TextInput::default(),
            scroll: ScrollState::new(),
            expand_overrides: ExpandOverrides::new(),
            markdown_caches: RefCell::new(Vec::new()),
            render_cache: RefCell::new(TranscriptRenderCache::new()),
            turn_started_at: None,
        }
    }

    #[must_use]
    pub(crate) const fn expand_overrides(&self) -> &ExpandOverrides {
        &self.expand_overrides
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_entry_expanded(&self, entry_idx: usize, default_expanded: bool) -> bool {
        self.expand_overrides
            .is_expanded(default_expanded, entry_idx)
    }

    pub(crate) fn toggle_entry_expanded(&mut self, entry_idx: usize) {
        if entry_idx < self.entries.len() {
            self.expand_overrides.toggle(entry_idx);
        }
    }

    pub(crate) fn clear_expand_overrides(&mut self) {
        self.expand_overrides.clear();
    }

    pub(crate) const fn render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        &self.render_cache
    }

    #[must_use]
    pub fn input(&self) -> &str {
        self.input.as_str()
    }

    /// Cursor byte offset within [`Self::input`].
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.input.cursor()
    }

    #[must_use]
    pub fn viewport_height(&self) -> u16 {
        self.scroll.viewport_height()
    }

    pub(crate) const fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.markdown_caches
    }

    pub(crate) fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }

    pub(crate) fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    #[must_use]
    pub const fn is_streaming(&self) -> bool {
        self.turn_started_at.is_some()
    }

    #[must_use]
    pub(crate) fn elapsed_turn_secs(&self, now: Instant) -> Option<u64> {
        self.turn_started_at
            .map(|started| now.saturating_duration_since(started).as_secs())
    }

    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        self.apply_agent_event_at(event, Instant::now());
    }

    fn apply_agent_event_at(&mut self, event: AgentEvent, now: Instant) {
        let prev_len = self.entries.len();
        let prev_rev = self.entries.collection_rev();
        match apply_stream_event_to_entries(
            &mut self.entries,
            &mut self.pending_citations,
            event,
            now,
        ) {
            Err(AgentEvent::Done {
                reason,
                turns,
                messages,
            }) => {
                flush_pending_citations(&mut self.entries, &mut self.pending_citations);
                finalize_running_tool_calls_on_done(&mut self.entries, now);
                if !messages.is_empty() {
                    self.messages = messages;
                }
                self.turn_started_at = None;
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    self.entries.push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
                }
            }

            Err(AgentEvent::PromptRejected { reason }) => {
                self.turn_started_at = None;
                if let Some(pos) = self
                    .entries
                    .iter()
                    .rposition(|entry| matches!(entry, TranscriptEntry::User(_)))
                {
                    _ = self.entries.remove(pos);
                    self.expand_overrides.remove_at(pos);
                    let mut caches = self.markdown_caches.borrow_mut();
                    if pos < caches.len() {
                        caches.remove(pos);
                    }
                }
                self.entries.push(TranscriptEntry::System(format!(
                    "Blocked by hook: {reason}"
                )));
            }

            Err(AgentEvent::SteeringRejected { reason }) => {
                self.entries.push(TranscriptEntry::System(format!(
                    "Blocked by hook: {reason}"
                )));
            }

            Err(AgentEvent::Error(err)) => {
                flush_pending_citations(&mut self.entries, &mut self.pending_citations);
                finalize_running_tool_calls_on_error(&mut self.entries, now, &err);
                self.turn_started_at = None;
                self.entries
                    .push(TranscriptEntry::System(format!("error: {err}")));
            }

            Ok(_)
            | Err(
                AgentEvent::TurnUsage(_)
                | AgentEvent::SteeringInjected { .. }
                | AgentEvent::Compacting { .. }
                | AgentEvent::Compacted { .. }
                | AgentEvent::CompactionFailed { .. }
                | AgentEvent::CompactionWarning(_)
                | AgentEvent::SessionModeChanged(_),
            ) => {}

            Err(
                AgentEvent::TextDelta(_)
                | AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolCallStart { .. }
                | AgentEvent::ToolProgress { .. }
                | AgentEvent::ToolResult { .. }
                | AgentEvent::ServerToolUse { .. }
                | AgentEvent::ServerToolResult { .. }
                | AgentEvent::Citation(_),
            ) => unreachable!("streaming events handled above"),
        }
        self.scroll.record_unread_delta(
            prev_len,
            self.entries.len(),
            prev_rev,
            self.entries.collection_rev(),
        );
    }

    pub fn interrupt(&mut self) {
        self.interrupt_at(Instant::now());
    }

    fn interrupt_at(&mut self, now: Instant) {
        self.turn_started_at = None;
        cancel_running_tool_calls(&mut self.entries, now);
        self.push_system_message("Interrupted.");
    }

    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::System(msg.into()));
        self.scroll.reset();
    }
}

fn forked_divider_label(forked_count: usize) -> String {
    if forked_count == 0 {
        return "Forked from main".to_owned();
    }
    let noun = crate::pluralize(forked_count, "message", "messages");
    format!("Forked from main ({forked_count} {noun})")
}

impl App {
    #[must_use]
    pub const fn side_chat(&self) -> Option<&SideChatState> {
        self.side_chat.as_ref()
    }

    #[must_use]
    pub fn is_side_chat_open(&self) -> bool {
        self.dock.is_pane_active(PaneKind::SideChat) && self.side_chat.is_some()
    }

    #[must_use]
    pub fn is_side_chat_focused(&self) -> bool {
        matches!(
            self.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(slot))
                if self.dock.slot(slot).active == Some(PaneKind::SideChat)
                    && self.side_chat.is_some()
        )
    }

    pub fn open_side_chat(
        &mut self,
        session_id: Option<String>,
        title: String,
        messages: Vec<Message>,
        forked_prefix_len: usize,
    ) {
        self.show_side_chat(SideChatState::new(
            session_id,
            title,
            messages,
            forked_prefix_len,
            false,
        ));
    }

    pub(crate) fn show_side_chat(&mut self, side: SideChatState) {
        let default_slot = self.tui_config.layout.panes.side_chat;
        let slot = self.dock.open_pane(PaneKind::SideChat, default_slot);
        self.side_chat = Some(side);
        self.clear_copied_code_block_for(super::CodeBlockSurface::SideChat);
        self.set_normal_focus(NormalFocus::Dock(slot));
        self.flush_ui_state();
    }

    pub fn focus_side_chat(&mut self) -> bool {
        if self.side_chat.is_none() {
            return false;
        }
        let default_slot = self.tui_config.layout.panes.side_chat;
        let slot = self.dock.open_pane(PaneKind::SideChat, default_slot);
        self.set_normal_focus(NormalFocus::Dock(slot));
        self.flush_ui_state();
        true
    }

    /// Returns focus to the main pane without cancelling an active side stream.
    pub fn unfocus_side_chat(&mut self) {
        if self.is_side_chat_focused() {
            self.normal_focus = NormalFocus::Primary;
        }
    }

    /// Clears the in-memory pane while keeping persisted SQLite history intact.
    /// Returns the closed side chat's session ID, if one was bound.
    pub fn close_side_chat(&mut self) -> Option<String> {
        let was_focused = self.is_side_chat_focused();
        let session_id = self.side_chat.take().and_then(|side| side.session_id);
        _ = self.dock.close_pane(PaneKind::SideChat);
        self.clear_copied_code_block_for(super::CodeBlockSurface::SideChat);
        if was_focused {
            self.normal_focus = NormalFocus::Primary;
        }
        self.flush_ui_state();
        session_id
    }

    pub fn apply_side_chat_event(&mut self, event: AgentEvent) {
        let now = self.task_clock_now();
        if let Some(side) = self.side_chat.as_mut() {
            side.apply_agent_event_at(event, now);
        }
    }

    pub fn set_side_chat_session_id(&mut self, session_id: impl Into<String>) {
        if let Some(side) = self.side_chat.as_mut()
            && side.session_id.is_none()
        {
            side.session_id = Some(session_id.into());
        }
    }

    /// Falls back to the main transcript when the Side Chat pane is closed.
    pub fn push_side_system_message(&mut self, msg: impl Into<String>) {
        if let Some(side) = self.side_chat.as_mut() {
            side.push_system_message(msg);
        } else {
            self.push_system_message(msg);
        }
    }

    pub(super) fn handle_side_chat_key(
        &mut self,
        key: KeyEvent,
        now: Instant,
    ) -> Option<AppAction> {
        if let Some(command) = self.keymap.resolve(&key) {
            return self.execute_side_chat_command(command, now);
        }
        if is_help_shortcut(key)
            && self
                .side_chat
                .as_ref()
                .is_some_and(|side| side.input.is_empty())
        {
            self.open_help_overlay(None);
            return None;
        }
        if let Some(ch) = plain_char(key)
            && let Some(side) = self.side_chat.as_mut()
        {
            side.input.insert_char(ch);
            self.sessions.active_mut().activity.record_typing(now);
        }
        None
    }

    fn execute_side_chat_command(&mut self, command: CommandId, now: Instant) -> Option<AppAction> {
        match command {
            CommandId::ToggleSideChat => self.toggle_side_chat(),

            CommandId::DismissOverlay => {
                self.unfocus_side_chat();
                None
            }

            CommandId::Submit => self.submit_side_chat_input(),

            CommandId::PasteClipboard => Some(AppAction::PasteClipboard),

            CommandId::ToggleExpand => {
                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                self.set_expanded(!self.expanded());
                None
            }

            CommandId::ScrollUp => {
                self.scroll_side_chat(1, true);
                None
            }

            CommandId::ScrollDown => {
                self.scroll_side_chat(1, false);
                None
            }

            CommandId::PageUp => {
                if let Some(side) = self.side_chat.as_mut() {
                    let step = side.page_scroll_step();
                    side.scroll_by(step, true);
                }
                None
            }

            CommandId::PageDown => {
                if let Some(side) = self.side_chat.as_mut() {
                    let step = side.page_scroll_step();
                    side.scroll_by(step, false);
                }
                None
            }

            other => {
                self.execute_side_input_command(other, now);
                None
            }
        }
    }

    pub(super) fn toggle_side_chat(&mut self) -> Option<AppAction> {
        if self.side_chat.is_none() {
            return Some(AppAction::OpenSideChat {
                topic: None,
                session_id: None,
            });
        }
        if self.dock.is_pane_active(PaneKind::SideChat) && self.is_side_chat_focused() {
            self.set_normal_focus(NormalFocus::Primary);
        } else {
            _ = self.focus_side_chat();
        }
        None
    }

    fn submit_side_chat_input(&mut self) -> Option<AppAction> {
        let now = self.task_clock_now();
        let side = self.side_chat.as_mut()?;
        if side.is_streaming() {
            return None;
        }
        let raw = side.input.take_text();
        let prompt = raw.trim().to_owned();
        if prompt.is_empty() {
            return None;
        }
        self.sessions.active_mut().activity.clear_typing();
        side.entries
            .push(TranscriptEntry::User(prompt.clone().into()));
        side.turn_started_at = Some(now);
        side.scroll.reset();
        Some(AppAction::SubmitSideChat { prompt })
    }

    pub(super) fn scroll_side_chat(&mut self, lines: u16, up: bool) {
        if let Some(side) = self.side_chat.as_mut() {
            side.scroll_by(lines, up);
        }
    }

    fn execute_side_input_command(&mut self, command: CommandId, now: Instant) {
        let Some(side) = self.side_chat.as_mut() else {
            return;
        };
        let mutated = match command {
            CommandId::Backspace => {
                side.input.backspace();
                true
            }
            CommandId::Delete | CommandId::DeleteOrEof => {
                side.input.delete();
                true
            }
            CommandId::HistoryPrev => {
                _ = side.input.move_up();
                false
            }
            CommandId::HistoryNext => {
                _ = side.input.move_down();
                false
            }
            other => apply_text_input_command(&mut side.input, other),
        };
        if command == CommandId::ClearInput {
            self.mark_hint_feature_used(HINT_ID_CLEAR_INPUT);
        }
        if mutated {
            self.sessions.active_mut().activity.record_typing(now);
        }
    }

    pub(super) fn handle_side_chat_interrupt(&mut self) -> Option<AppAction> {
        let now = self.task_clock_now();
        let side = self.side_chat.as_mut()?;
        if side.is_streaming() {
            side.interrupt_at(now);
            Some(AppAction::CancelSideChat)
        } else if !side.input.is_empty() {
            side.input.clear();
            None
        } else {
            _ = self.dock.hide_pane_slot(PaneKind::SideChat);
            self.normal_focus = NormalFocus::Primary;
            self.flush_ui_state();
            None
        }
    }

    pub(super) fn handle_side_chat_paste(&mut self, text: String, now: Instant) {
        if let Some(side) = self.side_chat.as_mut() {
            let normalized = normalize_pasted_text(text);
            if !normalized.is_empty() {
                side.input.insert_str(&normalized);
                self.sessions.active_mut().activity.record_typing(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::message::Message;
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
    use serde_json::json;

    use crate::app::{
        AppAction, DockSlot, FocusTarget, NormalFocus, ToolCallStatus, TranscriptEntry,
    };
    use crate::test_support::{alt, ctrl, key, shift, test_app, type_text};

    #[test]
    fn side_chat_paste_clipboard_command_and_handle_paste_insert_into_side_input() {
        let mut app = test_app();
        app.open_side_chat(None, "Paste test".into(), vec![Message::user("m1")], 1);

        assert_eq!(app.handle_key(ctrl('v')), Some(AppAction::PasteClipboard));
        assert_eq!(app.handle_key(alt('v')), Some(AppAction::PasteClipboard));

        app.handle_paste("clipboard text".into());

        assert_eq!(app.side_chat().expect("side").input(), "clipboard text");
        assert_eq!(app.input(), "");
    }

    #[test]
    fn side_chat_editing_paste_scroll_and_submit_guards() {
        let mut app = test_app();
        app.open_side_chat(None, "Edit test".into(), vec![Message::user("m1")], 1);

        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

        type_text(&mut app, "hello world!");
        app.handle_key(shift(KeyCode::Enter));
        type_text(&mut app, "second lines!");
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond lines!"
        );

        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond lines"
        );

        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond line"
        );

        app.handle_key(ctrl('w'));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond "
        );

        app.handle_key(alt('z'));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond line"
        );

        app.handle_key(KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world!\nsecond "
        );

        app.handle_key(key(KeyCode::Up));
        app.handle_key(ctrl('e'));
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world\nsecond "
        );

        app.handle_key(key(KeyCode::Down));
        app.handle_key(ctrl('e'));
        app.handle_paste("pasted".into());
        assert_eq!(
            app.side_chat().expect("side").input(),
            "hello world\nsecond pasted"
        );

        let expanded_before = app.expanded();
        app.handle_key(ctrl('o'));
        assert_ne!(app.expanded(), expanded_before);

        assert_eq!(app.side_chat().expect("side").viewport_height(), 0);
        app.handle_key(shift(KeyCode::Up));
        assert_eq!(app.side_chat().expect("side").scroll.offset(), 1);

        app.handle_key(shift(KeyCode::Down));
        assert_eq!(app.side_chat().expect("side").scroll.offset(), 0);

        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.side_chat().expect("side").scroll.offset(), 5);

        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.side_chat().expect("side").scroll.offset(), 0);

        app.side_chat()
            .expect("side")
            .scroll
            .set_viewport_height(12);
        assert_eq!(app.side_chat().expect("side").viewport_height(), 12);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.side_chat().expect("side").scroll.offset(), 10);

        let submitted = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(submitted, Some(AppAction::SubmitSideChat { .. })));

        type_text(&mut app, "blocked while streaming");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    }

    #[test]
    fn side_chat_events_cover_thinking_tools_max_turns_error_and_system_messages() {
        let mut app = test_app();
        app.push_side_system_message("fallback to main");
        assert!(
            app.entries()
                .iter()
                .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "fallback to main"))
        );

        app.open_side_chat(None, "Events".into(), Vec::new(), 0);
        app.apply_side_chat_event(AgentEvent::ThinkingDelta("plan ".into()));
        app.apply_side_chat_event(AgentEvent::ThinkingDelta("steps".into()));
        app.apply_side_chat_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"path": "src/lib.rs"}),
            summary: Some("src/lib.rs".into()),
        });
        app.apply_side_chat_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
            display: None,
        });
        app.apply_side_chat_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 3,
            messages: vec![Message::user("q"), Message::assistant("a")],
        });
        app.apply_side_chat_event(AgentEvent::Error("wire boom".into()));
        app.push_side_system_message("side notice");

        let entries = &app.side_chat().expect("side").entries;
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, TranscriptEntry::Thinking(t) if t == "plan steps"))
        );

        assert!(entries.iter().any(|e| matches!(
            e,
            TranscriptEntry::ToolCall {
                id,
                status: ToolCallStatus::Ok(out),
                ..
            } if id == "c1" && out == "ok"
        )));

        assert!(
            entries.iter().any(
                |e| matches!(e, TranscriptEntry::System(msg) if msg == "max turns (3) reached")
            )
        );

        assert!(
            entries
                .iter()
                .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "error: wire boom"))
        );

        assert!(
            entries
                .iter()
                .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "side notice"))
        );
    }

    #[test]
    fn opening_or_toggling_side_chat_transfers_focus_from_task_strip_and_accepts_paste() {
        let mut app = test_app();
        app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
            name: "worker-1".into(),
            description: "running".into(),
            profile: None,
            model: "test-model".into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 1,
            session_id: None,
        }));
        assert!(app.focus_task_strip());
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::TaskStrip)
        );

        app.open_side_chat(None, "Focus transfer".into(), Vec::new(), 0);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(DockSlot::Right))
        );
        assert!(!app.is_task_strip_focused());
        assert!(app.is_side_chat_focused());

        app.handle_paste("pasted into side".into());
        assert_eq!(app.side_chat().expect("side").input(), "pasted into side");
        assert_eq!(app.input(), "");

        assert!(app.focus_task_strip());
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::TaskStrip)
        );
        assert!(!app.is_side_chat_focused());

        assert_eq!(app.handle_key(alt('s')), None);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::TaskStrip)
        );

        app.unfocus_task_strip();
        assert_eq!(app.handle_key(alt('s')), None);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(DockSlot::Right))
        );
        app.handle_paste(" again".into());
        assert_eq!(
            app.side_chat().expect("side").input(),
            "pasted into side again"
        );
    }

    #[test]
    fn side_chat_paste_normalizes_crlf_and_cr_line_endings() {
        let mut app = test_app();
        app.open_side_chat(None, "Paste test".into(), Vec::new(), 0);
        app.handle_paste("line1\x1b[31m\r\nline2\x1b]0;pwn\x07\rline3\x07\nline4".into());
        assert_eq!(
            app.side_chat().expect("side").input(),
            "line1\nline2\nline3\nline4"
        );
    }

    #[test]
    fn side_chat_interrupt_records_tool_duration_from_app_clock() {
        let mut app = test_app();
        let start = std::time::Instant::now();
        app.set_task_clock_override(Some(start));
        app.open_side_chat(None, "Clock test".into(), Vec::new(), 0);
        type_text(&mut app, "check");
        app.handle_key(key(KeyCode::Enter));
        app.apply_side_chat_event(AgentEvent::ToolCallStart {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "cargo test" }),
            summary: Some("cargo test".into()),
        });

        let expected_duration = std::time::Duration::from_millis(2_400);
        app.set_task_clock_override(Some(start + expected_duration));
        assert_eq!(
            app.handle_side_chat_interrupt(),
            Some(AppAction::CancelSideChat)
        );

        let side = app.side_chat().expect("side");
        assert!(!side.is_streaming());
        assert!(side.entries.iter().any(|entry| matches!(
            entry,
            TranscriptEntry::ToolCall {
                id,
                duration: Some(duration),
                ..
            } if id == "call_1" && *duration == expected_duration
        )));
    }

    #[test]
    fn side_chat_clear_input_clears_multiline_draft_while_streaming_without_cancelling() {
        let mut app = test_app();
        app.open_side_chat(None, "Clear test".into(), vec![Message::user("m1")], 1);
        type_text(&mut app, "check");
        app.handle_key(key(KeyCode::Enter));

        assert_eq!(app.handle_key(alt('u')), None);
        assert!(app.side_chat().expect("side").is_streaming());

        type_text(&mut app, "first line");
        app.handle_key(shift(KeyCode::Enter));
        type_text(&mut app, "second line");
        assert_eq!(
            app.side_chat().expect("side").input(),
            "first line\nsecond line"
        );

        assert_eq!(app.handle_key(alt('u')), None);
        assert_eq!(app.side_chat().expect("side").input(), "");
        assert!(app.side_chat().expect("side").is_streaming());

        assert_eq!(app.handle_key(alt('z')), None);
        assert_eq!(
            app.side_chat().expect("side").input(),
            "first line\nsecond line"
        );
    }

    #[test]
    fn side_chat_fork_divider_omits_zero_message_count() {
        let mut app = test_app();
        app.open_side_chat(None, "Daemon side".into(), Vec::new(), 0);
        assert_eq!(
            app.side_chat().expect("side").entries.as_slice(),
            &[TranscriptEntry::System("Forked from main".into())]
        );

        app.open_side_chat(None, "One msg".into(), vec![Message::user("m1")], 1);
        assert_eq!(
            app.side_chat().expect("side").entries.as_slice(),
            &[TranscriptEntry::System(
                "Forked from main (1 message)".into()
            )]
        );
    }
}
