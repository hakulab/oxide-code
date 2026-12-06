use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::stream;
use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::StopReason;
use ox_core::tools::{ToolContext, ToolRegistry};
use ratatui::backend::{Backend, ClearType, CrosstermBackend, TestBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Rect, Size};
use ratatui::{Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc;

use super::super::{EditorOutcome, FRAME_INTERVAL, SyncOutputBackend, draw_synchronized, run_loop};
use super::{QuitOnRenderBackend, RUN_LOOP_TEST_TIMEOUT, SnapshotBackend, StaticWire};
use crate::app::{App, AppStatus, SubagentState, SubagentStatus, TranscriptEntry};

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
        text.contains("pong") && !text.contains("Thinking...")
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

fn find_rendered_text(app: &App, width: u16, height: u16, needle: &str) -> (u16, u16) {
    let mut scratch = Terminal::new(TestBackend::new(width, height)).expect("scratch terminal");
    scratch
        .draw(|frame| crate::render::ui::render(app, frame))
        .expect("draw scratch frame");
    let buf = scratch.backend().buffer();
    for y in 0..height {
        let mut text = String::new();
        let mut col_starts = Vec::with_capacity(usize::from(width));
        for x in 0..width {
            col_starts.push((text.len(), x));
            text.push_str(buf[(x, y)].symbol());
        }
        if let Some(byte_idx) = text.find(needle)
            && let Some(&(_, col)) = col_starts
                .iter()
                .rev()
                .find(|&&(start, _)| start <= byte_idx)
        {
            return (col, y);
        }
    }
    panic!("text {needle:?} not found in rendered frame");
}

#[tokio::test]
async fn run_loop_dispatches_app_actions_from_mouse_clicks() {
    let mut clear_app = App::new("gemini-4-hydrogen");
    for i in 1..=3 {
        clear_app.submit_user_message(format!("turn-{i}"), Vec::new());
        clear_app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    clear_app.open_overlay(crate::input::overlay::Overlay::palette(
        "Command Palette",
        vec![crate::input::overlay::PaletteEntry {
            name: "clear-screen".into(),
            description: "Clear screen".into(),
            shortcut: Some("Ctrl+L".into()),
            target: crate::input::overlay::PaletteTarget::KeyAction(
                crate::input::keymap::CommandId::ClearScreen,
            ),
        }],
    ));
    let (clear_col, clear_row) = find_rendered_text(&clear_app, 80, 14, "clear-screen");
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("create test terminal");
    let mut clear_events = Box::pin(stream::iter(vec![Ok(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: clear_col,
        row: clear_row,
        modifiers: KeyModifiers::NONE,
    }))]));

    run_loop(
        &mut terminal,
        &mut clear_app,
        &mut clear_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should dispatch ClearScreen from mouse click");

    assert_eq!(clear_app.hidden_turns(), 1);
    assert!(clear_app.overlay().is_none());
    assert!(!clear_app.should_quit());

    let mut quit_app = App::new("gemini-4-hydrogen");
    quit_app.open_overlay(crate::input::overlay::Overlay::palette(
        "Command Palette",
        vec![crate::input::overlay::PaletteEntry {
            name: "/quit".into(),
            description: "Exit TUI".into(),
            shortcut: None,
            target: crate::input::overlay::PaletteTarget::SlashCommand("quit".into()),
        }],
    ));
    let (quit_col, quit_row) = find_rendered_text(&quit_app, 80, 14, "/quit");
    let mut quit_events = Box::pin(stream::iter(vec![
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: quit_col,
            row: quit_row,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        ))),
    ]));

    run_loop(
        &mut terminal,
        &mut quit_app,
        &mut quit_events,
        |_, _| Box::pin(stream::empty()),
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should dispatch Quit from mouse click");

    assert!(quit_app.should_quit());
    assert!(quit_app.overlay().is_none());
    assert_eq!(quit_app.input(), "");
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

#[test]
fn draw_synchronized_wraps_frame_in_dec_2026_sequences() {
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("shared buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let output = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let backend = CrosstermBackend::new(SharedBuf(Arc::clone(&output)));
    let options = TerminalOptions {
        viewport: Viewport::Fixed(Rect::new(0, 0, 80, 12)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("create fixed terminal");
    let mut app = App::new("gemini-4-hydrogen");

    draw_synchronized(&mut terminal, &mut app).expect("draw_synchronized should succeed");

    let mut begin_seq = Vec::new();
    execute!(&mut begin_seq, BeginSynchronizedUpdate).expect("encode BeginSynchronizedUpdate");
    let mut end_seq = Vec::new();
    execute!(&mut end_seq, EndSynchronizedUpdate).expect("encode EndSynchronizedUpdate");

    let written = output.lock().expect("shared buffer lock");
    assert!(
        written.starts_with(&begin_seq),
        "synchronized frame must start with BeginSynchronizedUpdate"
    );
    assert!(
        written.ends_with(&end_seq),
        "synchronized frame must end with EndSynchronizedUpdate"
    );
}

#[tokio::test]
async fn run_loop_coalesces_burst_streaming_events_and_renders_final_state() {
    let mut app = App::new("gemini-4-hydrogen");
    let expected = "x".repeat(64);
    let expected_pred = expected.clone();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(100, 12, tx.clone(), move |text| {
        text.contains(&expected_pred) && !text.contains("Thinking...")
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
            |_, _| {
                let mut burst: Vec<AgentEvent> =
                    (0..64).map(|_| AgentEvent::TextDelta("x".into())).collect();
                burst.push(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                });
                Box::pin(stream::iter(burst))
            },
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once burst finishes")
    .expect("run_loop should succeed");

    assert!(app.should_quit());
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::User("p".into()),
            TranscriptEntry::Assistant(expected.clone()),
        ]
    );
    assert!(
        terminal.backend().buffer_text().contains(&expected),
        "final rendered buffer must contain full coalesced response"
    );
    assert!(
        terminal.backend().draw_count() <= 10,
        "burst of 64 streaming deltas should coalesce into far fewer draws, got {}",
        terminal.backend().draw_count()
    );
}

#[test]
fn draw_synchronized_ends_sync_on_draw_error_and_surfaces_end_error() {
    struct StubSyncBackend {
        inner: TestBackend,
        fail_flush: bool,
        fail_end_sync: bool,
        begin_calls: usize,
        end_calls: usize,
    }

    impl StubSyncBackend {
        fn new(fail_flush: bool, fail_end_sync: bool) -> Self {
            Self {
                inner: TestBackend::new(80, 12),
                fail_flush,
                fail_end_sync,
                begin_calls: 0,
                end_calls: 0,
            }
        }
    }

    impl Backend for StubSyncBackend {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.inner.draw(content).map_err(|e| match e {})
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor().map_err(|e| match e {})
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor().map_err(|e| match e {})
        }

        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            self.inner.get_cursor_position().map_err(|e| match e {})
        }

        fn set_cursor_position<Pos: Into<Position>>(
            &mut self,
            position: Pos,
        ) -> Result<(), Self::Error> {
            self.inner
                .set_cursor_position(position)
                .map_err(|e| match e {})
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            self.inner.clear().map_err(|e| match e {})
        }

        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            self.inner.clear_region(clear_type).map_err(|e| match e {})
        }

        fn size(&self) -> Result<Size, Self::Error> {
            self.inner.size().map_err(|e| match e {})
        }

        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            self.inner.window_size().map_err(|e| match e {})
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            if self.fail_flush {
                return Err(io::Error::other("flush failed"));
            }
            self.inner.flush().map_err(|e| match e {})
        }
    }

    impl SyncOutputBackend for StubSyncBackend {
        fn begin_synchronized_update(&mut self) -> io::Result<()> {
            self.begin_calls += 1;
            Ok(())
        }

        fn end_synchronized_update(&mut self) -> io::Result<()> {
            self.end_calls += 1;
            if self.fail_end_sync {
                return Err(io::Error::other("end sync failed"));
            }
            Ok(())
        }
    }

    let mut app = App::new("gemini-4-hydrogen");

    let mut draw_fail_terminal =
        Terminal::new(StubSyncBackend::new(true, false)).expect("create stub terminal");
    let err = draw_synchronized(&mut draw_fail_terminal, &mut app)
        .expect_err("draw failure should propagate");
    assert!(err.to_string().contains("flush failed"));
    assert_eq!(draw_fail_terminal.backend().begin_calls, 1);
    assert_eq!(draw_fail_terminal.backend().end_calls, 1);

    let mut end_fail_terminal =
        Terminal::new(StubSyncBackend::new(false, true)).expect("create stub terminal");
    let err = draw_synchronized(&mut end_fail_terminal, &mut app)
        .expect_err("end_synchronized_update failure should propagate");
    assert!(err.to_string().contains("end sync failed"));
    assert_eq!(end_fail_terminal.backend().begin_calls, 1);
    assert_eq!(end_fail_terminal.backend().end_calls, 1);
}

