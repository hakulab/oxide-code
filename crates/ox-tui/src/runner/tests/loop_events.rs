use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::stream;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc;

use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::StopReason;
use ox_core::tools::{ToolContext, ToolRegistry};

use super::super::{EditorOutcome, draw_synchronized, run_loop};
use crate::app::{App, AppStatus, TranscriptEntry};

use super::{QuitOnRenderBackend, RUN_LOOP_TEST_TIMEOUT, StaticWire};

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
        text.contains(&expected_pred) && !text.contains("streaming") && !text.contains("thinking")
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

#[tokio::test]
async fn run_loop_flushes_pending_streaming_redraw_before_exit() {
    let mut app = App::new("gemini-4-hydrogen");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (agent_tx, agent_rx) = mpsc::unbounded_channel::<AgentEvent>();

    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    event_tx
        .send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        ))))
        .expect("send key");
    event_tx
        .send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))))
        .expect("send enter");

    // Queue streaming deltas without Done, then close the event stream immediately so the
    // deferred redraw must flush on exit.
    let driver = tokio::spawn(async move {
        tokio::task::yield_now().await;
        agent_tx
            .send(AgentEvent::TextDelta("deferred-tail".into()))
            .expect("send delta");
        tokio::task::yield_now().await;
        drop(event_tx);
        // Keep agent_tx alive briefly until run_loop exits.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(agent_tx);
    });

    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut agent_rx_opt = Some(agent_rx);

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _| {
            let mut rx = agent_rx_opt.take().expect("turn started once");
            Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)))
        },
        |_, _| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
    )
    .await
    .expect("run_loop should exit cleanly on EOF");

    driver.await.expect("driver task should finish");

    let buf = terminal.backend().buffer();
    let mut rendered = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(
        rendered.contains("deferred-tail"),
        "pending streaming redraw must flush before run_loop exits, got:\n{rendered}"
    );
}
