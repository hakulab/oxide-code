//! Concurrent multi-turn Side Chat pane state and key handling for [`App`].

use std::cell::RefCell;

use crossterm::event::KeyEvent;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::message::Message;

use super::dispatch::apply_text_input_command;
use super::events::{
    apply_stream_event_to_entries, cancel_running_tool_calls, messages_to_transcript_entries,
};
use super::{App, AppAction, FocusTarget, NormalFocus, ScrollState, TranscriptEntry};
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::input::text_input::TextInput;
use crate::render::markdown::MarkdownCache;

/// State of the concurrent multi-turn Side Chat pane.
#[derive(Debug)]
pub struct SideChatState {
    /// Persisted child session identifier, or `None` in ephemeral fallback mode.
    pub session_id: Option<String>,
    /// Display title shown in the side pane header.
    pub title: String,
    /// Conversation history passed to `AgentSpawner::spawn_stream` (forked prefix + side turns).
    pub messages: Vec<Message>,
    /// Visible side transcript starting with the fork divider followed by side-chat turns only.
    pub entries: Vec<TranscriptEntry>,
    pub(crate) input: TextInput,
    /// Bottom-anchored vertical scroll offset and rendered viewport height.
    pub scroll: ScrollState,
    pub(crate) markdown_caches: RefCell<Vec<MarkdownCache>>,
    /// Whether a side-chat agent turn is currently streaming.
    pub streaming: bool,
    /// Whether the side-chat pane is shown (wide split or focused narrow drawer).
    pub visible: bool,
}

impl SideChatState {
    /// Creates a new visible [`SideChatState`] from `messages` with the first
    /// `forked_prefix_len` messages summarized by a compact divider.
    #[must_use]
    pub fn new(
        session_id: Option<String>,
        title: String,
        messages: Vec<Message>,
        forked_prefix_len: usize,
    ) -> Self {
        let clamped_prefix = forked_prefix_len.min(messages.len());
        let mut entries = vec![TranscriptEntry::System(forked_divider_label(
            clamped_prefix,
        ))];
        entries.extend(messages_to_transcript_entries(&messages[clamped_prefix..]));
        Self {
            session_id,
            title,
            messages,
            entries,
            input: TextInput::default(),
            scroll: ScrollState::new(),
            markdown_caches: RefCell::new(Vec::new()),
            streaming: false,
            visible: true,
        }
    }

    /// Returns the current side composer input text.
    #[must_use]
    pub fn input(&self) -> &str {
        self.input.as_str()
    }

    /// Returns the cursor byte offset within [`Self::input`].
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.input.cursor()
    }

    /// Returns the inner height in lines of the last rendered side transcript viewport.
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

    /// Applies an incremental [`AgentEvent`] to the side transcript without touching main state.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match apply_stream_event_to_entries(&mut self.entries, event) {
            Err(AgentEvent::Done {
                reason,
                turns,
                messages,
            }) => {
                self.messages = messages;
                self.streaming = false;
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    self.entries.push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
                }
            }

            Err(AgentEvent::Error(err)) => {
                self.streaming = false;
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
                | AgentEvent::ToolResult { .. },
            ) => unreachable!("streaming events handled above"),
        }
    }

    /// Cancels an active side stream in UI state, marking running tools as cancelled.
    pub fn interrupt(&mut self) {
        self.streaming = false;
        cancel_running_tool_calls(&mut self.entries);
        self.push_system_message("Interrupted.");
    }

    /// Appends a system notice to the side transcript and scrolls to the bottom.
    pub fn push_system_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::System(msg.into()));
        self.scroll.reset();
    }
}

fn forked_divider_label(forked_count: usize) -> String {
    let noun = crate::pluralize(forked_count, "message", "messages");
    format!("Forked from main ({forked_count} {noun})")
}

impl App {
    /// Returns the active Side Chat pane state, if opened.
    #[must_use]
    pub const fn side_chat(&self) -> Option<&SideChatState> {
        self.side_chat.as_ref()
    }

    /// Returns `true` when the Side Chat pane is the active keyboard focus target.
    #[must_use]
    pub fn is_side_chat_focused(&self) -> bool {
        self.focus_target() == FocusTarget::Normal(NormalFocus::SideChat)
    }

    /// Opens (or replaces) the concurrent Side Chat pane and focuses it.
    pub fn open_side_chat(
        &mut self,
        session_id: Option<String>,
        title: String,
        messages: Vec<Message>,
        forked_prefix_len: usize,
    ) {
        self.diff_pane.visible = false;
        self.side_chat = Some(SideChatState::new(
            session_id,
            title,
            messages,
            forked_prefix_len,
        ));
        self.normal_focus = NormalFocus::SideChat;
    }

    /// Shows and focuses an existing Side Chat pane, returning `true` when one was open.
    pub fn focus_side_chat(&mut self) -> bool {
        let Some(side) = self.side_chat.as_mut() else {
            return false;
        };
        self.diff_pane.visible = false;
        side.visible = true;
        self.normal_focus = NormalFocus::SideChat;
        true
    }