#[tokio::test(start_paused = true)]
async fn run_loop_fires_redraw_timer_after_frame_interval() {
    let mut app = App::new("gemini-4-hydrogen");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (agent_tx, agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let (delta_consumed_tx, delta_consumed_rx) = tokio::sync::oneshot::channel();

    let mut terminal =
        Terminal::new(SnapshotBackend::new(80, 12, frames_tx)).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut agent_rx_opt = Some((agent_rx, Some(delta_consumed_tx)));

    let (loop_res, ()) = tokio::join!(
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| {
                let (mut rx, mut consumed_tx) = agent_rx_opt.take().expect("turn started once");
                Box::pin(stream::poll_fn(move |cx| {
                    let poll = rx.poll_recv(cx);
                    if let std::task::Poll::Ready(Some(_)) = &poll
                        && let Some(tx) = consumed_tx.take()
                    {
                        _ = tx.send(());
                    }
                    poll
                }))
            },
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
        async {
            let _initial = frames_rx.recv().await.expect("initial frame");
            event_tx
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('p'),
                    KeyModifiers::NONE,
                ))))
                .expect("send key");
            let _typed = frames_rx.recv().await.expect("key frame");
            event_tx
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                ))))
                .expect("send enter");
            let _submitted = frames_rx.recv().await.expect("submit frame");

            agent_tx
                .send(AgentEvent::TextDelta("delayed-delta".into()))
                .expect("send delta");
            delta_consumed_rx.await.expect("delta consumed by run_loop");

            tokio::time::advance(FRAME_INTERVAL.saturating_sub(Duration::from_millis(1))).await;
            assert!(
                frames_rx.try_recv().is_err(),
                "streaming delta must not redraw before FRAME_INTERVAL"
            );

            tokio::time::advance(Duration::from_millis(1)).await;
            let deferred_frame = frames_rx
                .recv()
                .await
                .expect("deferred frame should render once FRAME_INTERVAL elapses");
            assert!(
                deferred_frame.contains("delayed-delta"),
                "deferred frame must include streamed delta, got:\n{deferred_frame}"
            );

            drop(event_tx);
        }
    );
    drop(agent_tx);

    loop_res.expect("run_loop should exit cleanly on EOF");
}

