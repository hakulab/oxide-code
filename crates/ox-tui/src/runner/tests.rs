use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use futures_util::stream;
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use tokio::sync::mpsc;

use ox_core::agent::{
    Agent, AgentConfig, AgentEvent, AgentEventStream, AgentStopReason, SteeringMode,
    SteeringReceiver,
};
use ox_core::client::{
    ClientError, EventStream as WireEventStream, Request, ResponseEvent, StopReason, Usage, Wire,
};
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::message::Message;
use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginError};
use ox_core::state::StateStore;
use ox_core::tools::{ToolContext, ToolRegistry};

use crate::app::{App, AppStatus, TranscriptEntry};
use crate::input::command::StatsRange;

use super::{
    ActiveTurn, EditorOutcome, LoopHandlers, MAX_SHELL_OUTPUT_BYTES, enter_screen,
    format_shell_output, handle_show_stats, leave_screen, open_in_external_editor_with,
    record_turn_usage, run_local_shell_command, run_loop,
};

const RUN_LOOP_TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// [`TestBackend`] wrapper that sends `Ctrl+C` once the rendered buffer satisfies `predicate`.
struct QuitOnRenderBackend<P> {
    inner: TestBackend,
    predicate: P,
    quit_tx: Option<mpsc::UnboundedSender<io::Result<Event>>>,
}

impl<P: Fn(&str) -> bool> QuitOnRenderBackend<P> {
    fn new(
        width: u16,
        height: u16,
        quit_tx: mpsc::UnboundedSender<io::Result<Event>>,
        predicate: P,
    ) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            predicate,
            quit_tx: Some(quit_tx),
        }
    }

    fn buffer_text(&self) -> String {
        let buf = self.inner.buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }
}

impl<P: Fn(&str) -> bool> Backend for QuitOnRenderBackend<P> {
    type Error = <TestBackend as Backend>::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<Pos: Into<Position>>(
        &mut self,
        position: Pos,
    ) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()?;
        if self.quit_tx.is_some()
            && (self.predicate)(&self.buffer_text())
            && let Some(tx) = self.quit_tx.take()
        {
            _ = tx.send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))));
        }
        Ok(())
    }
}

struct StaticWire;

#[async_trait]
impl Wire for StaticWire {
    async fn stream(&self, _req: Request) -> Result<WireEventStream, ClientError> {
        let events = vec![
            Ok(ResponseEvent::TextDelta("pong".into())),
            Ok(ResponseEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            })),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ];
        Ok(Box::pin(stream::iter(events)))
    }
}

#[tokio::test]
async fn run_loop_submits_prompt_streams_response_and_quits() {
    let mut app = App::new("gemini-4-hydrogen");

    let agent = Agent::new(
        Arc::new(StaticWire),
        Arc::new(ToolRegistry::new()),
        ToolContext::new(PathBuf::from(".")),
        AgentConfig::new("gemini-4-hydrogen"),
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
        text.contains("pong") && !text.contains("streaming") && !text.contains("thinking")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('p'),
        KeyModifiers::NONE,
    ))))
    .expect("send key");
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))))
    .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |messages, steering| agent.run_with_steering(messages, steering),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once response finishes")
    .expect("run_loop should succeed");

    assert!(app.should_quit());
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::User("p".into()),
            TranscriptEntry::Assistant("pong".into()),
        ]
    );
    assert_eq!(app.usage().input_tokens, 10);
    assert_eq!(app.usage().output_tokens, 5);
}

#[tokio::test]
async fn run_loop_recovers_to_idle_on_unexpected_stream_close() {
    let mut app = App::new("gpt-6.2");

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
        text.contains("agent stream ended unexpectedly")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    ))))
    .expect("send key");
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))))
    .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once stream error renders")
    .expect("run_loop should succeed");

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(!app.is_busy());
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::User("a".into()),
            TranscriptEntry::System("error: agent stream ended unexpectedly".into()),
        ]
    );
}

#[tokio::test]
async fn run_loop_handles_non_key_eof_and_event_errors() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("claude-sonnet-5-5");

    let mut events = Box::pin(stream::iter(vec![Ok(Event::Resize(80, 12))]));
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("EOF on event stream should exit cleanly");

    let mut err_events = Box::pin(stream::iter(vec![Err(io::Error::other("tty closed"))]));
    let err = run_loop(
        &mut terminal,
        &mut app,
        &mut err_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect_err("event stream error should propagate");
    assert!(err.to_string().contains("tty closed"));
}

