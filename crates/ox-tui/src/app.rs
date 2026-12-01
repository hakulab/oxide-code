//! Pure Elm / TEA-style state machine for the terminal UI.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::Usage;
use ox_core::message::Message;

/// Number of lines scrolled by `PageUp` and `PageDown`.
const PAGE_SCROLL_STEP: u16 = 5;

/// Execution status of a tool call displayed in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// Tool is currently running.
    Running,
    /// Tool completed successfully with textual output.
    Ok(String),
    /// Tool failed with an error message.
    Error(String),
}

/// A single rendered entry in the conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    /// Prompt submitted by the user.
    User(String),
    /// Reasoning / thinking text streamed by the model.
    Thinking(String),
    /// Plain text response streamed by the model.
    Assistant(String),
    /// Tool invocation and its current status.
    ToolCall {
        /// Tool call identifier from the model.
        id: String,
        /// Tool name.
        name: String,
        /// Current execution status.
        status: ToolCallStatus,
    },
    /// Informational notice or error from the harness.
    System(String),
}

/// High-level activity state shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppStatus {
    /// Ready for user input.
    Idle,
    /// Waiting for model output or streaming reasoning text.
    Thinking,
    /// Streaming assistant response text.
    Streaming,
    /// Executing a tool call.
    RunningTool(String),
}

/// Side-effect requested by [`App::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    /// Submit a user prompt to the agent.
    Submit(String),
    /// Exit the TUI cleanly.
    Quit,
}

/// State of the interactive terminal UI.
#[derive(Debug, Clone)]
pub struct App {
    model: String,
    entries: Vec<TranscriptEntry>,
    messages: Vec<Message>,
    input: String,
    cursor: usize,
    scroll: u16,
    status: AppStatus,
    usage: Usage,
    should_quit: bool,
}

