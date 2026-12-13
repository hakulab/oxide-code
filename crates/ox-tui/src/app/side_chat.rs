//! Concurrent multi-turn Side Chat pane state and key handling for [`App`].

use std::cell::{Cell, RefCell};

use crossterm::event::KeyEvent;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::message::Message;

use super::events::{
    apply_stream_event_to_entries, cancel_running_tool_calls, messages_to_transcript_entries,
};
use super::{App, AppAction, TranscriptEntry};
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::input::text_input::TextInput;
use crate::render::markdown::MarkdownCache;

/// Default number of lines scrolled by `PageUp` and `PageDown` before a side pane frame renders.
const DEFAULT_SIDE_PAGE_SCROLL_STEP: u16 = 5;

/// State of the concurrent multi-turn Side Chat pane.
#[derive(Debug)]
pub struct SideChatState {
    /// Persisted child session identifier, or `None` in ephemeral fallback mode.
    pub session_id: Option<String>,
    /// Display title shown in the side pane header.
    pub title: String,
    /// Full conversation history passed to `AgentSpawner::spawn_stream` (forked prefix + side turns).
    pub messages: Vec<Message>,
    /// Visible side transcript starting with the fork divider followed by side-chat turns only.
    pub entries: Vec<TranscriptEntry>,
    pub(crate) input: TextInput,
    /// Scroll offset in lines from the bottom of the side transcript (`0` = bottom).
    pub scroll: u16,
    pub(crate) viewport_height: Cell<u16>,
    pub(crate) markdown_caches: RefCell<Vec<MarkdownCache>>,
    /// Whether a side-chat agent turn is currently streaming.
    pub streaming: bool,
    /// Whether the side-chat pane is shown (wide split or focused narrow drawer).
    pub visible: bool,
    /// Whether keyboard input is currently routed to the side-chat composer.
    pub focused: bool,
}

impl SideChatState {
    /// Creates a new visible, focused [`SideChatState`] from `messages` with the first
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
            scroll: 0,
            viewport_height: Cell::new(0),
            markdown_caches: RefCell::new(Vec::new()),
            streaming: false,
            visible: true,
            focused: true,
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
        self.viewport_height.get()
    }

    pub(crate) const fn markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.markdown_caches
    }

    pub(crate) fn page_scroll_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height == 0 {
            DEFAULT_SIDE_PAGE_SCROLL_STEP
        } else {
            height.saturating_sub(2).max(1)
        }
    }

    pub(crate) const fn scroll_by(&mut self, lines: u16, up: bool) {
        self.scroll = if up {
            self.scroll.saturating_add(lines)
        } else {
            self.scroll.saturating_sub(lines)
        };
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
                | AgentEvent::Compacted { .. },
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
        self.scroll = 0;
    }
}

fn forked_divider_label(forked_count: usize) -> String {
    let noun = if forked_count == 1 {
        "message"
    } else {
        "messages"
    };
    format!("Forked from main ({forked_count} {noun})")
}

impl App {
    /// Returns the active Side Chat pane state, if opened.
    #[must_use]
    pub const fn side_chat(&self) -> Option<&SideChatState> {
        self.side_chat.as_ref()
    }

    /// Returns `true` when the Side Chat pane is both visible and focused for keyboard input.
    #[must_use]
    pub fn is_side_chat_focused(&self) -> bool {
        self.side_chat
            .as_ref()
            .is_some_and(|side| side.visible && side.focused)
    }

    /// Opens (or replaces) the concurrent Side Chat pane and focuses it.
    pub fn open_side_chat(
        &mut self,
        session_id: Option<String>,
        title: String,
        messages: Vec<Message>,
        forked_prefix_len: usize,
    ) {
        self.side_chat = Some(SideChatState::new(
            session_id,
            title,
            messages,
            forked_prefix_len,
        ));
    }

    /// Shows and focuses an existing Side Chat pane, returning `true` when one was open.
    pub fn focus_side_chat(&mut self) -> bool {
        let Some(side) = self.side_chat.as_mut() else {
            return false;
        };
        side.visible = true;
        side.focused = true;
        true
    }

    /// Returns keyboard focus to the main pane without cancelling an active side stream.
    pub fn unfocus_side_chat(&mut self) {
        if let Some(side) = self.side_chat.as_mut() {
            side.focused = false;
        }
    }

    /// Closes and clears the Side Chat pane (persisted SQLite history remains intact).
    pub fn close_side_chat(&mut self) {
        self.side_chat = None;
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
        if side.visible {
            side.focused = !side.focused;
        } else {
            side.visible = true;
            side.focused = true;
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
            side.focused = false;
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
        side.scroll = 0;
        Some(AppAction::SubmitSideChat { prompt })
    }

    fn execute_side_input_command(&mut self, command: CommandId) {
        let Some(side) = self.side_chat.as_mut() else {
            return;
        };
        match command {
            CommandId::InsertNewline => side.input.insert_char('\n'),
            CommandId::Backspace => side.input.backspace(),
            CommandId::Delete | CommandId::DeleteOrEof => side.input.delete(),
            CommandId::MoveCursorLeft => side.input.move_left(),
            CommandId::MoveCursorRight => side.input.move_right(),
            CommandId::MoveWordLeft => side.input.move_word_left(),
            CommandId::MoveWordRight => side.input.move_word_right(),
            CommandId::MoveLineStart => side.input.move_line_start(),
            CommandId::MoveLineEnd => side.input.move_line_end(),
            CommandId::MoveCursorHome => side.input.move_home(),
            CommandId::MoveCursorEnd => side.input.move_end(),
            CommandId::KillWordLeft => side.input.kill_word_left(),
            CommandId::KillWordRight => side.input.kill_word_right(),
            CommandId::KillToLineStart => side.input.kill_to_line_start(),
            CommandId::KillToLineEnd => side.input.kill_to_line_end(),
            CommandId::Yank => side.input.yank(),
            CommandId::Undo => _ = side.input.undo(),
            CommandId::Redo => _ = side.input.redo(),
            CommandId::HistoryPrev => _ = side.input.move_up(),
            CommandId::HistoryNext => _ = side.input.move_down(),
            _ => {}
        }
    }
}