#[tokio::test]
async fn run_loop_clears_terminal_on_ctrl_l() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

    for i in 1..=3 {
        app.submit_user_message(format!("turn-{i}"), Vec::new());
        app.apply_agent_event(ox_core::agent::AgentEvent::Done {
            reason: ox_core::agent::AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::CONTROL,
        ))),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))),
    ]));

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should handle Ctrl+L cleanly");

    assert_eq!(app.hidden_turns(), 1);
    assert!(app.should_quit());
}

#[tokio::test]
async fn run_loop_updates_external_statusline_asynchronously() {
    let mut app = App::new("gemini-4-hydrogen").with_statusline(
        crate::render::statusline::StatusLineConfig::with_command(vec![
            "sh".into(),
            "-c".into(),
            "printf 'async-status-ok'".into(),
        ]),
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, |text| text.contains("async-status-ok"));
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once external statusline renders")
    .expect("run_loop should succeed");

    assert_eq!(app.external_statusline(), Some("async-status-ok"));
}

#[tokio::test]
async fn run_loop_updates_command_status_segments_asynchronously() {
    let cmd = vec!["sh".into(), "-c".into(), "printf 'async-seg-ok'".into()];
    let mut app = App::new("gemini-4-hydrogen").with_statusline(
        crate::render::statusline::StatusLineConfig::with_segments(
            vec![crate::render::statusline::StatusSegment::Command(
                cmd.clone(),
            )],
            vec![],
        ),
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, |text| text.contains("async-seg-ok"));
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once command segment renders")
    .expect("run_loop should succeed");

    assert_eq!(
        app.command_segment_outputs().get(&cmd).map(String::as_str),
        Some("async-seg-ok")
    );
}

#[test]
fn open_in_external_editor_with_round_trips_strips_newline_and_reports_errors() {
    let temp = tempfile::TempDir::new().expect("create tempdir");

    // Script appends " updated\n" to the file passed as $1.
    let lf_script = temp.path().join("edit_lf.sh");
    std::fs::write(
        &lf_script,
        "content=$(cat \"$1\")\nprintf '%s updated\\n' \"$content\" > \"$1\"\n",
    )
    .expect("write lf script");
    let edited = open_in_external_editor_with(&format!("sh {}", lf_script.display()), "draft")
        .expect("LF editor round-trip should succeed");
    assert_eq!(edited, "draft updated");

    // Script writes CRLF trailing newline.
    let crlf_script = temp.path().join("edit_crlf.sh");
    std::fs::write(&crlf_script, "printf 'hello\\r\\n' > \"$1\"\n").expect("write crlf script");
    let edited_crlf = open_in_external_editor_with(&format!("sh {}", crlf_script.display()), "")
        .expect("CRLF editor round-trip should succeed");
    assert_eq!(edited_crlf, "hello");

    // Non-zero exit status returns an error.
    let fail_script = temp.path().join("edit_fail.sh");
    std::fs::write(&fail_script, "exit 1\n").expect("write fail script");
    let err = open_in_external_editor_with(&format!("sh {}", fail_script.display()), "draft")
        .expect_err("non-zero editor exit should error");
    assert!(err.to_string().contains("exited with status"));

    // Empty editor command returns an error.
    let empty_err =
        open_in_external_editor_with("   ", "draft").expect_err("empty command should error");
    assert!(empty_err.to_string().contains("empty"));
}