impl App {
    /// Creates a new idle [`App`] for `model`.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            entries: Vec::new(),
            messages: Vec::new(),
            input: String::new(),
            cursor: 0,
            scroll: 0,
            status: AppStatus::Idle,
            usage: Usage::default(),
            should_quit: false,
        }
    }

    /// Returns the active model identifier.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the transcript entries in chronological order.
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// Returns the full conversation history passed to the agent.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Returns the current input buffer contents.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// Returns the cursor byte offset within [`Self::input`].
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Returns the scroll offset in lines from the bottom of the transcript.
    pub const fn scroll(&self) -> u16 {
        self.scroll
    }

    /// Returns the current activity status.
    pub const fn status(&self) -> &AppStatus {
        &self.status
    }

    /// Returns the cumulative token usage across turns.
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    /// Returns `true` once the user has requested to quit.
    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Returns `true` while an agent turn is in progress.
    pub const fn is_busy(&self) -> bool {
        !matches!(self.status, AppStatus::Idle)
    }

    /// Records a submitted user prompt, transitions to thinking, and returns the conversation
    /// messages to send to the agent.
    pub fn submit_user_message(&mut self, text: String) -> Vec<Message> {
        self.entries.push(TranscriptEntry::User(text.clone()));
        self.messages.push(Message::user(text));
        self.status = AppStatus::Thinking;
        self.scroll = 0;
        self.messages.clone()
    }

    /// Applies an incremental [`AgentEvent`] to the UI state.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => {
                if text.is_empty() {
                    return;
                }
                self.status = AppStatus::Streaming;
                if let Some(TranscriptEntry::Assistant(existing)) = self.entries.last_mut() {
                    existing.push_str(&text);
                } else {
                    self.entries.push(TranscriptEntry::Assistant(text));
                }
            }

            AgentEvent::ThinkingDelta(text) => {
                if text.is_empty() {
                    return;
                }
                self.status = AppStatus::Thinking;
                if let Some(TranscriptEntry::Thinking(existing)) = self.entries.last_mut() {
                    existing.push_str(&text);
                } else {
                    self.entries.push(TranscriptEntry::Thinking(text));
                }
            }

            AgentEvent::ToolCallStart { id, name, .. } => {
                self.status = AppStatus::RunningTool(name.clone());
                self.entries.push(TranscriptEntry::ToolCall {
                    id,
                    name,
                    status: ToolCallStatus::Running,
                });
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                let next_status = if is_error {
                    ToolCallStatus::Error(content)
                } else {
                    ToolCallStatus::Ok(content)
                };
                if let Some(TranscriptEntry::ToolCall { status, .. }) =
                    self.entries.iter_mut().rev().find(
                        |entry| matches!(entry, TranscriptEntry::ToolCall { id, .. } if id == &call_id),
                    )
                {
                    *status = next_status;
                } else {
                    self.entries.push(TranscriptEntry::ToolCall {
                        id: call_id,
                        name,
                        status: next_status,
                    });
                }
                self.status = AppStatus::Thinking;
            }

            AgentEvent::TurnUsage(turn) => {
                self.usage.input_tokens = self.usage.input_tokens.saturating_add(turn.input_tokens);
                self.usage.output_tokens =
                    self.usage.output_tokens.saturating_add(turn.output_tokens);
                self.usage.reasoning_tokens = self
                    .usage
                    .reasoning_tokens
                    .saturating_add(turn.reasoning_tokens);
                self.usage.cache_read_tokens = self
                    .usage
                    .cache_read_tokens
                    .saturating_add(turn.cache_read_tokens);
                self.usage.cache_write_tokens = self
                    .usage
                    .cache_write_tokens
                    .saturating_add(turn.cache_write_tokens);
            }

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                self.messages = messages;
                self.status = AppStatus::Idle;
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    self.entries.push(TranscriptEntry::System(format!(
                        "max turns ({turns}) reached"
                    )));
                }
            }

            AgentEvent::Error(err) => {
                self.status = AppStatus::Idle;
                self.entries
                    .push(TranscriptEntry::System(format!("error: {err}")));
            }
        }
    }

    /// Handles a terminal key event and returns any [`AppAction`] for the runner to execute.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    self.should_quit = true;
                    return Some(AppAction::Quit);
                }

                KeyCode::Char('d') if self.input.is_empty() => {
                    self.should_quit = true;
                    return Some(AppAction::Quit);
                }

                _ => return None,
            }
        }

        match key.code {
            KeyCode::Esc => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }

            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.insert_char('\n');
                    return None;
                }
                if self.is_busy() || self.input.trim().is_empty() {
                    return None;
                }
                let text = std::mem::take(&mut self.input);
                self.cursor = 0;
                Some(AppAction::Submit(text))
            }

            KeyCode::Backspace => {
                self.delete_char_before_cursor();
                None
            }

            KeyCode::Delete => {
                self.delete_char_at_cursor();
                None
            }

            KeyCode::Left => {
                self.move_cursor_left();
                None
            }

            KeyCode::Right => {
                self.move_cursor_right();
                None
            }

            KeyCode::Home => {
                self.cursor = 0;
                None
            }

            KeyCode::End => {
                self.cursor = self.input.len();
                None
            }

            KeyCode::Up => {
                self.scroll = self.scroll.saturating_add(1);
                None
            }

            KeyCode::Down => {
                self.scroll = self.scroll.saturating_sub(1);
                None
            }

            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(PAGE_SCROLL_STEP);
                None
            }

            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(PAGE_SCROLL_STEP);
                None
            }

            KeyCode::Char(ch) => {
                self.insert_char(ch);
                None
            }

            _ => None,
        }
    }

    fn insert_char(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn delete_char_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_char_boundary(self.cursor);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete_char_at_cursor(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = self.next_char_boundary(self.cursor);
        self.input.drain(self.cursor..next);
    }

    fn move_cursor_left(&mut self) {
        self.cursor = self.prev_char_boundary(self.cursor);
    }

    fn move_cursor_right(&mut self) {
        self.cursor = self.next_char_boundary(self.cursor);
    }

    fn prev_char_boundary(&self, index: usize) -> usize {
        self.input[..index]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_char_boundary(&self, index: usize) -> usize {
        self.input[index..]
            .chars()
            .next()
            .map_or(self.input.len(), |ch| index + ch.len_utf8())
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};
    use ox_core::message::Message;

    use super::{App, AppAction, AppStatus, ToolCallStatus, TranscriptEntry};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn new_initializes_idle_state() {
        let app = App::new("gemini-4-hydrogen");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(app.entries(), []);
        assert_eq!(app.messages(), []);
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);
        assert_eq!(app.scroll(), 0);
        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(app.usage(), Usage::default());
        assert!(!app.should_quit());
        assert!(!app.is_busy());
    }

    #[test]
    fn submit_user_message_records_entry_and_sets_thinking() {
        let mut app = App::new("gpt-6.2");
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.scroll() > 0);

        let messages = app.submit_user_message("hello".into());
        assert_eq!(messages.len(), 1);
        assert_eq!(app.entries(), &[TranscriptEntry::User("hello".into())]);
        assert_eq!(app.status(), &AppStatus::Thinking);
        assert_eq!(app.scroll(), 0);
        assert!(app.is_busy());
    }

    #[test]
    fn apply_agent_event_handles_streaming_tools_usage_and_done() {
        let mut app = App::new("claude-sonnet-5-5");

        app.apply_agent_event(AgentEvent::ThinkingDelta(String::new()));
        app.apply_agent_event(AgentEvent::ThinkingDelta("plan ".into()));
        app.apply_agent_event(AgentEvent::ThinkingDelta("steps".into()));
        assert_eq!(app.status(), &AppStatus::Thinking);

        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
        });
        assert_eq!(app.status(), &AppStatus::RunningTool("read".into()));

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "contents".into(),
            is_error: false,
        });
        assert_eq!(app.status(), &AppStatus::Thinking);

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "orphan".into(),
            name: "bash".into(),
            content: "boom".into(),
            is_error: true,
        });

        app.apply_agent_event(AgentEvent::TextDelta(String::new()));
        app.apply_agent_event(AgentEvent::TextDelta("Hello ".into()));
        app.apply_agent_event(AgentEvent::TextDelta("world".into()));
        assert_eq!(app.status(), &AppStatus::Streaming);

        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 100,
            output_tokens: 40,
            reasoning_tokens: 10,
            cache_read_tokens: 5,
            cache_write_tokens: 2,
        }));
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 50,
            output_tokens: 20,
            ..Usage::default()
        }));

        let history = vec![Message::user("hi"), Message::assistant("Hello world")];
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: history.clone(),
        });

        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(app.messages(), history.as_slice());
        assert_eq!(
            app.usage(),
            Usage {
                input_tokens: 150,
                output_tokens: 60,
                reasoning_tokens: 10,
                cache_read_tokens: 5,
                cache_write_tokens: 2,
            }
        );
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::Thinking("plan steps".into()),
                TranscriptEntry::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    status: ToolCallStatus::Ok("contents".into()),
                },
                TranscriptEntry::ToolCall {
                    id: "orphan".into(),
                    name: "bash".into(),
                    status: ToolCallStatus::Error("boom".into()),
                },
                TranscriptEntry::Assistant("Hello world".into()),
            ]
        );
    }

    #[test]
    fn apply_agent_event_handles_max_turns_and_error() {
        let mut app = App::new("gemini-4-hydrogen");

        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 3,
            messages: Vec::new(),
        });
        app.apply_agent_event(AgentEvent::Error("wire timeout".into()));

        assert_eq!(app.status(), &AppStatus::Idle);
        assert_eq!(
            app.entries(),
            &[
                TranscriptEntry::System("max turns (3) reached".into()),
                TranscriptEntry::System("error: wire timeout".into()),
            ]
        );
    }

    #[test]
    fn handle_key_edits_input_and_submits() {
        let mut app = App::new("gpt-6.2");

        // Ignores non-press events.
        let release = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };
        assert_eq!(app.handle_key(release), None);
        assert_eq!(app.input(), "");

        // Type "hé" + move left + insert "!" + backspace + delete.
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('é')));
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.input(), "hié");

        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.input(), "hé");

        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(app.input(), "é");

        app.handle_key(key(KeyCode::End));
        app.handle_key(key(KeyCode::Right));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.input(), "é\n2");

        // Submit clears input and returns Submit action.
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit("é\n2".into()))
        );
        assert_eq!(app.input(), "");
        assert_eq!(app.cursor(), 0);

        // Empty or whitespace-only input does not submit.
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

        // Cannot submit while busy.
        app.submit_user_message("hi".into());
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    }

    #[test]
    fn handle_key_scrolls_and_quits() {
        let mut app = App::new("claude-sonnet-5-5");

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.scroll(), 1);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll(), 6);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll(), 5);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.scroll(), 0);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.scroll(), 0);

        // Ctrl+D quits only when input is empty.
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            None
        );
        assert!(!app.should_quit());

        // Ctrl+C always quits.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
        assert!(app.should_quit());

        // Esc also quits.
        let mut app2 = App::new("gemini-4-hydrogen");
        assert_eq!(app2.handle_key(key(KeyCode::Esc)), Some(AppAction::Quit));
        assert!(app2.should_quit());

        // Ctrl+D on empty input quits.
        let mut app3 = App::new("gpt-6.2");
        assert_eq!(
            app3.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(AppAction::Quit)
        );
        assert!(app3.should_quit());
    }
}