    /// Returns keyboard focus to the main pane without cancelling an active side stream.
    pub const fn unfocus_side_chat(&mut self) {
        if matches!(self.normal_focus, NormalFocus::SideChat) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    /// Closes and clears the Side Chat pane (persisted SQLite history remains intact).
    pub fn close_side_chat(&mut self) {
        self.side_chat = None;
        self.unfocus_side_chat();
    }

    /// Applies an incremental [`AgentEvent`] to the active Side Chat pane.
    pub fn apply_side_chat_event(&mut self, event: AgentEvent) {
        if let Some(side) = self.side_chat.as_mut() {
            side.apply_agent_event(event);
        }
    }

    /// Appends a system notice to the Side Chat pane, falling back to main if closed.
    pub fn push_side_system_message(&mut self, msg: impl Into<String>) {
        if let Some(side) = self.side_chat.as_mut() {
            side.push_system_message(msg);
        } else {
            self.push_system_message(msg);
        }
    }

    pub(super) fn toggle_side_chat(&mut self) -> Option<AppAction> {
        let Some(side) = self.side_chat.as_mut() else {
            return Some(AppAction::OpenSideChat {
                topic: None,
                session_id: None,
            });
        };
        if side.visible && self.normal_focus == NormalFocus::SideChat {
            self.normal_focus = NormalFocus::Composer;
        } else {
            self.diff_pane.visible = false;
            side.visible = true;
            self.normal_focus = NormalFocus::SideChat;
        }
        None
    }

    pub(super) fn handle_side_chat_interrupt(&mut self) -> Option<AppAction> {
        let side = self.side_chat.as_mut()?;
        if side.streaming {
            side.interrupt();
            Some(AppAction::CancelSideChat)
        } else if !side.input.is_empty() {
            side.input.clear();
            None
        } else {
            side.visible = false;
            self.normal_focus = NormalFocus::Composer;
            None
        }
    }

    pub(super) fn handle_side_chat_paste(&mut self, text: &str) {
        if let Some(side) = self.side_chat.as_mut() {
            side.input.insert_str(text);
        }
    }

    pub(super) fn scroll_side_chat(&mut self, lines: u16, up: bool) {
        if let Some(side) = self.side_chat.as_mut() {
            side.scroll_by(lines, up);
        }
    }

    pub(super) fn handle_side_chat_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if let Some(command) = self.keymap.resolve(&key) {
            return self.execute_side_chat_command(command);
        }
        if let Some(ch) = plain_char(key)
            && let Some(side) = self.side_chat.as_mut()
        {
            side.input.insert_char(ch);
        }
        None
    }

    fn execute_side_chat_command(&mut self, command: CommandId) -> Option<AppAction> {
        match command {
            CommandId::ToggleSideChat => self.toggle_side_chat(),

            CommandId::DismissOverlay => {
                self.unfocus_side_chat();
                None
            }

            CommandId::Submit => self.submit_side_chat_input(),

            CommandId::PasteClipboard => Some(AppAction::PasteClipboard),

            CommandId::ToggleExpand => {
                self.transcript.expanded = !self.transcript.expanded;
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
                self.execute_side_input_command(other);
                None
            }
        }
    }

    fn submit_side_chat_input(&mut self) -> Option<AppAction> {
        let side = self.side_chat.as_mut()?;
        if side.streaming {
            return None;
        }
        let raw = side.input.take_text();
        let prompt = raw.trim().to_owned();
        if prompt.is_empty() {
            return None;
        }
        side.entries.push(TranscriptEntry::User(prompt.clone()));
        side.streaming = true;
        side.scroll.reset();
        Some(AppAction::SubmitSideChat { prompt })
    }

    fn execute_side_input_command(&mut self, command: CommandId) {
        let Some(side) = self.side_chat.as_mut() else {
            return;
        };
        match command {
            CommandId::Backspace => side.input.backspace(),
            CommandId::Delete | CommandId::DeleteOrEof => side.input.delete(),
            CommandId::HistoryPrev => _ = side.input.move_up(),
            CommandId::HistoryNext => _ = side.input.move_down(),
            other => _ = apply_text_input_command(&mut side.input, other),
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::message::Message;
    use serde_json::json;

    use crate::app::{AppAction, ToolCallStatus, TranscriptEntry};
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
        use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};

        use crate::app::{FocusTarget, NormalFocus};

        let mut app = test_app();
        app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
            name: "worker-1".into(),
            description: "running".into(),
            profile: None,
            model: "test-model".into(),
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
            FocusTarget::Normal(NormalFocus::SideChat)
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
            FocusTarget::Normal(NormalFocus::SideChat)
        );
        app.handle_paste(" again".into());
        assert_eq!(
            app.side_chat().expect("side").input(),
            "pasted into side again"
        );
    }
}