#[tokio::test]
async fn run_loop_handles_open_editor_ok_and_err() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

    // Ok path updates the input buffer with the edited text.
    let mut ok_events = Box::pin(stream::iter(vec![
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        ))),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))),
    ]));
    run_loop(
        &mut terminal,
        &mut app,
        &mut ok_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(format!("{initial}from editor"))),
    )
    .await
    .expect("run_loop should handle Ok editor result");
    assert_eq!(app.input(), "from editor");

    // Recoverable editor failure appends a system message without crashing.
    let mut err_app = App::new("gemini-4-hydrogen");
    let mut err_events = Box::pin(stream::iter(vec![
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        ))),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))),
    ]));
    run_loop(
        &mut terminal,
        &mut err_app,
        &mut err_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, _| Ok(EditorOutcome::Failed(anyhow::anyhow!("editor crashed"))),
    )
    .await
    .expect("run_loop should handle recoverable editor error");
    assert_eq!(
        err_app.entries(),
        &[TranscriptEntry::System(
            "editor failed: editor crashed".into()
        )]
    );

    // Fatal terminal restore error propagates out of run_loop.
    let mut fatal_app = App::new("gemini-4-hydrogen");
    let mut fatal_events = Box::pin(stream::iter(vec![Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('g'),
        KeyModifiers::CONTROL,
    )))]));
    let fatal_err = run_loop(
        &mut terminal,
        &mut fatal_app,
        &mut fatal_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, _| anyhow::bail!("failed to restore terminal"),
    )
    .await
    .expect_err("fatal terminal error should propagate");
    assert!(fatal_err.to_string().contains("failed to restore terminal"));
}

#[tokio::test]
async fn run_loop_forwards_mouse_wheel_events_to_app() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::NONE,
        ))),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('i'),
            KeyModifiers::NONE,
        ))),
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))),
    ]));

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should handle mouse wheel events");

    assert_eq!(app.input(), "hi");
    assert_eq!(app.scroll(), 3);
    assert!(app.should_quit());
}

#[test]
fn enter_and_leave_screen_toggle_keyboard_enhancement() {
    let mut enabled = Vec::new();
    enter_screen(&mut enabled, false, true).expect("enter_screen should succeed");
    let enter_seq = String::from_utf8(enabled).expect("valid utf-8");
    assert!(
        enter_seq.contains("\x1b[>1u"),
        "expected Kitty keyboard enhancement push sequence, got: {enter_seq:?}"
    );

    let mut leave_enabled = Vec::new();
    leave_screen(&mut leave_enabled, false, true).expect("leave_screen should succeed");
    let leave_seq = String::from_utf8(leave_enabled).expect("valid utf-8");
    assert!(
        leave_seq.contains("\x1b[<1u"),
        "expected Kitty keyboard enhancement pop sequence, got: {leave_seq:?}"
    );

    let mut disabled = Vec::new();
    enter_screen(&mut disabled, false, false).expect("enter_screen should succeed");
    leave_screen(&mut disabled, false, false).expect("leave_screen should succeed");
    let disabled_seq = String::from_utf8(disabled).expect("valid utf-8");
    assert!(!disabled_seq.contains("\x1b[>1u"));
    assert!(!disabled_seq.contains("\x1b[<1u"));
}

#[tokio::test]
async fn run_loop_with_fork_handles_ok_none_and_error() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("test-model").with_messages(vec![
        Message::user("turn 0"),
        Message::assistant("reply 0"),
        Message::user("turn 1"),
    ]);

    let mut raw_events = Vec::new();
    for cmd in ["/fork 0", "/fork", "/fork"] {
        for ch in cmd.chars() {
            raw_events.push(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            ))));
        }
        raw_events.push(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
    }
    let mut events = futures_util::stream::iter(raw_events);

    let mut call_idx = 0usize;
    super::run_loop_with_fork(
        &mut terminal,
        &mut app,
        &mut events,
        LoopHandlers {
            start_turn: |_, _| -> AgentEventStream { Box::pin(futures_util::stream::empty()) },
            on_rewind: |_: usize, _: &[Message]| Ok(()),
            open_editor: |_: &mut Terminal<TestBackend>, _: &str| {
                Ok(EditorOutcome::Updated(String::new()))
            },
            fork_session: |turn| {
                let current = call_idx;
                call_idx += 1;
                match current {
                    0 => {
                        assert_eq!(turn, Some(0));
                        Ok(Some(("fork-1".into(), Some(vec![Message::user("turn 0")]))))
                    }
                    1 => Ok(None),
                    _ => Err(anyhow::anyhow!("sqlite busy")),
                }
            },
            on_compact: |_, _| -> super::CompactFuture<'_> {
                Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) })
            },
        },
    )
    .await
    .expect("run_loop_with_fork should succeed");

    assert_eq!(app.messages(), &[Message::user("turn 0")]);
    let system_msgs: Vec<&str> = app
        .entries()
        .iter()
        .filter_map(|e| match e {
            crate::app::TranscriptEntry::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        system_msgs
            .iter()
            .any(|s| s.contains("Forked session -> fork-1"))
    );
    assert!(system_msgs.iter().any(|s| s.contains("cannot fork")));
    assert!(
        system_msgs
            .iter()
            .any(|s| s.contains("fork failed: sqlite busy"))
    );
}