#[tokio::test(start_paused = true)]
async fn run_loop_flushes_pending_streaming_redraw_before_exit() {
    let mut app = App::new("gemini-4-hydrogen");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (agent_tx, agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let (delta_consumed_tx, delta_consumed_rx) = tokio::sync::oneshot::channel();

    let mut terminal =
        Terminal::new(SnapshotBackend::new(80, 12, frames_tx)).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut agent_rx_opt = Some((agent_rx, Some(delta_consumed_tx)));

    let (loop_res, ()) = tokio::join!(
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _| {
                let (mut rx, mut consumed_tx) = agent_rx_opt.take().expect("turn started once");
                Box::pin(stream::poll_fn(move |cx| {
                    let poll = rx.poll_recv(cx);
                    if let std::task::Poll::Ready(Some(_)) = &poll
                        && let Some(tx) = consumed_tx.take()
                    {
                        _ = tx.send(());
                    }
                    poll
                }))
            },
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
        async {
            let _initial = frames_rx.recv().await.expect("initial frame");
            event_tx
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                ))))
                .expect("send key");
            let _typed = frames_rx.recv().await.expect("key frame");
            event_tx
                .send(Ok(Event::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                ))))
                .expect("send enter");
            let _submitted = frames_rx.recv().await.expect("submit frame");

            agent_tx
                .send(AgentEvent::TextDelta("deferred-tail".into()))
                .expect("send delta");
            delta_consumed_rx.await.expect("delta consumed by run_loop");

            assert!(
                frames_rx.try_recv().is_err(),
                "streaming redraw should still be pending before EOF"
            );

            drop(event_tx);
        }
    );
    drop(agent_tx);

    loop_res.expect("run_loop should exit cleanly on EOF");

    let rendered = terminal.backend().buffer_text();
    assert!(
        rendered.contains("deferred-tail"),
        "pending streaming redraw must flush before run_loop exits, got:\n{rendered}"
    );
}

#[tokio::test]
async fn run_loop_ticks_spinner_only_while_busy() {
    let mut idle_app = App::new("gemini-4-hydrogen");
    let mut idle_terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut idle_events = Box::pin(stream::unfold(false, |done| async move {
        if done {
            None
        } else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            Some((Ok(Event::Resize(80, 12)), true))
        }
    }));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut idle_terminal,
            &mut idle_app,
            &mut idle_events,
            |_, _| Box::pin(stream::empty()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("idle run_loop should exit on EOF")
    .expect("idle run_loop should succeed");
    assert_eq!(idle_app.spinner_tick(), 0);

    let mut busy_app = App::new("gemini-4-hydrogen");
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend =
        QuitOnRenderBackend::new(80, 12, tx.clone(), |text| text.contains("⣻ Thinking..."));
    let mut busy_terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Char('h'),
        KeyModifiers::NONE,
    ))))
    .expect("send key");
    tx.send(Ok(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))))
    .expect("send enter");

    let mut busy_events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut busy_terminal,
            &mut busy_app,
            &mut busy_events,
            |_, _| Box::pin(stream::pending()),
            |_, _| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("busy run_loop should advance spinner and quit")
    .expect("busy run_loop should succeed");

    assert!(busy_app.spinner_tick() >= 2);
}

#[tokio::test]
async fn run_loop_ticks_spinner_while_subagent_running_even_when_idle() {
    let mut app = App::new("gemini-4-hydrogen");
    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });
    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.needs_spinner());

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, |text| {
        text.contains("⣻ reviewer: checking diff")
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
    .expect("idle run_loop with running subagent should advance spinner and quit")
    .expect("run_loop should succeed");

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.spinner_tick() >= 2);
}