#[tokio::test]
async fn run_loop_forwards_queue_and_interrupt_steering_while_busy() {
    let mut app = App::new("gemini-4-hydrogen");
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<(String, SteeringMode)>();

    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| text.contains("steered ok"));
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    // Submit initial prompt to start an in-flight turn.
    for ch in "go".chars() {
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
    }
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))))
    .expect("send enter");

    // While busy, send queued steering via Enter and interrupt steering via Ctrl+Enter.
    for ch in "q".chars() {
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
    }
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))))
    .expect("send queue steer");

    for ch in "i".chars() {
        tx.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
    }
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::CONTROL,
    ))))
    .expect("send interrupt steer");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            move |_messages, mut steering| {
                let steer_tx = steer_tx.clone();
                Box::pin(stream::once(async move {
                    for _ in 0..2 {
                        if let Some(item) = steering.recv().await {
                            _ = steer_tx.send(item);
                        }
                    }
                    AgentEvent::TextDelta("steered ok".into())
                }))
            },
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once steered response renders")
    .expect("run_loop should succeed");

    assert_eq!(
        steer_rx.try_recv().ok(),
        Some(("q".into(), SteeringMode::Queue))
    );
    assert_eq!(
        steer_rx.try_recv().ok(),
        Some(("i".into(), SteeringMode::Interrupt))
    );
    assert!(steer_rx.try_recv().is_err());
    assert_eq!(app.history(), &["go", "q", "i"]);
}

#[tokio::test]
async fn run_loop_invokes_rewind_callback_and_surfaces_errors() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

    app.submit_user_message("first".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first"), Message::assistant("reply 1")],
    });
    app.submit_user_message("second".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![
            Message::user("first"),
            Message::assistant("reply 1"),
            Message::user("second"),
            Message::assistant("reply 2"),
        ],
    });

    let mut key_events: Vec<io::Result<Event>> = "/rewind"
        .chars()
        .map(|ch| {
            Ok(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )))
        })
        .collect();
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))));
    key_events.push(Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    ))));

    let mut events = Box::pin(stream::iter(key_events));
    let mut observed: Option<(usize, usize)> = None;

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |turn_index, messages| {
            observed = Some((turn_index, messages.len()));
            Err("sqlite locked".into())
        },
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should handle rewind cleanly");

    assert_eq!(observed, Some((1, 2)));
    assert_eq!(app.input(), "second");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "failed to rewind session: sqlite locked".into()
        ))
    );
}

#[tokio::test]
async fn run_loop_routes_paste_and_expands_chips_for_external_editor() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = App::new("gemini-4-hydrogen");

    let pasted = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    let expected_expanded = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Paste(pasted)),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        ))),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))),
    ]));

    let mut editor_seen: Option<String> = None;
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| {
            editor_seen = Some(initial.to_owned());
            Ok(EditorOutcome::Updated("edited".into()))
        },
    )
    .await
    .expect("run_loop should handle paste and external editor cleanly");

    assert_eq!(editor_seen.as_deref(), Some(expected_expanded.as_str()));
    assert_eq!(app.input(), "edited");
}

#[tokio::test]
async fn run_local_shell_command_merges_stderr_preserves_exit_code_and_truncates_utf8() {
    let (output, code) =
        run_local_shell_command("printf 'out'; printf 'err' >&2; exit 7", None).await;
    assert_eq!(code, Some(7));
    assert_eq!(output, "out\nerr");

    // Multi-byte UTF-8 char ('é' = 2 bytes) straddling the 64 KiB boundary must not emit
    // Unicode replacement characters.
    let mut payload = vec![b'a'; MAX_SHELL_OUTPUT_BYTES - 1];
    payload.extend_from_slice("é tail".as_bytes());
    let formatted = format_shell_output(&payload, b"");
    assert!(!formatted.contains(char::REPLACEMENT_CHARACTER));
    assert!(formatted.ends_with("\n... [output truncated at 64 KiB]"));
}

#[test]
fn record_turn_usage_and_handle_show_stats_cover_store_and_fallback() {
    let mut no_store_app = App::new("gemini-4-hydrogen");
    record_turn_usage(
        &no_store_app,
        Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        },
    );
    handle_show_stats(&mut no_store_app, StatsRange::All);
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no state store configured")
    ));

    let store = Arc::new(Mutex::new(
        StateStore::open_in_memory().expect("open in-memory state store"),
    ));
    let mut app = App::new("gemini-4-hydrogen")
        .with_provider("google")
        .with_session_id("session-1")
        .with_state_store(Arc::clone(&store));
    record_turn_usage(
        &app,
        Usage {
            input_tokens: 120,
            output_tokens: 45,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            ..Usage::default()
        },
    );
    handle_show_stats(&mut app, StatsRange::Day);
    let Some(TranscriptEntry::Markdown(rendered)) = app.entries().last() else {
        panic!("expected markdown stats summary entry");
    };
    assert!(rendered.contains("## Usage Statistics (Last 24 hours)"));
    assert!(rendered.contains("| Turns | 1 |"));
    assert!(rendered.contains("| `gemini-4-hydrogen` | 1 | 120 | 45 | 10 | 5 |"));
}

#[test]
fn copy_and_report_to_formats_singular_plural_large_and_error() {
    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut app = App::new("test-model");
    let mut buf = Vec::new();
    super::copy_and_report_to(&mut app, &mut buf, "one line");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 1 line (8 bytes) to clipboard".into()
        ))
    );

    buf.clear();
    super::copy_and_report_to(&mut app, &mut buf, "first\nsecond");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 2 lines (12 bytes) to clipboard".into()
        ))
    );

    buf.clear();
    let large = "x".repeat(crate::clipboard::OSC52_LARGE_PAYLOAD_BYTES + 1);
    super::copy_and_report_to(&mut app, &mut buf, &large);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Copied 1 line ({} bytes) to clipboard (large payload may be truncated by terminal)",
            large.len()
        )))
    );

    let mut failing = FailingWriter;
    super::copy_and_report_to(&mut app, &mut failing, "hello");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "failed to copy to clipboard: broken pipe".into()
        ))
    );
}

#[test]
fn write_file_and_report_creates_parents_and_reports_counts() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("nested").join("export.md");
    let mut app = App::new("test-model");

    super::write_file_and_report(&mut app, &path, "line 1\nline 2\n");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read exported file"),
        "line 1\nline 2\n"
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Exported 2 lines (14 bytes) to {}",
            path.display()
        )))
    );
}

#[test]
fn apply_plugin_command_outcome_handles_markdown_system_prompt_and_error() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn {
        stream: None,
        steering: None,
    };
    let mut started = Vec::new();
    let mut handlers = LoopHandlers {
        start_turn: |messages: Vec<Message>, _rx: SteeringReceiver| {
            started.push(messages);
            Box::pin(futures_util::stream::empty()) as AgentEventStream
        },
        on_rewind: |_: usize, _: &[Message]| Ok::<(), String>(()),
        open_editor: |_: &mut Terminal<TestBackend>, _: &str| {
            Ok::<_, anyhow::Error>(EditorOutcome::Updated(String::new()))
        },
        fork_session: |_: Option<usize>| {
            Ok::<Option<(String, Option<Vec<Message>>)>, anyhow::Error>(None)
        },
        on_compact: |_: Option<String>, _: Vec<Message>| {
            Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) })
                as super::CompactFuture<'_>
        },
    };

    super::apply_plugin_command_outcome(
        super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Ok(PluginCommandOutput {
                content: "## Custom Stats".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Markdown("## Custom Stats".into()))
    );

    super::apply_plugin_command_outcome(
        super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Ok(PluginCommandOutput {
                content: "done".into(),
                description: None,
                mode: PluginCommandOutputMode::System,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("done".into()))
    );

    super::apply_plugin_command_outcome(
        super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Err(PluginError::Closed),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("plugin `ox-stats` command `/stats` failed")
    ));

    super::apply_plugin_command_outcome(
        super::PluginCommandOutcome {
            plugin: "ox-prompts".into(),
            command: "review".into(),
            result: Ok(PluginCommandOutput {
                content: "Review this PR".into(),
                description: None,
                mode: PluginCommandOutputMode::Prompt,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(started.len(), 1);
    assert!(active_turn.stream.is_some());
}

#[test]
fn apply_compact_result_replaces_messages_and_handles_errors() {
    let mut app = App::new("test-model").with_messages(vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ]);
    app.apply_agent_event(ox_core::agent::AgentEvent::TurnUsage(Usage {
        input_tokens: 9_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 9_000);

    let compacted_messages = vec![
        Message::user("<compaction-summary>\nSummary body\n</compaction-summary>"),
        Message::user("second"),
    ];
    let outcome = CompactionOutcome {
        before_messages: 3,
        after_messages: 2,
        summary: "<compaction-summary>\nSummary body\n</compaction-summary>".into(),
        trigger: CompactionTrigger::Manual,
        compacted_prefix_len: 2,
    };
    super::apply_compact_result(&mut app, Ok((compacted_messages.clone(), outcome)));
    assert_eq!(app.messages(), compacted_messages.as_slice());
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Compacted context (manual): 3 -> 2 messages (55 chars summary)".into()
        ))
    );

    super::apply_compact_result(&mut app, Err(CompactionError::NothingToCompact));
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Nothing to compact yet.".into()))
    );

    super::apply_compact_result(&mut app, Err(CompactionError::EmptySummary));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("compaction failed:")
    ));
}

#[test]
fn enter_and_leave_screen_omit_mouse_capture_when_disabled() {
    let mut enable_mouse_seq = Vec::new();
    crossterm::execute!(&mut enable_mouse_seq, crossterm::event::EnableMouseCapture)
        .expect("encode EnableMouseCapture");
    let mut disable_mouse_seq = Vec::new();
    crossterm::execute!(
        &mut disable_mouse_seq,
        crossterm::event::DisableMouseCapture
    )
    .expect("encode DisableMouseCapture");

    let mut entered_without_mouse = Vec::new();
    super::enter_screen(&mut entered_without_mouse, false, false)
        .expect("enter_screen without mouse");
    assert!(
        !entered_without_mouse
            .windows(enable_mouse_seq.len())
            .any(|w| w == enable_mouse_seq.as_slice()),
        "enter_screen with mouse_capture=false must omit EnableMouseCapture"
    );

    let mut entered_with_mouse = Vec::new();
    super::enter_screen(&mut entered_with_mouse, true, false).expect("enter_screen with mouse");
    assert!(
        entered_with_mouse
            .windows(enable_mouse_seq.len())
            .any(|w| w == enable_mouse_seq.as_slice()),
        "enter_screen with mouse_capture=true must emit EnableMouseCapture"
    );

    let mut left_without_mouse = Vec::new();
    super::leave_screen(&mut left_without_mouse, false, false).expect("leave_screen without mouse");
    assert!(
        !left_without_mouse
            .windows(disable_mouse_seq.len())
            .any(|w| w == disable_mouse_seq.as_slice()),
        "leave_screen with mouse_capture=false must omit DisableMouseCapture"
    );

    let mut left_with_mouse = Vec::new();
    super::leave_screen(&mut left_with_mouse, true, false).expect("leave_screen with mouse");
    assert!(
        left_with_mouse
            .windows(disable_mouse_seq.len())
            .any(|w| w == disable_mouse_seq.as_slice()),
        "leave_screen with mouse_capture=true must emit DisableMouseCapture"
    );
}

#[tokio::test]
async fn run_loop_forwards_dynamic_plugin_hints_into_active_hint() {
    let (hint_tx, hint_rx) = mpsc::unbounded_channel();
    let mut app = App::new("gemini-4-hydrogen").with_plugin_hint_receiver(hint_rx);

    hint_tx
        .send((
            "git-helper".to_owned(),
            ox_core::plugin::PluginHint {
                id: "diff-tip".to_owned(),
                text: "\x1b[32mRun /diff\x1b[0m\nto inspect changes".to_owned(),
                priority: 50,
            },
        ))
        .expect("send dynamic hint");
    drop(hint_tx);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, |text| {
        text.contains("Run /diff to inspect changes")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once plugin hint renders")
    .expect("run_loop should succeed");

    let active = app.active_hint().expect("plugin hint should be active");
    assert_eq!(active.id, "git-helper:diff-tip");
    assert_eq!(active.text, "Run /diff to inspect changes");
}
