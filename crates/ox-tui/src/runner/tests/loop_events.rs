use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::{FutureExt as _, StreamExt as _, stream};
use indoc::indoc;
use ox_core::agent::{
    AgentConfig, AgentEvent, AgentStopReason, RunOptions, SteeringMode, steering_channel,
};
use ox_core::client::{StopReason, Wire};
use ox_core::compaction::{CompactionMetadata, CompactionOutcome, CompactionTrigger};
use ox_core::hooks::{HookErrorPolicy, HookEvent, HookInput, HookRunner, PermissionDecision};
use ox_core::mailbox::{AgentMailbox, PeerRegistry, PeerSessionHandle, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::plugin::{
    METHOD_TASK_CANCEL, PluginCapabilities, PluginHookSubscription, PluginLifecycleEvent,
    PluginManifest, PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskOutputParams,
    TaskOutputStream,
};
use ox_core::session::{ConflictPolicy, ForkPoint, SessionStore, generate_session_id};
use ox_core::subagent::{
    AgentSpawner, SpawnLifecycle, SpawnSpec, TeamEvent, TeamHandle, TeamSpawnOptions,
    TeammateSnapshot, TeammateState,
};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, SessionSeed, TEST_MODEL,
    text_turn, text_turn_with_usage,
};
use ox_core::tools::ToolRegistry;
use ratatui::backend::{Backend, CrosstermBackend, TestBackend};
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use super::super::actions::MOUSE_CAPTURE_NOTICE_KEY;
use super::super::{
    BackgroundEvent, CompactOutcome, CompactPrepared, EditorOutcome, FRAME_INTERVAL, LoopState,
    RedrawState, ShellCommandOutcome, SignalEvent, SyncOutputBackend, draw_synchronized,
    flush_plugin_view_resize_debounce, handle_agent_select, handle_app_action,
    handle_background_event, handle_notice_expiry, handle_terminal_select, notice_expiry_deadline,
    poll_unix_signals, prepare_loop_iteration, run_loop, unix_signal_stream,
};
use super::{
    QuitOnRenderBackend, RUN_LOOP_TEST_TIMEOUT, SnapshotBackend, TestHost,
    delegate_test_backend_methods, fork_from_store, run_loop_with_noop_handlers, run_test_loop,
    wait_for_frame_containing,
};
use crate::app::{
    App, AppAction, AppStatus, FullscreenMode, PERMISSION_GUARD_WINDOW, RewindMode, TaskState,
    TranscriptEntry,
};
use crate::input::keymap::{CommandId, KeyChord, Keymap, parse_keybindings_table};
use crate::input::overlay::Overlay;
use crate::notices::{
    DEFAULT_TOAST_DURATION, Notice, NoticeAction, NoticeLifetime, NoticeSeverity,
};
use crate::render::statusline::StatusLineConfig;
use crate::style::config::TuiConfig;
use crate::test_support::{
    alt, buffer_text, ctrl, enqueue_bash_permission, find_rendered_text, key, spawn_subagent_event,
    test_app,
};

#[tokio::test]
async fn run_loop_submits_prompt_streams_response_and_quits() {
    let mut app = test_app();
    let busy_flag = app.root_busy_flag();
    assert!(!busy_flag.load(Ordering::Acquire));

    let agent = AgentTestBuilder::new(".")
        .turns([text_turn_with_usage("pong", 10, 5)])
        .build();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let busy_during_render = Arc::new(AtomicBool::new(false));
    let busy_flag_render = Arc::clone(&busy_flag);
    let busy_during_render_hook = Arc::clone(&busy_during_render);
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), move |text| {
        if busy_flag_render.load(Ordering::Acquire) {
            busy_during_render_hook.store(true, Ordering::Release);
        }
        text.contains("pong") && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('p')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |messages, steering, cancel| {
                agent.run(
                    messages,
                    RunOptions::default()
                        .with_steering(steering)
                        .with_cancel(cancel),
                )
            },
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once response finishes")
    .expect("run_loop should succeed");

    assert!(busy_during_render.load(Ordering::Acquire));
    assert!(!busy_flag.load(Ordering::Acquire));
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
    let mut app = test_app();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
        text.contains("agent stream ended unexpectedly")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('a')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _, _| Box::pin(stream::empty()),
            |_| Ok(()),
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
    let mut app = test_app();

    let mut events = Box::pin(stream::iter(vec![Ok(Event::Resize(80, 12))]));
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("EOF on event stream should exit cleanly");

    let mut err_events = Box::pin(stream::iter(vec![Err(io::Error::other("tty closed"))]));
    let err = run_loop_with_noop_handlers(&mut terminal, &mut app, &mut err_events)
        .await
        .expect_err("event stream error should propagate");
    assert!(err.to_string().contains("tty closed"));
}

#[tokio::test]
async fn run_loop_clears_terminal_on_ctrl_l() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();

    for i in 1..=3 {
        app.submit_user_message(format!("turn-{i}"), Vec::new());
        app.apply_agent_event(ox_core::agent::AgentEvent::Done {
            reason: ox_core::agent::AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Key(ctrl('l'))),
        Ok(Event::Key(ctrl('c'))),
        Ok(Event::Key(ctrl('c'))),
    ]));

    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("run_loop should handle Ctrl+L cleanly");

    assert_eq!(app.hidden_turns(), 1);
    assert!(app.should_quit());
}

#[tokio::test]
async fn run_loop_updates_async_statusline_sources() {
    let ext_cmd = vec!["printf".into(), "async-status-ok".into()];
    let expected = "async-status-ok";
    let mut app = test_app().with_statusline(StatusLineConfig::with_command(ext_cmd));

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, move |text| text.contains(expected));
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should quit once statusline renders")
    .expect("run_loop should succeed");

    let rendered: String = app
        .statusline_lines()
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert_eq!(rendered, expected);
}

#[tokio::test]
async fn run_loop_debounces_resize_and_refreshes_statusline_width() {
    let width_cmd = vec![
        "sed".into(),
        "-n".into(),
        r#"s/.*"width":\([0-9]*\).*/w=\1/p"#.into(),
    ];
    let mut app = test_app().with_statusline(StatusLineConfig::with_command(width_cmd));

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let resize_tx = tx.clone();
    let resized = std::sync::atomic::AtomicBool::new(false);
    let backend = QuitOnRenderBackend::new(80, 12, tx, move |text| {
        if text.contains("w=80") && !resized.swap(true, std::sync::atomic::Ordering::SeqCst) {
            _ = resize_tx.send(Ok(Event::Resize(120, 24)));
        }
        text.contains("w=120")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should quit once resized statusline renders")
    .expect("run_loop should succeed");

    let rendered: String = app
        .statusline_lines()
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert_eq!(rendered, "w=120");
}

#[tokio::test]
async fn run_loop_handles_open_editor_ok_and_err() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();

    let mut ok_events = Box::pin(stream::iter(vec![Ok(Event::Key(ctrl('g')))]));
    run_test_loop(
        &mut terminal,
        &mut app,
        &mut ok_events,
        |_, _, _| Box::pin(stream::empty()),
        |_| Ok(()),
        |_, initial| Ok(EditorOutcome::Updated(format!("{initial}from editor"))),
    )
    .await
    .expect("run_loop should handle Ok editor result");
    assert_eq!(app.input(), "from editor");

    let mut err_app = test_app();
    let mut err_events = Box::pin(stream::iter(vec![Ok(Event::Key(ctrl('g')))]));
    run_test_loop(
        &mut terminal,
        &mut err_app,
        &mut err_events,
        |_, _, _| Box::pin(stream::empty()),
        |_| Ok(()),
        |_, _| Ok(EditorOutcome::Failed(anyhow!("editor crashed"))),
    )
    .await
    .expect("run_loop should handle recoverable editor error");
    assert_eq!(
        err_app.entries(),
        &[TranscriptEntry::System(
            "editor failed: editor crashed".into()
        )]
    );

    let mut fatal_app = test_app();
    let mut fatal_events = Box::pin(stream::iter(vec![Ok(Event::Key(ctrl('g')))]));
    let fatal_err = run_test_loop(
        &mut terminal,
        &mut fatal_app,
        &mut fatal_events,
        |_, _, _| Box::pin(stream::empty()),
        |_| Ok(()),
        |_, _| bail!("failed to restore terminal"),
    )
    .await
    .expect_err("fatal terminal error should propagate");
    assert!(fatal_err.to_string().contains("failed to restore terminal"));
}

#[tokio::test]
async fn run_loop_forwards_mouse_wheel_events_to_app() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();
    for idx in 0..20 {
        app.push_system_message(format!("line {idx}"));
    }

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Key(key('h'))),
        Ok(Event::Key(key('i'))),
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
    ]));

    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("run_loop should handle mouse wheel events");

    assert_eq!(app.input(), "hi");
    assert_eq!(app.scroll(), 3);
}

#[tokio::test]
async fn run_loop_dispatches_app_actions_from_mouse_clicks() {
    let mut clear_app = test_app();
    for i in 1..=3 {
        clear_app.submit_user_message(format!("turn-{i}"), Vec::new());
        clear_app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    clear_app.open_palette();
    for ch in "clear-screen".chars() {
        _ = clear_app.handle_key(key(ch));
    }
    let (clear_col, clear_row) = find_rendered_text(&clear_app, 80, 14, "[Ctrl+L]");
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("create test terminal");
    let mut clear_events = Box::pin(stream::iter(vec![
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: clear_col,
            row: clear_row,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: clear_col,
            row: clear_row,
            modifiers: KeyModifiers::NONE,
        })),
    ]));

    run_loop_with_noop_handlers(&mut terminal, &mut clear_app, &mut clear_events)
        .await
        .expect("run_loop should dispatch ClearScreen from mouse click");

    assert_eq!(clear_app.hidden_turns(), 1);
    assert!(clear_app.overlay().is_none());
    assert!(!clear_app.should_quit());

    let mut quit_app = test_app();
    quit_app.open_palette();
    for ch in "/quit".chars() {
        _ = quit_app.handle_key(key(ch));
    }
    let (quit_col, quit_row) = find_rendered_text(&quit_app, 80, 14, "Exit the TUI");
    let mut quit_events = Box::pin(stream::iter(vec![
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: quit_col,
            row: quit_row,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: quit_col,
            row: quit_row,
            modifiers: KeyModifiers::NONE,
        })),
        Ok(Event::Key(key('x'))),
    ]));

    run_loop_with_noop_handlers(&mut terminal, &mut quit_app, &mut quit_events)
        .await
        .expect("run_loop should dispatch Quit from mouse click");

    assert!(quit_app.should_quit());
    assert!(quit_app.overlay().is_none());
    assert_eq!(quit_app.input(), "");
}

#[tokio::test]
async fn run_loop_forwards_queue_and_interrupt_steering_while_busy() {
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (steer_tx, mut steer_rx) =
        mpsc::unbounded_channel::<(ox_core::agent::SteeringMessage, SteeringMode)>();

    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| text.contains("steered ok"));
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    for ch in "go".chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    for ch in "q".chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send queue steer");

    for ch in "i".chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(ctrl(KeyCode::Enter))))
        .expect("send interrupt steer");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            move |_messages, mut steering, _cancel| {
                let steer_tx = steer_tx.clone();
                Box::pin(stream::once(async move {
                    let mut received = 0;
                    while received < 2 {
                        if let Some(item) = steering.try_recv() {
                            _ = steer_tx.send(item);
                            received += 1;
                        } else {
                            tokio::task::yield_now().await;
                        }
                    }
                    AgentEvent::TextDelta("steered ok".into())
                }))
            },
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should quit once steered response renders")
    .expect("run_loop should succeed");

    assert_eq!(
        steer_rx.try_recv().ok(),
        Some((
            ox_core::agent::SteeringMessage::text("q"),
            SteeringMode::Queue
        ))
    );
    assert_eq!(
        steer_rx.try_recv().ok(),
        Some((
            ox_core::agent::SteeringMessage::text("i"),
            SteeringMode::Interrupt,
        ))
    );
    assert!(steer_rx.try_recv().is_err());
    assert_eq!(app.history(), &["go", "q", "i"]);
}

#[tokio::test]
async fn run_loop_routes_paste_as_attachment_chip_for_external_editor() {
    let backend = TestBackend::new(80, 12);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();

    let pasted = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\r\n");

    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Paste(pasted)),
        Ok(Event::Key(ctrl('g'))),
    ]));

    let mut editor_seen: Option<String> = None;
    run_test_loop(
        &mut terminal,
        &mut app,
        &mut events,
        |_, _, _| Box::pin(stream::empty()),
        |_| Ok(()),
        |_, initial| {
            editor_seen = Some(initial.to_owned());
            Ok(EditorOutcome::Updated("edited".into()))
        },
    )
    .await
    .expect("run_loop should handle paste and external editor cleanly");

    assert_eq!(editor_seen.as_deref(), Some("[◫ File #1: pasted-1.txt]"));
    assert_eq!(app.input(), "edited");
}

#[tokio::test]
async fn run_loop_forwards_dynamic_plugin_hints_into_active_hint() {
    let (hint_tx, hint_rx) = mpsc::unbounded_channel();
    let mut app = test_app().with_plugin_hint_receiver(hint_rx);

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
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should quit once plugin hint renders")
    .expect("run_loop should succeed");

    let active = app.active_hint().expect("plugin hint should be active");
    assert_eq!(active.id, "git-helper:diff-tip");
    assert_eq!(active.text, "Run /diff to inspect changes");
}

#[tokio::test]
async fn run_loop_handles_plugin_ui_requests_for_list_commands_and_select() {
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let mut app = test_app().with_plugin_ui_receiver(ui_rx);

    let (list_tx, list_rx) = tokio::sync::oneshot::channel();
    ui_tx
        .send(crate::PendingPluginUiRequest::ListCommands { reply_tx: list_tx })
        .expect("send list_commands");

    let (select_tx, select_rx) = tokio::sync::oneshot::channel();
    ui_tx
        .send(crate::PendingPluginUiRequest::Select {
            params: ox_protocol::plugin::HostSelectParams {
                title: "Plugin Picker".into(),
                placeholder: None,
                items: vec![ox_protocol::plugin::HostSelectItem {
                    id: "cmd:help".into(),
                    label: "/help".into(),
                    description: Some("Show help".into()),
                    shortcut: None,
                    group: Some("Commands".into()),
                }],
                allow_custom: false,
                session_id: None,
            },
            reply_tx: select_tx,
        })
        .expect("send select");

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let sent_enter = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent_enter_cb = Arc::clone(&sent_enter);
    let backend = QuitOnRenderBackend::new(80, 14, tx.clone(), move |text| {
        if text.contains("Plugin Picker")
            && !sent_enter_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
            return false;
        }
        sent_enter_cb.load(std::sync::atomic::Ordering::SeqCst) && !text.contains("Plugin Picker")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should process plugin UI requests")
    .expect("run_loop should succeed");

    let catalog = list_rx.await.expect("list_commands reply");
    assert!(catalog.commands.iter().any(|cmd| cmd.name == "compact"));
    let selected = select_rx.await.expect("select reply");
    assert_eq!(selected.selected_id.as_deref(), Some("cmd:help"));
    assert!(!selected.cancelled);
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
    let mut app = test_app();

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
    let mut app = test_app();
    let expected = "x".repeat(64);
    let expected_pred = expected.clone();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(100, 12, tx.clone(), move |text| {
        text.contains(&expected_pred) && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('p')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _, _| {
                let mut burst: Vec<AgentEvent> =
                    (0..64).map(|_| AgentEvent::TextDelta("x".into())).collect();
                burst.push(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                });
                Box::pin(stream::iter(burst))
            },
            |_| Ok(()),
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
        buffer_text(terminal.backend().inner.buffer()).contains(&expected),
        "final rendered buffer must contain full coalesced response"
    );
    assert!(
        terminal.backend().draw_count <= 10,
        "burst of 64 streaming deltas should coalesce into far fewer draws, got {}",
        terminal.backend().draw_count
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
        delegate_test_backend_methods!();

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

    let mut app = test_app();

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

async fn run_paused_streaming_turn<F>(prompt_char: char, delta: &str, after_delta: F) -> String
where
    F: AsyncFnOnce(&mut mpsc::UnboundedReceiver<String>),
{
    let mut app = test_app().with_statusline(StatusLineConfig::disabled());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (agent_tx, agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let (delta_consumed_tx, delta_consumed_rx) = tokio::sync::oneshot::channel();

    let mut terminal =
        Terminal::new(SnapshotBackend::new(80, 12, frames_tx)).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut agent_rx_opt = Some((agent_rx, Some(delta_consumed_tx)));

    let (loop_res, ()) = tokio::join!(
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _, _| {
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
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
        async {
            let _initial = frames_rx.recv().await.expect("initial frame");
            event_tx
                .send(Ok(Event::Key(key(prompt_char))))
                .expect("send key");
            let _typed = frames_rx.recv().await.expect("key frame");
            event_tx
                .send(Ok(Event::Key(key(KeyCode::Enter))))
                .expect("send enter");
            let _submitted = frames_rx.recv().await.expect("submit frame");

            agent_tx
                .send(AgentEvent::TextDelta(delta.to_owned()))
                .expect("send delta");
            delta_consumed_rx.await.expect("delta consumed by run_loop");

            after_delta(&mut frames_rx).await;
            drop(event_tx);
        }
    );
    drop(agent_tx);

    loop_res.expect("run_loop should exit cleanly on EOF");
    buffer_text(terminal.backend().inner.buffer())
}

#[tokio::test(start_paused = true)]
async fn run_loop_fires_redraw_timer_after_frame_interval() {
    _ = Box::pin(run_paused_streaming_turn(
        'p',
        "delayed-delta",
        async |frames_rx| {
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
        },
    ))
    .await;
}

#[tokio::test(start_paused = true)]
async fn run_loop_flushes_pending_streaming_redraw_before_exit() {
    let rendered = Box::pin(run_paused_streaming_turn(
        'q',
        "deferred-tail",
        async |frames_rx| {
            assert!(
                frames_rx.try_recv().is_err(),
                "streaming redraw should still be pending before EOF"
            );
        },
    ))
    .await;

    assert!(
        rendered.contains("deferred-tail"),
        "pending streaming redraw must flush before run_loop exits, got:\n{rendered}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_loop_ticks_spinner_only_while_busy() {
    let mut idle_app = test_app();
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
        run_loop_with_noop_handlers(&mut idle_terminal, &mut idle_app, &mut idle_events),
    )
    .await
    .expect("idle run_loop should exit on EOF")
    .expect("idle run_loop should succeed");
    assert_eq!(idle_app.spinner_tick(), 0);

    let mut busy_app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::close_on_render(80, 12, tx.clone(), |text| {
        text.contains("⣻ Thinking...")
    });
    let mut busy_terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('h')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");
    drop(tx);

    let mut busy_events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut busy_terminal,
            &mut busy_app,
            &mut busy_events,
            |_, _, _| Box::pin(stream::pending()),
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("busy run_loop should advance spinner and quit")
    .expect("busy run_loop should succeed");

    assert!(busy_app.spinner_tick() >= 2);
}

#[tokio::test(start_paused = true)]
async fn run_loop_ticks_spinner_while_subagent_running_even_when_idle() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        ox_core::subagent::TeammateState::Running,
    ));
    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.needs_spinner());

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx, |text| {
        text.contains("⣻ reviewer · checking diff")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("idle run_loop with running subagent should advance spinner and quit")
    .expect("run_loop should succeed");

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.spinner_tick() >= 2);
}

#[tokio::test]
async fn run_loop_delivers_subagent_follow_up_message_via_mailbox() {
    let mailbox = std::sync::Arc::new(ox_core::mailbox::AgentMailbox::new());
    let (root_tx, _root_rx) = ox_core::agent::steering_channel();
    let root_notify = mailbox.register(ox_core::mailbox::ROOT_PEER_ID, root_tx);
    let (tx, _rx) = ox_core::agent::steering_channel();
    let _notify = mailbox.register("worker-1", tx);

    let mut app = test_app().with_mailbox(std::sync::Arc::clone(&mailbox), root_notify);
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "worker-1".into(),
            description: "check diff".into(),
            profile: None,
            model: ox_core::test_support::TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::Persistent,
            state: ox_core::subagent::TeammateState::Waiting,
            turns: 1,
            session_id: None,
        },
    ));
    assert!(app.focus_subagent("worker-1"));

    let raw_events = line_events("focus on tests");

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = Box::pin(stream::iter(raw_events));
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("run_loop should deliver subagent follow-up message");

    let inbox = mailbox.drain_inbox("worker-1");
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].from, ox_core::mailbox::ROOT_PEER_ID);
    assert_eq!(inbox[0].to, "worker-1");
    assert_eq!(inbox[0].body, "focus on tests");
    assert_eq!(app.entries().len(), 1);
    assert!(matches!(app.entries()[0], TranscriptEntry::User(_)));

    mailbox.unregister("worker-1");
    let err_events = line_events("after exit");
    let mut events = Box::pin(stream::iter(err_events));
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("run_loop should report unknown peer error");
    let notice = app.notices().primary().expect("unknown peer notice");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Error);
    assert!(
        notice.message.starts_with("Failed to send message:"),
        "unexpected notice: {:?}",
        notice.message
    );
    assert_eq!(app.entries().len(), 1);

    let mut no_mailbox_app = test_app();
    no_mailbox_app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "worker-2".into(),
            description: "check".into(),
            profile: None,
            model: ox_core::test_support::TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::OneShot,
            state: ox_core::subagent::TeammateState::Running,
            turns: 0,
            session_id: None,
        },
    ));
    assert!(no_mailbox_app.focus_subagent("worker-2"));
    let unavail_events = line_events("ping");
    let mut events = Box::pin(stream::iter(unavail_events));
    run_loop_with_noop_handlers(&mut terminal, &mut no_mailbox_app, &mut events)
        .await
        .expect("run_loop should report mailbox unavailable");
    let unavail_notice = no_mailbox_app
        .notices()
        .primary()
        .expect("mailbox unavailable notice");
    assert_eq!(
        unavail_notice.severity,
        crate::notices::NoticeSeverity::Error
    );
    assert_eq!(unavail_notice.message, "Mailbox unavailable.");
    assert_eq!(no_mailbox_app.entries(), []);
}

#[tokio::test]
async fn root_mailbox_turn_and_completion_persist_root_without_corrupting_focused_subagent() {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory store"),
    ));
    let root_id = store
        .lock()
        .expect("lock store")
        .create_session("root-session", "root", TEST_MODEL, "/work")
        .expect("create root session")
        .id;

    let mailbox = Arc::new(ox_core::mailbox::AgentMailbox::new());
    let (root_tx, _root_rx) = ox_core::agent::steering_channel();
    let root_notify = mailbox.register(ox_core::mailbox::ROOT_PEER_ID, root_tx);

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id(root_id)
        .with_mailbox(Arc::clone(&mailbox), root_notify);
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-1".into(),
        description: "audit".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        lifecycle: SpawnLifecycle::Persistent,
        state: TeammateState::Waiting,
        turns: 1,
        session_id: Some("child-session".into()),
    }));
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-1".into(),
        event: AgentEvent::TextDelta("subagent output".into()),
    });
    assert!(app.focus_subagent("worker-1"));

    let persisted = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let persisted_capture = Arc::clone(&persisted);
    let started_messages = Arc::new(Mutex::new(Vec::<Message>::new()));
    let started_capture = Arc::clone(&started_messages);

    let mut host = TestHost::<TestBackend> {
        start_turn: Box::new(move |msgs, _steering, _cancel| {
            *started_capture.lock().expect("lock started") = msgs.clone();
            let mut final_msgs = msgs;
            final_msgs.push(Message::assistant("root mail reply"));
            Box::pin(stream::iter([
                AgentEvent::TextDelta("root mail reply".into()),
                AgentEvent::Done {
                    reason: ox_core::agent::AgentStopReason::Completed(
                        ox_core::client::StopReason::EndTurn,
                    ),
                    turns: 1,
                    messages: final_msgs,
                },
            ]))
        }),
        persist_turn_messages: Box::new(move |msgs, _prefix, _compacted| {
            persisted_capture
                .lock()
                .expect("lock persisted")
                .push(msgs.to_vec());
            Ok(())
        }),
        ..TestHost::default()
    };

    mailbox
        .send("worker-1", ox_core::mailbox::ROOT_PEER_ID, "finished audit")
        .expect("deliver mail to root");
    let pending = mailbox.drain_inbox(ox_core::mailbox::ROOT_PEER_ID);
    let mut active_turn = crate::runner::ActiveTurn::default();
    let mut turn_persistence = crate::runner::TurnPersistence::new(0);
    crate::runner::actions::start_mailbox_turn(&mut app, &pending, &mut active_turn, &mut host)
        .await;

    assert_eq!(
        app.focused_target(),
        &crate::app::SessionTarget::Subagent("worker-1".into())
    );
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::Assistant("subagent output".into())]
    );
    assert!(app.root_is_busy());
    assert_eq!(started_messages.lock().expect("lock started").len(), 1);

    let mut stream = active_turn.stream.take().expect("turn stream");
    while let Some(ev) = stream.next().await {
        _ = crate::runner::events::handle_agent_event(
            Some(ev),
            &mut app,
            &mut turn_persistence,
            &mut active_turn,
            &mut host,
        )
        .await;
    }

    assert!(!app.root_is_busy());
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::Assistant("subagent output".into())]
    );
    assert_eq!(app.root_messages().len(), 2);
    let saved = persisted.lock().expect("lock persisted");
    assert_eq!((saved.len(), saved[0].len()), (1, 2));
}

#[tokio::test]
async fn injected_shell_outcome_records_into_root_while_subagent_is_focused() {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory store"),
    ));
    let root_id = store
        .lock()
        .expect("lock store")
        .create_session("root-shell", "root", TEST_MODEL, "/work")
        .expect("create root session")
        .id;

    let mut app = test_app()
        .with_session_store(store)
        .with_session_id(root_id);
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-1".into(),
        description: "audit".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        lifecycle: SpawnLifecycle::Persistent,
        state: TeammateState::Running,
        turns: 1,
        session_id: Some("child-shell".into()),
    }));
    assert!(app.focus_subagent("worker-1"));
    assert!(app.is_busy());
    assert!(!app.root_is_busy());

    let persisted = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let persisted_capture = Arc::clone(&persisted);
    let mut host = TestHost::<TestBackend> {
        persist_turn_messages: Box::new(move |msgs, _prefix, _compacted| {
            persisted_capture
                .lock()
                .expect("lock persisted")
                .push(msgs.to_vec());
            Ok(())
        }),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 24), &mut app, &host);

    crate::runner::events::handle_background_event(
        crate::runner::BackgroundEvent::ShellCommand(crate::runner::ShellCommandOutcome {
            command: "echo hi".into(),
            output: "hi\n".into(),
            exit_code: Some(0),
            inject: true,
            session_generation: state.session_generation,
        }),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;

    assert_eq!(app.entries(), []);
    assert_eq!(app.root_messages().len(), 1);
    assert!(matches!(
        app.root_session().entries().last(),
        Some(TranscriptEntry::Shell {
            command,
            injected: true,
            ..
        }) if command == "echo hi"
    ));
    assert_eq!(persisted.lock().expect("lock persisted").len(), 1);
}

#[tokio::test]
async fn run_loop_handles_compact_action_and_reports_outcome() {
    let mut app = test_app();
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = Box::pin(stream::iter(line_events("/compact")));
    run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events)
        .await
        .expect("run_loop should handle /compact");

    assert!(app.entries().iter().any(|entry| {
        matches!(entry, TranscriptEntry::System(msg) if msg.contains("Nothing to compact"))
    }));
}

#[tokio::test]
async fn run_loop_dispatches_write_file_and_copy_actions() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let export_path = dir.path().join("nested").join("transcript.md");
    let mut app = test_app().with_messages(vec![
        Message::user("hello"),
        Message::assistant("reply text"),
    ]);

    let mut raw_events = line_events(&format!("/export {}", export_path.display()));
    raw_events.extend(line_events("/copy"));
    raw_events.push(Ok(Event::Key(ctrl('c'))));
    raw_events.push(Ok(Event::Key(ctrl('c'))));

    let copied = Arc::new(Mutex::new(Vec::new()));
    let copied_hook = Arc::clone(&copied);
    let host = TestHost::<TestBackend> {
        on_copy_to_clipboard: Box::new(move |text| {
            copied_hook
                .lock()
                .expect("lock copied")
                .push(text.to_owned());
            crate::clipboard::copy_to_clipboard(&mut io::sink(), text)
        }),
        ..TestHost::default()
    };

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = Box::pin(stream::iter(raw_events));
    let mut signals = stream::pending();
    run_loop(&mut terminal, &mut app, &mut events, &mut signals, host)
        .await
        .expect("run_loop should dispatch export and copy commands");

    assert!(app.should_quit());
    assert_eq!(
        *copied.lock().expect("lock copied"),
        vec!["reply text".to_owned()]
    );
    let exported = std::fs::read_to_string(&export_path).expect("read exported transcript");
    assert!(exported.contains("reply text"));
    assert!(app.entries().iter().any(|entry| {
        matches!(entry, TranscriptEntry::System(msg) if msg.starts_with("Exported "))
    }));
    assert_eq!(
        app.notices()
            .get("clipboard.copy")
            .map(|notice| notice.message.as_str()),
        Some("Copied 1 line (10 bytes) to clipboard")
    );
}

#[tokio::test]
async fn run_loop_dispatches_shell_command_and_records_result() {
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
        text.contains("shell-dispatch-ok")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    for ch in "!printf 'shell-%s' dispatch-ok".chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should quit once shell output renders")
    .expect("run_loop should succeed");

    assert!(app.should_quit());
    assert!(app.entries().iter().any(|entry| match entry {
        TranscriptEntry::Shell { output, .. } => output.contains("shell-dispatch-ok"),
        _ => false,
    }));
}

#[tokio::test]
async fn run_loop_ctrl_c_while_busy_cancels_active_turn_and_stays_running() {
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (cancel_tx, cancel_rx) =
        tokio::sync::oneshot::channel::<ox_core::agent::CancellationToken>();
    let mut cancel_tx_opt = Some(cancel_tx);

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let driver = async move {
        _ = frames_rx.recv().await;

        tx.send(Ok(Event::Key(key('h')))).expect("send key");
        tx.send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send enter");

        let cancel = cancel_rx.await.expect("turn started with cancel token");
        assert!(!cancel.is_cancelled());

        tx.send(Ok(Event::Key(ctrl('c')))).expect("send ctrl+c");
        loop {
            let frame = frames_rx
                .recv()
                .await
                .expect("runner should remain alive after interrupt");
            if frame.contains("Interrupted.") {
                break;
            }
        }
        assert!(cancel.is_cancelled());

        drop(tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _, cancel| {
                if let Some(tx) = cancel_tx_opt.take() {
                    _ = tx.send(cancel);
                }
                Box::pin(stream::pending())
            },
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
        driver,
    );

    loop_res.expect("run_loop should exit cleanly on EOF after interrupt");
    assert!(!app.should_quit());
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Interrupted.".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn run_loop_auto_clears_quit_confirm_hint_after_window_with_paused_time() {
    let mut app = test_app();
    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let driver = async move {
        _ = frames_rx.recv().await;

        tx.send(Ok(Event::Key(ctrl('c')))).expect("send ctrl+c");
        loop {
            let frame = frames_rx.recv().await.expect("armed frame");
            if frame.contains("Press Ctrl+C again to exit") {
                break;
            }
        }

        loop {
            let frame = frames_rx.recv().await.expect("cleared frame");
            if !frame.contains("Press Ctrl+C again to exit") {
                break;
            }
        }

        drop(tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
        driver,
    );

    loop_res.expect("run_loop should exit cleanly on EOF");
    assert!(!app.should_quit());
    assert_eq!(app.quit_confirm_hint(), None);
}

#[tokio::test(start_paused = true)]
async fn run_loop_auto_expires_standalone_transient_notice_with_paused_time() {
    let mut app = test_app();
    let now = std::time::Instant::now();
    app.notices_mut().upsert(
        Notice::new("toast.copy", NoticeSeverity::Info, "Copied to clipboard")
            .transient_for(now, Duration::from_secs(3)),
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let driver = async move {
        let initial = frames_rx.recv().await.expect("initial frame with notice");
        assert!(
            initial.contains("Copied to clipboard"),
            "expected standalone transient notice in initial frame:\n{initial}"
        );

        loop {
            let frame = frames_rx.recv().await.expect("frame after expiry");
            if !frame.contains("Copied to clipboard") {
                break;
            }
        }

        drop(tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
        driver,
    );

    loop_res.expect("run_loop should exit cleanly on EOF");
    assert!(app.notices().is_empty());
}

#[tokio::test(start_paused = true)]
async fn run_loop_plays_queued_toasts_sequentially_and_clears_when_finished() {
    let mut app = test_app();
    app.notices_mut().upsert(
        Notice::new("toast.one", NoticeSeverity::Error, "First queued notice")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued_for(Duration::from_secs(2)),
    );
    app.notices_mut().upsert(
        Notice::new("toast.two", NoticeSeverity::Warn, "Second queued notice")
            .with_default_action_hint()
            .queued_for(Duration::from_secs(2)),
    );
    app.notices_mut().upsert(
        Notice::new("toast.three", NoticeSeverity::Info, "Third queued notice")
            .with_default_action_hint()
            .queued_for(Duration::from_secs(2)),
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(90, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let driver = async move {
        let first = frames_rx.recv().await.expect("first toast frame");
        assert!(
            first.contains("First queued notice · click or /plugin (+2)"),
            "expected first toast with (+2) in:\n{first}"
        );

        _ = wait_for_frame_containing(
            &mut frames_rx,
            "Second queued notice · click to dismiss (+1)",
        )
        .await;

        _ = wait_for_frame_containing(&mut frames_rx, "Third queued notice · click to dismiss")
            .await;

        loop {
            let frame = frames_rx.recv().await.expect("frame after queue drains");
            if !frame.contains("Third queued notice") {
                assert!(!frame.contains("(+"));
                break;
            }
        }

        drop(tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
        driver,
    );

    loop_res.expect("run_loop should exit cleanly on EOF");
    assert!(app.notices().is_empty());
    assert_eq!(app.notices().next_expiry(), None);
}

#[tokio::test(start_paused = true)]
async fn run_loop_redraws_when_code_block_copied_feedback_expires_without_input() {
    let mut app = test_app();
    app.submit_user_message("snippet".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("```rust\nlet x = 1;\n```\n".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    let block = crate::app::CodeBlockId {
        surface: crate::app::CodeBlockSurface::Transcript,
        entry_idx: 1,
        block_idx: 0,
    };
    app.mark_code_block_copied(block);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(60, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    let driver = async move {
        let first = frames_rx.recv().await.expect("initial copied frame");
        assert!(
            first.contains("✓ copied"),
            "initial frame should render copied feedback:\n{first}"
        );

        _ = wait_for_frame_containing(&mut frames_rx, "⧉ copy").await;
        drop(tx);
    };

    let (loop_res, ()) = tokio::join!(
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
        driver,
    );

    loop_res.expect("run_loop should exit cleanly on EOF");
    assert_eq!(app.copied_code_block(), None);
}

#[tokio::test]
async fn run_loop_terminate_signal_cancels_active_turn_and_exits_cleanly() {
    let mut app = test_app();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (cancel_tx, cancel_rx) =
        tokio::sync::oneshot::channel::<ox_core::agent::CancellationToken>();
    let mut cancel_tx_opt = Some(cancel_tx);

    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut signals = Box::pin(stream::poll_fn(move |cx| sig_rx.poll_recv(cx)));

    let driver = async move {
        _ = frames_rx.recv().await.expect("initial frame");

        event_tx.send(Ok(Event::Key(key('h')))).expect("send key");
        event_tx
            .send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send enter");

        let cancel = cancel_rx.await.expect("turn started with cancel token");
        assert!(!cancel.is_cancelled());

        sig_tx.send(SignalEvent::Terminate).expect("send terminate");
        cancel
    };

    let (loop_res, cancel) = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        tokio::join!(
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                &mut signals,
                TestHost::<SnapshotBackend> {
                    start_turn: Box::new(|_, _, cancel| {
                        if let Some(tx) = cancel_tx_opt.take() {
                            _ = tx.send(cancel);
                        }
                        Box::pin(stream::pending()) as ox_core::agent::AgentEventStream
                    }),
                    ..TestHost::default()
                },
            ),
            driver,
        )
    })
    .await
    .expect("run_loop should exit on SignalEvent::Terminate");

    loop_res.expect("SignalEvent::Terminate should exit cleanly");
    assert!(cancel.is_cancelled());
}

#[tokio::test]
async fn run_loop_continue_signal_calls_on_resume_and_redraws() {
    let mut app = test_app();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut signals = Box::pin(stream::poll_fn(move |cx| sig_rx.poll_recv(cx)));
    let mut resume_calls = 0usize;

    let driver = async move {
        _ = frames_rx.recv().await.expect("initial frame");
        sig_tx.send(SignalEvent::Continue).expect("send continue");
        _ = frames_rx
            .recv()
            .await
            .expect("continue signal should trigger redraw");
        drop(event_tx);
    };

    let (loop_res, ()) = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        tokio::join!(
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                &mut signals,
                TestHost::<SnapshotBackend> {
                    on_resume: Box::new(|_: &mut Terminal<SnapshotBackend>| {
                        resume_calls += 1;
                        Ok(())
                    }),
                    ..TestHost::default()
                },
            ),
            driver,
        )
    })
    .await
    .expect("run_loop should handle SignalEvent::Continue");

    loop_res.expect("run_loop should exit cleanly");
    assert_eq!(resume_calls, 1);
}

#[tokio::test]
async fn run_loop_ctrl_z_calls_on_suspend_and_redraws() {
    let mut app = test_app();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let mut suspend_calls = 0usize;

    let driver = async move {
        _ = frames_rx.recv().await.expect("initial frame");
        event_tx
            .send(Ok(Event::Key(ctrl('z'))))
            .expect("send ctrl+z");
        _ = frames_rx
            .recv()
            .await
            .expect("ctrl+z suspend should trigger redraw");
        drop(event_tx);
    };

    let (loop_res, ()) = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        tokio::join!(
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                &mut signals,
                TestHost::<SnapshotBackend> {
                    on_suspend: Box::new(|_: &mut Terminal<SnapshotBackend>| {
                        suspend_calls += 1;
                        Ok(())
                    }),
                    ..TestHost::default()
                },
            ),
            driver,
        )
    })
    .await
    .expect("run_loop should handle Ctrl+Z");

    loop_res.expect("run_loop should exit cleanly");
    assert_eq!(suspend_calls, 1);
}

#[tokio::test]
async fn run_loop_continues_normally_after_signal_stream_closes() {
    let mut app = test_app();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalEvent>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 12, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut signal_polls = 0usize;
    let mut signals = Box::pin(stream::poll_fn(move |cx| {
        signal_polls += 1;
        assert!(
            signal_polls <= 4,
            "closed signal stream must not be re-polled in a spin loop"
        );
        sig_rx.poll_recv(cx)
    }));

    let driver = async move {
        _ = frames_rx.recv().await.expect("initial frame");
        drop(sig_tx);
        tokio::task::yield_now().await;

        event_tx.send(Ok(Event::Key(key('o')))).expect("send key");
        _ = frames_rx.recv().await.expect("frame after 'o'");
        event_tx.send(Ok(Event::Key(key('k')))).expect("send key");
        _ = frames_rx.recv().await.expect("frame after 'k'");
        drop(event_tx);
    };

    let (loop_res, ()) = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        tokio::join!(
            run_loop(
                &mut terminal,
                &mut app,
                &mut events,
                &mut signals,
                TestHost::<SnapshotBackend>::default(),
            ),
            driver,
        )
    })
    .await
    .expect("run_loop should stay responsive after signal stream closes");

    loop_res.expect("run_loop should exit cleanly on event EOF");
    assert_eq!(app.input(), "ok");
}

#[test]
fn poll_unix_signals_maps_term_hup_cont_and_pending() {
    assert_eq!(
        poll_unix_signals(Poll::Ready(Some(())), Poll::Pending, Poll::Pending),
        Poll::Ready(Some(SignalEvent::Terminate))
    );
    assert_eq!(
        poll_unix_signals(Poll::Pending, Poll::Ready(Some(())), Poll::Pending),
        Poll::Ready(Some(SignalEvent::Terminate))
    );
    assert_eq!(
        poll_unix_signals(Poll::Pending, Poll::Pending, Poll::Ready(Some(()))),
        Poll::Ready(Some(SignalEvent::Continue))
    );
    assert_eq!(
        poll_unix_signals(Poll::Pending, Poll::Pending, Poll::Pending),
        Poll::Pending
    );
}

#[tokio::test]
async fn unix_signal_stream_delivers_sigcont_as_continue() {
    let mut signals = unix_signal_stream().expect("install unix signal handlers");
    assert!(
        signals.next().now_or_never().is_none(),
        "signal stream should be pending before any signal is delivered"
    );

    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::CONT)
        .expect("deliver SIGCONT to self");

    let event = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, signals.next())
        .await
        .expect("SIGCONT should be delivered promptly");
    assert_eq!(event, Some(SignalEvent::Continue));
}

#[tokio::test]
async fn prepare_loop_iteration_expires_stale_quit_confirm_and_redraws() {
    let mut app = test_app();
    let armed_at = app.task_clock_now();
    assert_eq!(app.handle_key_at(ctrl('c'), armed_at), None);
    assert!(app.quit_confirm_hint().is_some());

    app.set_task_clock_override(Some(armed_at + Duration::from_secs(5)));

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 12), &mut app, &host);
    state.redraw.needs_redraw = false;

    _ = prepare_loop_iteration(&mut terminal, &mut app, &mut state, &mut host)
        .await
        .expect("prepare_loop_iteration should succeed");

    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!state.redraw.needs_redraw);
    assert!(state.redraw.last_draw.is_some());
}

#[test]
fn permission_guard_notice_expiry_deadline_and_handler() {
    let (mut app, t_open, _rx) = guarded_permission_app();
    let expected_expiry = t_open + PERMISSION_GUARD_WINDOW;

    let notice_deadline = notice_expiry_deadline(&app);
    assert_eq!(
        notice_deadline.map(|(_, expires_at)| expires_at),
        Some(expected_expiry)
    );

    let mut redraw = RedrawState {
        needs_redraw: false,
        redraw_pending: false,
        last_draw: None,
    };

    handle_notice_expiry(&mut app, notice_deadline, &mut redraw);

    assert!(redraw.needs_redraw);
    assert_eq!(app.permission_guard_expiry(), None);
    assert!(!app.is_permission_guard_active(t_open));
    assert!(notice_expiry_deadline(&app).is_none());
}

#[test]
fn notice_expiry_deadline_schedules_elapsed_tick_for_timed_notice() {
    let base = std::time::Instant::now();
    let mut app = App::new(TEST_MODEL);
    app.set_task_clock_override(Some(base + Duration::from_millis(250)));
    app.notices_mut().upsert_at(
        crate::notices::Notice::new(
            "plugin.notice.goal.loop",
            crate::notices::NoticeSeverity::Accent,
            "Goal loop active",
        )
        .with_started_at(Some(base)),
        base,
    );

    let deadline = notice_expiry_deadline(&app);
    assert_eq!(
        deadline.map(|(_, at)| at),
        Some(base + Duration::from_secs(1))
    );

    let mut redraw = RedrawState {
        needs_redraw: false,
        redraw_pending: false,
        last_draw: None,
    };
    handle_notice_expiry(&mut app, deadline, &mut redraw);
    assert!(redraw.needs_redraw);
    assert!(app.notices().get("plugin.notice.goal.loop").is_some());
}

#[tokio::test]
async fn prepare_loop_iteration_expires_elapsed_permission_guard_and_redraws() {
    let (mut app, t_open, _rx) = guarded_permission_app();

    let mut terminal = Terminal::new(TestBackend::new(90, 16)).expect("create test terminal");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((90, 16), &mut app, &host);

    _ = prepare_loop_iteration(&mut terminal, &mut app, &mut state, &mut host)
        .await
        .expect("initial guarded prepare_loop_iteration should succeed");
    let guarded_screen = buffer_text(terminal.backend().buffer());
    assert!(
        guarded_screen.contains("Permission Required (keys guarded)"),
        "expected guarded permission title before expiry:\n{guarded_screen}"
    );

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    app.set_task_clock_override(Some(t_unlock));
    state.redraw.needs_redraw = false;
    state.redraw.last_draw = None;

    _ = prepare_loop_iteration(&mut terminal, &mut app, &mut state, &mut host)
        .await
        .expect("prepare_loop_iteration after expiry should succeed");

    assert_eq!(app.permission_guard_expiry(), None);
    assert!(!state.redraw.needs_redraw);
    assert!(state.redraw.last_draw.is_some());
    let unlocked_screen = buffer_text(terminal.backend().buffer());
    assert!(
        unlocked_screen.contains("Permission Required (y/a/n/d · Esc cancel)"),
        "expected unlocked permission hotkeys after expiry:\n{unlocked_screen}"
    );
    assert!(
        !unlocked_screen.contains("keys guarded"),
        "expected keys guarded hint to clear after expiry:\n{unlocked_screen}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_loop_expires_permission_guard_and_redraws_on_timer() {
    let (mut app, _t_open, _rx) = guarded_permission_app();
    assert!(app.permission_guard_expiry().is_some());

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let saw_guarded = std::sync::atomic::AtomicBool::new(false);
    let backend = QuitOnRenderBackend::close_on_render(90, 16, tx, move |text| {
        if text.contains("Permission Required (keys guarded)") {
            saw_guarded.store(true, std::sync::atomic::Ordering::SeqCst);
            return false;
        }
        saw_guarded.load(std::sync::atomic::Ordering::SeqCst)
            && text.contains("Permission Required (y/a/n/d · Esc cancel)")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should expire permission guard and redraw")
    .expect("run_loop should succeed");

    assert_eq!(app.permission_guard_expiry(), None);
}

fn guarded_permission_app() -> (App, Instant, oneshot::Receiver<PermissionDecision>) {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let rx = enqueue_bash_permission(&mut app, "cargo test");
    (app, t_open, rx)
}

#[test]
fn sync_agent_context_metadata_respects_compaction_enabled() {
    let cases = [
        ("enabled", true, Some(80), Some(80_000)),
        ("disabled", false, None, None),
    ];

    for (label, enabled, expected_pct, expected_tokens) in cases {
        let mut cfg = AgentConfig::new(TEST_MODEL);
        cfg.context_window = Some(100_000);
        cfg.compaction.enabled = enabled;
        cfg.compaction.auto_compact_pct = 80;
        cfg.compaction.reserve_tokens = 10_000;

        let agent = AgentTestBuilder::new(".").config(cfg).build();
        let mut app = test_app();

        super::super::sync_agent_context_metadata(&agent, &mut app);

        let snap = app.session_context_snapshot();
        assert_eq!(
            snap.auto_compact_threshold_pct, expected_pct,
            "case `{label}`"
        );
        assert_eq!(
            snap.compaction_threshold_tokens, expected_tokens,
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn run_loop_peers_command_lists_in_process_and_live_sessions() {
    let peers = TwoPeerSessions::start();
    let (tx_helper, _rx_helper) = steering_channel();
    _ = peers.mailbox_a.register("helper", tx_helper);

    let mut app =
        test_app().with_mailbox(Arc::clone(&peers.mailbox_a), Arc::clone(&peers.notify_a));

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::close_on_render(100, 16, tx.clone(), |text| {
        text.contains("Peers") && text.contains("session:session-b")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    for ch in "/peers".chars() {
        tx.send(Ok(Event::Key(key(ch)))).expect("send key");
    }
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");
    drop(tx);

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |_, _, _| Box::pin(stream::empty()),
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop should render /peers output and quit")
    .expect("run_loop should succeed");

    let Some(Overlay::Info {
        title,
        body: peer_markdown,
        streaming: false,
        ..
    }) = app.overlay()
    else {
        panic!(
            "/peers should open a non-streaming info overlay, got {:?}",
            app.overlay()
        );
    };
    assert_eq!(title, "Peers");
    assert_eq!(app.entries(), []);
    assert!(peer_markdown.contains("`helper`"));
    assert!(peer_markdown.contains("`session:session-b`"));
    assert!(peer_markdown.contains("repo `repo-b`"));
    assert!(peer_markdown.contains(&peers.repo_b.display().to_string()));
    assert!(peer_markdown.contains(&format!("pid {}", peers.handle_b.record().pid)));
    assert!(peer_markdown.contains("(Backend)"));

    peers.shutdown().await;
}

#[tokio::test]
async fn run_loop_wakes_idle_agent_on_cross_process_peer_message() {
    let peers = TwoPeerSessions::start();
    let mut app =
        test_app().with_mailbox(Arc::clone(&peers.mailbox_b), Arc::clone(&peers.notify_b));
    let agent = AgentTestBuilder::new(".")
        .turns([text_turn_with_usage("rebased", 10, 5)])
        .build();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(100, 16, tx.clone(), |text| {
        text.contains("rebased") && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let sender_mailbox = Arc::clone(&peers.mailbox_a);
    let send_task = tokio::spawn(async move {
        tokio::task::yield_now().await;
        sender_mailbox
            .send_any(ROOT_PEER_ID, "session:session-b", "please rebase")
            .await
            .expect("cross-process send to idle TUI");
    });

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            |messages, steering, cancel| {
                agent.run(
                    messages,
                    RunOptions::default()
                        .with_steering(steering)
                        .with_cancel(cancel),
                )
            },
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("idle run_loop should wake on cross-process mail and complete turn")
    .expect("run_loop should succeed");

    send_task.await.expect("send task should complete");

    let user_prompt = app
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::User(msg) => Some(msg.plain_text()),
            _ => None,
        })
        .expect("idle wake-up should record formatted peer prompt");
    assert!(user_prompt.contains("[Message from session:session-a"));
    assert!(user_prompt.contains("repo: repo-a"));
    assert!(user_prompt.contains(&format!("cwd: {}", peers.repo_a.display())));
    assert!(user_prompt.contains(&format!("pid: {}", peers.handle_a.record().pid)));
    assert!(user_prompt.contains("]: please rebase"));
    assert!(
        app.entries()
            .contains(&TranscriptEntry::Assistant("rebased".into()))
    );

    peers.shutdown().await;
}

#[tokio::test]
async fn run_loop_prunes_injected_peer_mail_on_error_and_interrupt_without_replay() {
    let mailbox = Arc::new(AgentMailbox::new());
    let (init_tx, _init_rx) = steering_channel();
    let notify = mailbox.register(ROOT_PEER_ID, init_tx);
    let mut app = test_app().with_mailbox(Arc::clone(&mailbox), notify);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut turn_count = 0usize;
    let send_mailbox = Arc::clone(&mailbox);
    let driver_mailbox = Arc::clone(&mailbox);
    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));

    let driver = async move {
        _ = frames_rx.recv().await;

        tx.send(Ok(Event::Key(key('a'))))
            .expect("send error prompt");
        tx.send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("submit error prompt");
        _ = wait_for_frame_containing(&mut frames_rx, "turn boom").await;
        assert_eq!(
            driver_mailbox.drain_inbox(ROOT_PEER_ID),
            Vec::new(),
            "injected peer mail should be pruned from inbox on error"
        );

        tx.send(Ok(Event::Key(key('b'))))
            .expect("send interrupt prompt");
        tx.send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("submit interrupt prompt");
        _ = wait_for_frame_containing(&mut frames_rx, "mid-turn interrupt").await;

        tx.send(Ok(Event::Key(ctrl('c')))).expect("send ctrl+c");
        _ = wait_for_frame_containing(&mut frames_rx, "Interrupted.").await;

        drop(tx);
    };

    let (loop_res, ()) = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        tokio::join!(
            run_test_loop(
                &mut terminal,
                &mut app,
                &mut events,
                |_, _, _| {
                    turn_count += 1;
                    let body = if turn_count == 1 {
                        "mid-turn error"
                    } else {
                        "mid-turn interrupt"
                    };
                    let msg = send_mailbox
                        .send("teammate", ROOT_PEER_ID, body)
                        .expect("send peer mail");
                    let injected = AgentEvent::SteeringInjected {
                        message: Message::user(msg.format_for_agent()),
                        mode: SteeringMode::Queue,
                        origin: ox_core::agent::SteeringOrigin::PeerMail,
                    };
                    if turn_count == 1 {
                        Box::pin(stream::iter([
                            injected,
                            AgentEvent::Error("turn boom".to_owned()),
                        ]))
                    } else {
                        Box::pin(stream::once(async move { injected }).chain(stream::pending()))
                    }
                },
                |_| Ok(()),
                |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
            ),
            driver,
        )
    })
    .await
    .expect("run_loop should finish after error and interrupt");

    loop_res.expect("run_loop should succeed");
    assert_eq!(
        turn_count, 2,
        "injected peer mail must not replay after error or interrupt"
    );
    assert_eq!(
        mailbox.drain_inbox(ROOT_PEER_ID),
        Vec::new(),
        "injected peer mail should be pruned from inbox on interrupt"
    );
}

struct TwoPeerSessions {
    _dir: tempfile::TempDir,
    repo_a: std::path::PathBuf,
    repo_b: std::path::PathBuf,
    mailbox_a: Arc<ox_core::mailbox::AgentMailbox>,
    notify_a: Arc<tokio::sync::Notify>,
    mailbox_b: Arc<ox_core::mailbox::AgentMailbox>,
    notify_b: Arc<tokio::sync::Notify>,
    handle_a: ox_core::mailbox::PeerSessionHandle,
    handle_b: ox_core::mailbox::PeerSessionHandle,
}

impl TwoPeerSessions {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry_dir = dir.path().join("peers");
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        std::fs::create_dir_all(repo_a.join(".git")).expect("create repo-a .git");
        std::fs::create_dir_all(repo_b.join(".git")).expect("create repo-b .git");

        let mailbox_a = Arc::new(AgentMailbox::new());
        let (tx_a, _rx_a) = steering_channel();
        let notify_a = mailbox_a.register(ROOT_PEER_ID, tx_a);

        let mailbox_b = Arc::new(AgentMailbox::new());
        let (tx_b, _rx_b) = steering_channel();
        let notify_b = mailbox_b.register(ROOT_PEER_ID, tx_b);

        let handle_a = PeerSessionHandle::start(
            PeerRegistry::new(registry_dir.clone()),
            Arc::clone(&mailbox_a),
            ROOT_PEER_ID,
            "session-a",
            repo_a.clone(),
            Some("Frontend".to_owned()),
        )
        .expect("start handle_a");

        let handle_b = PeerSessionHandle::start(
            PeerRegistry::new(registry_dir),
            Arc::clone(&mailbox_b),
            ROOT_PEER_ID,
            "session-b",
            repo_b.clone(),
            Some("Backend".to_owned()),
        )
        .expect("start handle_b");

        Self {
            _dir: dir,
            repo_a,
            repo_b,
            mailbox_a,
            notify_a,
            mailbox_b,
            notify_b,
            handle_a,
            handle_b,
        }
    }

    async fn shutdown(self) {
        self.handle_b.shutdown().await;
        self.handle_a.shutdown().await;
    }
}

#[tokio::test]
async fn run_loop_renders_plugin_lifecycle_restart_and_unavailable_events() {
    let (lifecycle_tx, lifecycle_rx) = mpsc::unbounded_channel();
    let mut app = test_app().with_plugin_lifecycle_receiver(lifecycle_rx);

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(100, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        lifecycle_tx
            .send(PluginLifecycleEvent::Restarting {
                plugin: "tools".into(),
                attempt: 1,
                max_attempts: 3,
            })
            .expect("send restarting");
        _ = wait_for_frame_containing(&mut frames_rx, "Restarting plugin tools (attempt 1/3)...")
            .await;

        lifecycle_tx
            .send(PluginLifecycleEvent::Unavailable {
                plugin: "tools".into(),
                reason: "crash loop".into(),
            })
            .expect("send unavailable");
        _ = wait_for_frame_containing(&mut frames_rx, "1 plugin unavailable").await;

        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should exit after event stream closes")
    .expect("run_loop should succeed");
    driver.await.expect("driver task");

    assert_eq!(app.unavailable_plugin_count(), 1);
    assert!(app.active_plugin_restart().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("Plugin `tools` is unavailable (crash loop)")
                && msg.contains("/plugin reload")
                && msg.contains("ox.log")
                && msg.contains("/doctor")
                && msg.contains("/feedback")
    ));
}

#[tokio::test]
async fn run_loop_streams_team_events_and_cancels_subagent_on_k() {
    let (team_tx, team_rx) = mpsc::unbounded_channel();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "ready", 2, 1,
    )]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = Arc::new(TeamHandle::new(spawner).with_event_sender(team_tx));
    let agent_name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("worker-1".into()),
                description: Some("long audit".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec {
                lifecycle: SpawnLifecycle::Persistent,
                ..SpawnSpec::new("audit", PathBuf::from("/tmp"))
            },
        )
        .await
        .expect("spawn persistent teammate");

    let mut app = test_app()
        .with_team(Arc::clone(&team))
        .with_team_event_receiver(team_rx);

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(100, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        let waiting = format!("worker-1 · {TEST_MODEL} (waiting)");
        _ = wait_for_frame_containing(&mut frames_rx, &waiting).await;

        events_tx
            .send(Ok(Event::Key(key(KeyCode::Down))))
            .expect("send Down");
        events_tx.send(Ok(Event::Key(key('k')))).expect("send k");

        let cancelled = format!("worker-1 · {TEST_MODEL} (cancelled)");
        _ = wait_for_frame_containing(&mut frames_rx, &cancelled).await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should exit after event stream closes")
    .expect("run_loop should succeed");
    driver.await.expect("driver task");
    _ = team.shutdown_all().await;

    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.background_tasks()[0].name, agent_name);
    assert_eq!(app.background_tasks()[0].state, TaskState::Cancelled);
    assert!(
        app.session(&crate::app::SessionTarget::Subagent(agent_name))
            .expect("subagent session")
            .entries()
            .contains(&TranscriptEntry::Assistant("ready".into()))
    );
}

#[tokio::test]
async fn run_loop_streams_plugin_task_events_and_cancels_plugin_task_on_k() {
    let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<String>();
    let manifest = PluginManifest {
        capabilities: PluginCapabilities {
            background_tasks: true,
            ..PluginCapabilities::default()
        },
        ..PluginManifest::new("tools", "0.1.0")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request(METHOD_TASK_CANCEL, move |params| {
                let id = params["task_id"].as_str().unwrap_or_default().to_owned();
                _ = cancel_tx.send(id);
                ScriptedReply::Result(serde_json::json!({ "cancelled": true }))
            })
            .connect()
            .await
            .expect("connect scripted plugin"),
    );

    let (task_tx, task_rx) = mpsc::unbounded_channel();
    let mut app = test_app()
        .with_plugins(vec![Arc::clone(&plugin)])
        .with_plugin_task_event_receiver(task_rx);

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(100, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        task_tx
            .send(crate::test_support::plugin_task_started(
                "tools",
                "bg-42",
                "bash",
                "cargo test",
                Some("Run tests"),
            ))
            .expect("send task started");
        task_tx
            .send(PluginTaskEvent::Output {
                plugin_name: "tools".into(),
                params: TaskOutputParams {
                    task_id: "bg-42".into(),
                    stream: TaskOutputStream::Stdout,
                    chunk: "running 10 tests\n".into(),
                    session_id: None,
                },
            })
            .expect("send task output");

        _ = wait_for_frame_containing(&mut frames_rx, "cargo test").await;
        _ = wait_for_frame_containing(&mut frames_rx, "running 10 tests").await;

        events_tx
            .send(Ok(Event::Key(key(KeyCode::Down))))
            .expect("send Down");
        events_tx.send(Ok(Event::Key(key('k')))).expect("send k");

        let cancelled_id = cancel_rx.recv().await.expect("receive task/cancel");
        assert_eq!(cancelled_id, "bg-42");

        task_tx
            .send(PluginTaskEvent::Finished {
                plugin_name: "tools".into(),
                params: TaskFinishedParams {
                    task_id: "bg-42".into(),
                    state: TaskFinalState::Cancelled,
                    exit_code: None,
                    summary: None,
                    session_id: None,
                },
            })
            .expect("send task finished");

        _ = wait_for_frame_containing(&mut frames_rx, "(cancelled)").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut app, &mut events),
    )
    .await
    .expect("run_loop should exit after event stream closes")
    .expect("run_loop should succeed");
    driver.await.expect("driver task");

    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.background_tasks()[0].state, TaskState::Cancelled);
}

#[tokio::test]
async fn run_loop_auto_opens_diff_pane_only_on_wide_terminal_when_configured() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    crate::test_support::run_git(root, &["init", "-b", "main"]);

    let mut cfg = crate::style::config::TuiConfig::default();
    cfg.layout.diff_pane = true;

    let mut wide_app = test_app()
        .with_tui_config(cfg.clone())
        .with_cwd(root.to_string_lossy());
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(120, 24, frames_tx);
    let mut terminal = Terminal::new(backend).expect("wide terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        _ = wait_for_frame_containing(&mut frames_rx, "Working tree clean").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut wide_app, &mut events),
    )
    .await
    .expect("wide run_loop exit")
    .expect("wide run_loop ok");
    driver.await.expect("driver");

    assert!(wide_app.is_diff_pane_open());
    assert!(!wide_app.is_diff_pane_focused());

    let mut narrow_app = test_app()
        .with_tui_config(cfg)
        .with_cwd(root.to_string_lossy());
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(80, 24, frames_tx);
    let mut terminal = Terminal::new(backend).expect("narrow terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        _ = frames_rx.recv().await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop_with_noop_handlers(&mut terminal, &mut narrow_app, &mut events),
    )
    .await
    .expect("narrow run_loop exit")
    .expect("narrow run_loop ok");
    driver.await.expect("driver");

    assert!(!narrow_app.is_diff_pane_open());
}

#[tokio::test]
async fn run_loop_refreshes_diff_pane_asynchronously_after_write_edit_and_bash_tools() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    crate::test_support::run_git(root, &["init", "-b", "main"]);
    std::fs::write(root.join("app.txt"), "before\n").expect("write");
    crate::test_support::run_git(root, &["add", "app.txt"]);
    crate::test_support::run_git(root, &["commit", "-m", "init"]);

    let mut cfg = crate::style::config::TuiConfig::default();
    cfg.layout.diff_pane = true;
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_cwd(root.to_string_lossy());

    let root_clone = root.to_path_buf();
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let backend = SnapshotBackend::new(120, 24, frames_tx);
    let mut terminal = Terminal::new(backend).expect("terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));

    let driver = tokio::spawn(async move {
        _ = wait_for_frame_containing(&mut frames_rx, "Working tree clean").await;
        events_tx.send(Ok(Event::Key(key('g')))).expect("send g");
        events_tx
            .send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send enter");

        _ = wait_for_frame_containing(&mut frames_rx, "+after_edit").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_test_loop(
            &mut terminal,
            &mut app,
            &mut events,
            move |_messages, _steering, _cancel| {
                let dir = root_clone.clone();
                Box::pin(stream::once(async move {
                    std::fs::write(dir.join("app.txt"), "after_edit\n").expect("mutate file");
                    AgentEvent::ToolResult {
                        call_id: "c1".into(),
                        name: "edit".into(),
                        content: "ok".into(),
                        is_error: false,
                        display: None,
                    }
                }))
            },
            |_| Ok(()),
            |_, initial| Ok(EditorOutcome::Updated(initial.to_owned())),
        ),
    )
    .await
    .expect("run_loop exit")
    .expect("run_loop ok");
    driver.await.expect("driver");

    let snap = app
        .diff_pane()
        .expect("diff pane open")
        .snapshot
        .as_ref()
        .expect("snapshot populated");
    assert_eq!(snap.files.len(), 1);
    assert_eq!(snap.files[0].path, "app.txt");
}

#[tokio::test]
async fn run_loop_dispatches_queued_compact_when_turn_finishes() {
    let mut app = test_app();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let backend = SnapshotBackend::new(100, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));
    let mut signals = stream::pending::<SignalEvent>();

    let (agent_tx, agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let agent_rx = std::sync::Mutex::new(Some(agent_rx));
    let observed_focus = Arc::new(std::sync::Mutex::new(None::<Option<String>>));
    let observed_focus_clone = Arc::clone(&observed_focus);

    let host = TestHost {
        start_turn: Box::new(move |_messages, _steering, _cancel| {
            let mut rx = agent_rx
                .lock()
                .expect("lock agent_rx")
                .take()
                .expect("turn started once");
            Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)))
        }),
        start_compact: Box::new(move |messages, trigger, focus, _cancel| {
            assert_eq!(trigger, ox_core::compaction::CompactionTrigger::Manual);
            *observed_focus_clone.lock().expect("lock focus") = Some(focus);
            let before = messages.len();
            Some(Box::pin(async move {
                Some(Ok(super::super::CompactPrepared::Mock {
                    original_messages: messages,
                    next_messages: vec![
                        Message::user("<compaction-summary>brief</compaction-summary>")
                            .with_compaction(ox_core::compaction::CompactionMetadata {
                                summary: "brief".into(),
                                ..ox_core::compaction::CompactionMetadata::default()
                            }),
                    ],
                    outcome: Box::new(ox_core::compaction::CompactionOutcome {
                        summary: "brief".into(),
                        metadata: ox_core::compaction::CompactionMetadata {
                            summary: "brief".into(),
                            ..ox_core::compaction::CompactionMetadata::default()
                        },
                        before_messages: before,
                        after_messages: 1,
                        compacted_prefix_len: before,
                        trigger: ox_core::compaction::CompactionTrigger::Manual,
                        preserved_context_tags: Vec::new(),
                    }),
                }))
            }))
        }),
        ..TestHost::default()
    };

    let driver = tokio::spawn(async move {
        events_tx.send(Ok(Event::Key(key('h')))).expect("send h");
        events_tx
            .send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send enter");
        _ = wait_for_frame_containing(&mut frames_rx, "Thinking").await;

        for ch in "/compact keep tests".chars() {
            events_tx
                .send(Ok(Event::Key(key(ch))))
                .expect("send compact char");
        }
        events_tx
            .send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send compact enter");
        _ = wait_for_frame_containing(&mut frames_rx, "Queued /compact").await;

        agent_tx
            .send(AgentEvent::TextDelta("done".into()))
            .expect("send delta");
        agent_tx
            .send(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: vec![Message::user("h"), Message::assistant("done")],
            })
            .expect("send done");

        _ = wait_for_frame_containing(&mut frames_rx, "Compacted context").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop exit")
    .expect("run_loop ok");
    driver.await.expect("driver");

    assert_eq!(app.pending_compact(), None);
    assert!(
        !app.is_busy(),
        "manual compaction must clear busy state on completion"
    );
    assert_eq!(
        *observed_focus.lock().expect("lock focus"),
        Some(Some("keep tests".to_owned()))
    );
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::System(msg) if msg.contains("Compacted context (manual)")
    )));
}

#[tokio::test]
async fn run_loop_manual_compact_stays_responsive_and_cancels_on_ctrl_c_and_esc() {
    for (label, cancel_key) in [("ctrl-c", ctrl('c')), ("esc", key(KeyCode::Esc))] {
        let mut app = test_app().with_messages(vec![
            Message::user("first question"),
            Message::assistant("first answer"),
        ]);
        let original_messages = app.messages().to_vec();
        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
        let backend = SnapshotBackend::new(100, 14, frames_tx);
        let mut terminal = Terminal::new(backend).expect("create test terminal");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));
        let mut signals = stream::pending::<SignalEvent>();

        let started = Arc::new(tokio::sync::Notify::new());
        let started_ref = Arc::clone(&started);
        let was_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_ref = Arc::clone(&was_cancelled);

        let host = TestHost {
            start_compact: Box::new(move |_messages, trigger, _focus, cancel| {
                assert_eq!(trigger, ox_core::compaction::CompactionTrigger::Manual);
                let started = Arc::clone(&started_ref);
                let cancelled = Arc::clone(&cancelled_ref);
                Some(Box::pin(async move {
                    started.notify_one();
                    cancel.cancelled().await;
                    cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    None
                }))
            }),
            ..TestHost::default()
        };

        let driver = tokio::spawn(async move {
            for ch in "/compact".chars() {
                events_tx
                    .send(Ok(Event::Key(key(ch))))
                    .expect("send compact char");
            }
            events_tx
                .send(Ok(Event::Key(key(KeyCode::Enter))))
                .expect("send compact enter");

            started.notified().await;
            _ = wait_for_frame_containing(&mut frames_rx, "Compacting context...").await;

            // Event loop must remain responsive to resize while compacting.
            events_tx
                .send(Ok(Event::Resize(90, 14)))
                .expect("send resize while compacting");
            events_tx
                .send(Ok(Event::Key(cancel_key)))
                .expect("send cancel key");

            _ = wait_for_frame_containing(&mut frames_rx, "Interrupted.").await;
            drop(events_tx);
        });

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        )
        .await
        .expect("run_loop exit")
        .expect("run_loop ok");
        driver.await.expect("driver");

        assert!(
            was_cancelled.load(std::sync::atomic::Ordering::SeqCst),
            "{label}: cancelling manual compaction must trigger cancellation token"
        );
        assert!(
            !app.is_busy(),
            "{label}: cancelling manual compaction must clear busy state"
        );
        assert_eq!(
            app.messages(),
            original_messages.as_slice(),
            "{label}: cancelled manual compaction must preserve message history"
        );
    }
}

#[tokio::test]
async fn run_loop_manual_compact_queues_prompt_and_ignores_duplicate_compact() {
    let mut app = test_app().with_messages(vec![
        Message::user("first question"),
        Message::assistant("first answer"),
    ]);
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let backend = SnapshotBackend::new(100, 14, frames_tx);
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));
    let mut signals = stream::pending::<SignalEvent>();

    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release_rx = std::sync::Mutex::new(Some(release_rx));
    let started_turns = Arc::new(std::sync::Mutex::new(Vec::<Message>::new()));
    let started_turns_ref = Arc::clone(&started_turns);

    let host = TestHost {
        start_compact: Box::new(move |messages, trigger, _focus, _cancel| {
            assert_eq!(trigger, ox_core::compaction::CompactionTrigger::Manual);
            let rx = release_rx
                .lock()
                .expect("lock release_rx")
                .take()
                .expect("compact started once");
            let before = messages.len();
            Some(Box::pin(async move {
                _ = rx.await;
                Some(Ok(super::super::CompactPrepared::Mock {
                    original_messages: messages,
                    next_messages: vec![
                        Message::user("<compaction-summary>compacted</compaction-summary>")
                            .with_compaction(ox_core::compaction::CompactionMetadata {
                                summary: "compacted".into(),
                                ..ox_core::compaction::CompactionMetadata::default()
                            }),
                    ],
                    outcome: Box::new(ox_core::compaction::CompactionOutcome {
                        summary: "compacted".into(),
                        metadata: ox_core::compaction::CompactionMetadata {
                            summary: "compacted".into(),
                            ..ox_core::compaction::CompactionMetadata::default()
                        },
                        before_messages: before,
                        after_messages: 1,
                        compacted_prefix_len: before,
                        trigger: ox_core::compaction::CompactionTrigger::Manual,
                        preserved_context_tags: Vec::new(),
                    }),
                }))
            }))
        }),
        start_turn: Box::new(move |messages, _steering, _cancel| {
            if let Some(last_user) = messages.last().cloned() {
                started_turns_ref
                    .lock()
                    .expect("lock started_turns")
                    .push(last_user);
            }
            let mut next_messages = messages;
            next_messages.push(Message::assistant("follow-up reply"));
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("follow-up reply".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: next_messages,
                },
            ]))
        }),
        ..TestHost::default()
    };

    let driver = tokio::spawn(async move {
        send_line(&events_tx, "/compact");
        _ = wait_for_frame_containing(&mut frames_rx, "Compacting context...").await;

        // Duplicate /compact during manual compaction warns instead of queueing pending_compact.
        send_line(&events_tx, "/compact again");
        _ = wait_for_frame_containing(&mut frames_rx, "Compaction is already in progress.").await;

        // Submitting a prompt during manual compaction must queue it until compaction finishes.
        send_line(&events_tx, "after compact");

        _ = release_tx.send(());
        _ = wait_for_frame_containing(&mut frames_rx, "follow-up reply").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop exit")
    .expect("run_loop ok");
    driver.await.expect("driver");

    assert_eq!(app.pending_compact(), None);
    assert!(!app.is_busy());
    assert_eq!(
        *started_turns.lock().expect("lock started_turns"),
        vec![Message::user("after compact")]
    );
}

#[tokio::test]
async fn run_loop_drops_rejected_prompt_before_next_accepted_prompt() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-1")
        .title("Hook rejection")
        .into_shared_store();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("accepted reply")]));
    let hooks = prompt_block_hook_runner("blocked prompt", "policy violation").await;

    let agent = Arc::new(
        AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .build()
            .with_hooks(hooks)
            .with_session(Arc::clone(&store), "session-1"),
    );

    let mut app = test_app().with_session_id("session-1");
    app.set_session_store(Arc::clone(&store));

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let mut terminal =
        Terminal::new(SnapshotBackend::new(80, 16, frames_tx)).expect("create terminal");
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| events_rx.poll_recv(cx)));
    let mut signals = Box::pin(stream::pending::<SignalEvent>());

    let start_agent = Arc::clone(&agent);
    let persist_agent = Arc::clone(&agent);
    let host = TestHost {
        start_turn: Box::new(move |messages, steering, cancel| {
            start_agent.run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        persist_turn_messages_async: Some(Box::new(move |messages, prefix_len, compacted| {
            let persist_agent = Arc::clone(&persist_agent);
            Box::pin(async move {
                super::super::persist_agent_turn_messages(
                    &persist_agent,
                    &messages,
                    prefix_len,
                    compacted,
                )
                .await
            })
        })),
        ..TestHost::default()
    };

    let driver = tokio::spawn(async move {
        send_line(&events_tx, "blocked prompt");
        _ = wait_for_frame_containing(&mut frames_rx, "Blocked by hook: policy violation").await;

        send_line(&events_tx, "allowed prompt");
        _ = wait_for_frame_containing(&mut frames_rx, "accepted reply").await;
        drop(events_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop exit")
    .expect("run_loop ok");
    driver.await.expect("driver");

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, vec![Message::user("allowed prompt")]);

    let persisted = store
        .lock()
        .expect("lock store")
        .load_messages("session-1")
        .expect("load persisted messages");
    assert_eq!(
        persisted
            .iter()
            .map(|row| row.message.clone())
            .collect::<Vec<_>>(),
        vec![
            Message::user("allowed prompt"),
            Message::assistant("accepted reply"),
        ]
    );
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::System("Blocked by hook: policy violation".into()),
            TranscriptEntry::User("allowed prompt".into()),
            TranscriptEntry::Assistant("accepted reply".into()),
        ]
    );
}

#[tokio::test]
async fn run_loop_handles_set_mouse_capture_success() {
    let mut app = test_app();
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut recorded = Vec::new();
    let mut signals = stream::pending();

    let steps = [
        ("/mouse on", true, "Mouse capture: on (session only)"),
        (
            "/mouse off",
            false,
            "Mouse capture: off, native text selection enabled (session only)",
        ),
        (
            "/mouse off",
            false,
            "Mouse capture: off, native text selection enabled (session only)",
        ),
        ("/mouse on", true, "Mouse capture: on (session only)"),
    ];

    for (idx, (cmd, expected_enabled, expected_message)) in steps.into_iter().enumerate() {
        let label = format!("step {idx} ({cmd})");
        let mut step_events = Box::pin(stream::iter(line_events(cmd)));
        run_loop(
            &mut terminal,
            &mut app,
            &mut step_events,
            &mut signals,
            TestHost {
                on_set_mouse_capture: Box::new(|_, enabled| {
                    recorded.push(enabled);
                    Ok(())
                }),
                ..TestHost::default()
            },
        )
        .await
        .unwrap_or_else(|err| panic!("{label}: run_loop failed: {err}"));

        assert_eq!(app.mouse_capture(), expected_enabled, "{label}");
        assert_mouse_capture_notice(&app, NoticeSeverity::Info, expected_message, &label);
    }

    assert_eq!(recorded, vec![true, false, false, true]);
}

#[tokio::test]
async fn run_loop_handles_set_mouse_capture_error() {
    let cases = [
        (
            true,
            "/mouse on",
            "Failed to enable mouse capture (still on): tty write failed",
        ),
        (
            false,
            "/mouse on",
            "Failed to enable mouse capture (still off): tty write failed",
        ),
        (
            true,
            "/mouse off",
            "Failed to disable mouse capture (still on, hold Shift to select): tty write failed",
        ),
        (
            false,
            "/mouse off",
            "Failed to disable mouse capture (still off): tty write failed",
        ),
    ];

    for (initial_mouse_capture, cmd, expected_message) in cases {
        let label = format!("initial={initial_mouse_capture}, cmd={cmd}");
        let mut app = test_app().with_mouse_capture(initial_mouse_capture);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
        let mut signals = stream::pending();

        let mut err_input = line_events(cmd);
        err_input.push(Ok(Event::Key(key('z'))));
        let mut err_events = Box::pin(stream::iter(err_input));
        run_loop(
            &mut terminal,
            &mut app,
            &mut err_events,
            &mut signals,
            TestHost {
                on_set_mouse_capture: Box::new(|_, _| bail!("tty write failed")),
                ..TestHost::default()
            },
        )
        .await
        .unwrap_or_else(|err| panic!("{label}: run_loop should survive failure: {err}"));

        assert_eq!(
            app.mouse_capture(),
            initial_mouse_capture,
            "{label}: failed terminal toggle must leave app mouse_capture unchanged"
        );
        assert_eq!(
            app.input(),
            "z",
            "{label}: event loop should continue after mouse capture failure"
        );
        assert_mouse_capture_notice(&app, NoticeSeverity::Error, expected_message, &label);
    }
}

#[tokio::test]
async fn run_loop_reports_mouse_capture_notices_in_fullscreen() {
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut signals = stream::pending();
    let mut app =
        test_app().with_messages(vec![Message::user("first"), Message::assistant("reply")]);
    app.keymap_mut()
        .bind(KeyChord::alt('x'), CommandId::ToggleMouseCapture);
    app.upsert_notice(
        Notice::new(
            MOUSE_CAPTURE_NOTICE_KEY,
            NoticeSeverity::Info,
            "Mouse capture: on (session only)",
        )
        .queued(),
    );
    assert!(app.notices().get(MOUSE_CAPTURE_NOTICE_KEY).is_some());

    app.set_input("/rewind".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    let mut ok_events = Box::pin(stream::iter(vec![Ok(Event::Key(alt('x')))]));
    run_loop(
        &mut terminal,
        &mut app,
        &mut ok_events,
        &mut signals,
        TestHost::default(),
    )
    .await
    .expect("run_loop should toggle mouse capture in fullscreen");

    assert!(!app.mouse_capture());
    assert_eq!(
        app.notices().get(MOUSE_CAPTURE_NOTICE_KEY),
        None,
        "fullscreen mouse capture toggle should clear stale normal-mode notice"
    );
    let fs_notice = app
        .fullscreen_notice()
        .expect("fullscreen info notice should be set");
    assert_eq!(fs_notice.severity, NoticeSeverity::Info);
    assert_eq!(
        fs_notice.message,
        "Mouse capture: off, native text selection enabled (session only)"
    );

    let mut err_events = Box::pin(stream::iter(vec![Ok(Event::Key(alt('x')))]));
    run_loop(
        &mut terminal,
        &mut app,
        &mut err_events,
        &mut signals,
        TestHost {
            on_set_mouse_capture: Box::new(|_, _| bail!("broken pipe")),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should report fullscreen error notice");

    assert!(!app.mouse_capture());
    let fs_err_notice = app
        .fullscreen_notice()
        .expect("fullscreen error notice should be set");
    assert_eq!(fs_err_notice.severity, NoticeSeverity::Error);
    assert_eq!(
        fs_err_notice.message,
        "Failed to enable mouse capture (still off): broken pipe"
    );
}

#[tokio::test]
async fn exact_and_prefix_chord_timeout_executes_fallback_action_in_run_loop() {
    let custom_toml = toml::toml! {
        "open-editor" = "ctrl+g"
        "open-palette" = "ctrl+g ctrl+p"
    };
    let kb_cfg = parse_keybindings_table(custom_toml).expect("custom keybindings should parse");
    let keymap = Keymap::from_config(&kb_cfg).expect("custom keymap");
    let mut tui_cfg = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    tui_cfg.input.chord_timeout_ms = 50;

    let mut app = App::new(TEST_MODEL)
        .with_tui_config(tui_cfg)
        .with_statusline(StatusLineConfig::disabled())
        .with_keymap(keymap);

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let editor_opened = Arc::new(AtomicUsize::new(0));
    let editor_opened_host = Arc::clone(&editor_opened);
    let mut quit_tx = Some(ev_tx);

    quit_tx
        .as_ref()
        .expect("ev_tx")
        .send(Ok(Event::Key(ctrl('g'))))
        .expect("send prefix");

    let host = TestHost::<TestBackend> {
        open_editor: Box::new(move |_term, _initial| {
            editor_opened_host.fetch_add(1, Ordering::SeqCst);
            // Close the event stream so run_loop exits after applying the editor result.
            drop(quit_tx.take());
            Ok(EditorOutcome::Updated("edited-after-timeout".into()))
        }),
        ..TestHost::default()
    };

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
    let mut events = Box::pin(stream::poll_fn(move |cx| ev_rx.poll_recv(cx)));
    let mut signals = stream::pending();

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("ExactAndPrefix fallback should fire before timeout")
    .expect("run_loop should exit cleanly");

    assert_eq!(
        editor_opened.load(Ordering::SeqCst),
        1,
        "expired ExactAndPrefix chord must execute its AppAction fallback without another key"
    );
    assert_eq!(app.input(), "edited-after-timeout");
}

#[tokio::test]
async fn exact_and_prefix_mismatch_executes_fallback_and_queued_followup_action_in_run_loop() {
    let custom_toml = toml::toml! {
        "open-editor" = "ctrl+g"
        "open-palette" = "ctrl+g ctrl+p"
    };
    let kb_cfg = parse_keybindings_table(custom_toml).expect("custom keybindings should parse");
    let keymap = Keymap::from_config(&kb_cfg).expect("custom keymap");
    let mut app = test_app().with_keymap(keymap);
    app.set_input("submit me".into());

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, ev_tx.clone(), |text| {
        text.contains("reply") && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("test terminal");
    let editor_opened = Arc::new(AtomicUsize::new(0));
    let editor_opened_host = Arc::clone(&editor_opened);
    let turns_started = Arc::new(AtomicUsize::new(0));
    let turns_started_host = Arc::clone(&turns_started);

    ev_tx
        .send(Ok(Event::Key(ctrl('g'))))
        .expect("send exact-and-prefix chord");
    ev_tx
        .send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send non-matching follow-up action key");

    let host = TestHost {
        open_editor: Box::new(move |_term, initial| {
            editor_opened_host.fetch_add(1, Ordering::SeqCst);
            Ok(EditorOutcome::Updated(initial.to_owned()))
        }),
        start_turn: Box::new(move |mut messages, _steering, _cancel| {
            turns_started_host.fetch_add(1, Ordering::SeqCst);
            messages.push(Message::assistant("reply"));
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("reply".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages,
                },
            ]))
        }),
        ..TestHost::default()
    };

    let mut events = Box::pin(stream::poll_fn(move |cx| ev_rx.poll_recv(cx)));
    let mut signals = stream::pending();

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop should execute both fallback and queued follow-up action")
    .expect("run_loop should exit cleanly");

    assert_eq!(editor_opened.load(Ordering::SeqCst), 1);
    assert_eq!(turns_started.load(Ordering::SeqCst), 1);
    assert_eq!(
        app.messages(),
        &[Message::user("submit me"), Message::assistant("reply")]
    );
}

#[tokio::test]
async fn injected_shell_completing_during_active_turn_buffers_until_done_and_preserves_rewind() {
    let mut app = test_app();
    let mut host = TestHost::<TestBackend>::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
    let mut state = LoopState::new((80, 16), &mut app, &host);

    // User starts a turn while an idle `!cmd` is still running in the background.
    let messages_before_turn = app.submit_user_message("explain bug".into(), Vec::new());
    state.active_turn.stream = Some(Box::pin(stream::pending()));

    // Buffer injected completions while a turn is active so messages and transcript stay aligned.
    handle_background_event(
        shell_outcome("echo diag", "diag-ok", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.messages().len(), 1);
    assert_eq!(app.entries().len(), 1);
    assert_eq!(state.pending_injected_shells.len(), 1);

    // Non-injected `!!cmd` still applies immediately while busy.
    handle_background_event(
        shell_outcome("pwd", "/work", false, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.messages().len(), 1);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Shell {
            command,
            injected: false,
            ..
        }) if command == "pwd"
    ));

    // Turn finishes with Done -> buffered injected shell flushes immediately afterward.
    let mut done_messages = messages_before_turn;
    done_messages.push(Message::assistant("here is why"));
    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);
    handle_agent_select(
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: done_messages,
        }),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
        redraw_timer.as_mut(),
    )
    .await
    .expect("handle_agent_select");

    let expected_injected = indoc! {"
        $ echo diag
        (exit 0)
        diag-ok"
    };
    assert!(state.pending_injected_shells.is_empty());
    assert!(
        !state.turn_persistence.has_unsaved_turn(),
        "detached app without a session store must not mark turn_persistence unsaved"
    );
    assert_eq!(app.messages().len(), 3);
    assert_eq!(app.messages()[2], Message::user(expected_injected));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Shell {
            command,
            output,
            injected: true,
            ..
        }) if command == "echo diag" && output == "diag-ok"
    ));

    // Rewinding to before turn #2 (the injected shell turn) removes ONLY the injected shell
    // and leaves turn #1 aligned across messages and entries.
    let removed = app
        .apply_rewind(1, false)
        .expect("injected shell should be rewindable turn #2");
    assert_eq!(removed, expected_injected);
    assert_eq!(
        app.messages(),
        &[
            Message::user("explain bug"),
            Message::assistant("here is why"),
        ]
    );
    assert!(
        !app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Shell { injected: true, .. })),
        "rewinding before injected shell turn must remove its entry"
    );
}

#[tokio::test]
async fn injected_shell_completing_during_active_turn_flushes_on_interrupt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    let cwd = dir.path().to_str().expect("utf8");
    store
        .lock()
        .expect("lock store")
        .create_session("s-int", "Interrupt session", TEST_MODEL, cwd)
        .expect("create session");

    let mut app = test_app()
        .with_cwd(cwd)
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-int");
    let mut host = store_backed_host(&store, Some("s-int"));
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
    let mut state = LoopState::new((80, 16), &mut app, &host);

    _ = app.submit_user_message("in flight".into(), Vec::new());
    state.active_turn.stream = Some(Box::pin(stream::pending()));

    handle_background_event(
        shell_outcome("echo after-int", "int-ok", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(state.pending_injected_shells.len(), 1);
    assert_eq!(app.messages().len(), 1);

    app.interrupt_active_turn();
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(&mut ctx, AppAction::InterruptTurn)
            .await
            .expect("handle InterruptTurn");
    }

    let expected_injected = indoc! {"
        $ echo after-int
        (exit 0)
        int-ok"
    };
    assert!(state.pending_injected_shells.is_empty());
    assert_eq!(
        app.messages().last(),
        Some(&Message::user(expected_injected))
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Shell {
            command,
            output,
            injected: true,
            ..
        }) if command == "echo after-int" && output == "int-ok"
    ));
    assert!(!state.turn_persistence.has_unsaved_turn());
    let persisted = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages("s-int")
        .expect("load persisted");
    assert_eq!(persisted.last(), Some(&Message::user(expected_injected)));
}

#[tokio::test]
async fn injected_shell_completing_during_manual_compact_flushes_after_compaction() {
    let original = vec![Message::user("old turn"), Message::assistant("old reply")];
    let mut app = test_app().with_messages(original.clone());
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 16), &mut app, &host);

    let (compact_gen, _cancel) = state.active_manual_compact.start();
    app.begin_manual_compaction();

    // Idle `!cmd` finishes while manual compaction is running.
    handle_background_event(
        shell_outcome("git status", "clean", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(state.pending_injected_shells.len(), 1);
    assert_eq!(
        app.messages(),
        original.as_slice(),
        "messages must stay unchanged while manual compaction is in flight"
    );

    let summary_meta = CompactionMetadata {
        summary: "compact summary".into(),
        ..CompactionMetadata::default()
    };
    let compacted_messages = vec![
        Message::user("<compaction-summary>compact summary</compaction-summary>")
            .with_compaction(summary_meta.clone()),
    ];
    let outcome = CompactionOutcome {
        trigger: CompactionTrigger::Manual,
        before_messages: 2,
        after_messages: 1,
        summary: "compact summary".into(),
        metadata: summary_meta,
        compacted_prefix_len: 2,
        preserved_context_tags: Vec::new(),
    };

    handle_background_event(
        BackgroundEvent::Compact(Box::new(CompactOutcome {
            generation: compact_gen,
            manual: true,
            result: Ok(CompactPrepared::Mock {
                original_messages: original,
                next_messages: compacted_messages,
                outcome: Box::new(outcome),
            }),
        })),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;

    assert!(!app.is_busy());
    assert!(state.pending_injected_shells.is_empty());
    assert_eq!(app.messages().len(), 2);
    assert_eq!(
        app.messages()[1],
        Message::user(indoc! {"
            $ git status
            (exit 0)
            clean"
        })
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Shell {
            command,
            injected: true,
            ..
        }) if command == "git status"
    ));
}

#[tokio::test]
async fn shell_completions_from_previous_session_or_rewind_are_cancelled_and_dropped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    let cwd = dir.path().to_str().expect("utf8");
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("session-a", "Session A", TEST_MODEL, cwd)
            .expect("create session-a");
        guard
            .create_session("session-b", "Session B", TEST_MODEL, cwd)
            .expect("create session-b");
        guard
            .append_message("session-a", &Message::user("turn 1"))
            .expect("append a");
        guard
            .append_message("session-b", &Message::user("hello b"))
            .expect("append b");
    }

    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("session-a")
        .with_messages(vec![Message::user("turn 1")]);
    let mut host = store_backed_host(&store, Some("session-a"));
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    let mut state = LoopState::new((80, 16), &mut app, &host);

    let gen_before_switch = state.session_generation;
    assert_transition_cancels_shells(
        "switch",
        AppAction::SwitchSession("session-b".into()),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await;

    let (msg_count_b, entry_count_b) = (app.messages().len(), app.entries().len());
    handle_background_event(
        shell_outcome("echo leaked", "secret-a", true, gen_before_switch),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.messages().len(), msg_count_b);
    assert_eq!(app.entries().len(), entry_count_b);

    let transitions = [
        (
            "fork",
            AppAction::Fork {
                turn_index: None,
                prefill: None,
            },
        ),
        (
            "fork_session",
            AppAction::ForkSession {
                session_id: "session-b".into(),
                at: ForkPoint::Head,
                title: None,
            },
        ),
        ("archive", AppAction::ArchiveSession),
        ("clear", AppAction::Clear),
        (
            "rewind",
            AppAction::ExecuteRewind {
                turn_index: 0,
                prefill: false,
                mode: RewindMode::ChatOnly,
                conflict_policy: ConflictPolicy::SkipConflicting,
            },
        ),
    ];
    for (label, action) in transitions {
        if label == "rewind" {
            app.replace_transcript_from_messages(vec![Message::user("turn to rewind")]);
        }
        assert_transition_cancels_shells(
            label,
            action,
            &mut terminal,
            &mut app,
            &mut state,
            &mut host,
        )
        .await;
    }
}

#[tokio::test]
async fn daemon_mode_injected_shell_forwards_via_inject_context_and_keeps_local_shell_local() {
    let mut app = test_app();
    app.set_session_id("daemon-s1");
    let injected = Arc::new(Mutex::new(Vec::<String>::new()));
    let persisted = Arc::new(AtomicUsize::new(0));
    let injected_hook = Arc::clone(&injected);
    let persisted_hook = Arc::clone(&persisted);

    let mut host = TestHost::<TestBackend> {
        daemon_mode: true,
        on_inject_daemon_context: Box::new(move |body| {
            injected_hook.lock().expect("lock").push(body);
            Some(Ok(()))
        }),
        persist_turn_messages: Box::new(move |_, _, _| {
            persisted_hook.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        ..Default::default()
    };

    let mut state = LoopState::new((80, 16), &mut app, &host);

    handle_background_event(
        shell_outcome("echo hi", "hi", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    let expected = indoc! {"
        $ echo hi
        (exit 0)
        hi"
    };
    assert_eq!(*injected.lock().expect("lock"), vec![expected.to_owned()]);
    assert_eq!(persisted.load(Ordering::SeqCst), 0);
    assert_eq!(app.messages(), &[Message::user(expected)]);

    // `!!cmd` (`inject == false`) stays local-only and must not call `_session/inject_context`.
    handle_background_event(
        shell_outcome("pwd", "/work", false, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(injected.lock().expect("lock").len(), 1);
    assert_eq!(persisted.load(Ordering::SeqCst), 0);
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::Shell {
            command,
            injected: false,
            ..
        } if command == "pwd"
    )));
}

#[tokio::test]
async fn daemon_mode_injected_shell_sync_error_surfaces_notice_without_pushing_user_message() {
    let mut app = test_app();
    app.set_session_id("daemon-s1");
    let mut host = TestHost::<TestBackend> {
        daemon_mode: true,
        on_inject_daemon_context: Box::new(|_| {
            Some(Err(
                "Session is attached in read-only observer mode.".to_owned()
            ))
        }),
        ..Default::default()
    };
    let mut state = LoopState::new((80, 16), &mut app, &host);

    handle_background_event(
        shell_outcome("echo hi", "hi", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;

    assert!(
        app.messages().is_empty(),
        "failed daemon injection must not push an unpersisted user message"
    );
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::Shell {
            command,
            output,
            injected: false,
            ..
        } if command == "echo hi" && output == "hi"
    )));
    assert!(app.notices().iter().any(|notice| {
        notice.key == "shell.inject"
            && notice.severity == NoticeSeverity::Error
            && notice.message.contains("read-only observer mode")
    }));
}

#[tokio::test]
async fn idle_injected_shell_persists_before_fork_and_clear() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    let mut app = test_app()
        .with_cwd(dir.path().to_str().expect("utf8"))
        .with_session_store(Arc::clone(&store));
    let mut host = store_backed_host(&store, None);
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    let mut state = LoopState::new((80, 16), &mut app, &host);

    handle_background_event(
        shell_outcome("echo seed", "seeded", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert!(state.turn_persistence.has_unsaved_turn());

    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::Fork {
                turn_index: None,
                prefill: None,
            },
        )
        .await
        .expect("fork after idle shell");
    }
    let expected_first = indoc! {"
        $ echo seed
        (exit 0)
        seeded"
    };
    let forked_id = app.session_id().expect("forked session").to_owned();
    let forked_msgs = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&forked_id)
        .expect("load forked msgs");
    assert_eq!(forked_msgs, vec![Message::user(expected_first)]);

    handle_background_event(
        shell_outcome("echo second", "two", true, state.session_generation),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    let expected_second = indoc! {"
        $ echo second
        (exit 0)
        two"
    };
    assert!(
        !state.turn_persistence.has_unsaved_turn(),
        "attached idle injected shell must persist immediately"
    );
    let persisted_immediately = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&forked_id)
        .expect("load msgs immediately after idle shell");
    assert_eq!(
        persisted_immediately,
        vec![
            Message::user(expected_first),
            Message::user(expected_second)
        ]
    );

    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(&mut ctx, AppAction::Clear)
            .await
            .expect("clear after idle shell");
    }
    let persisted_after_clear = store
        .lock()
        .expect("lock store")
        .load_hydrated_active_messages(&forked_id)
        .expect("load msgs after clear");
    assert_eq!(
        persisted_after_clear,
        vec![
            Message::user(expected_first),
            Message::user(expected_second)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn plugin_view_resize_debounces_60ms_and_catches_up_after_apply() {
    let viewports = Arc::new(Mutex::new(Vec::<(u16, u16)>::new()));
    let viewports_cb = Arc::clone(&viewports);
    let mut app = test_app();
    let initial_view = crate::render::plugin_view_types::CachedPluginView::from_value(json!({
        "title": "Stats",
        "tabs": [{ "id": "t", "label": "Tab", "lines": ["row"] }]
    }))
    .expect("valid view");
    app.open_plugin_view(
        "stats".into(),
        "stats".into(),
        initial_view,
        String::new(),
        (80, 24),
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut host = TestHost::<TestBackend> {
        daemon_mode: true,
        on_invoke_daemon_plugin_command: Box::new(move |req, _tx| {
            viewports_cb.lock().expect("lock").push(req.viewport);
            true
        }),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 24), &mut app, &host);

    // Two resizes within 60 ms coalesce into a single deadline for the latest size.
    let t0 = tokio::time::Instant::now();
    _ = handle_terminal_select(
        Some(Ok(Event::Resize(100, 30))),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await
    .expect("first resize");
    assert_eq!(
        state.plugin_view_resize_deadline,
        Some(t0 + Duration::from_millis(60))
    );

    tokio::time::advance(Duration::from_millis(30)).await;
    let t1 = tokio::time::Instant::now();
    _ = handle_terminal_select(
        Some(Ok(Event::Resize(120, 36))),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await
    .expect("second resize");
    let coalesced = t1 + Duration::from_millis(60);
    assert_eq!(state.plugin_view_resize_deadline, Some(coalesced));
    assert!(viewports.lock().expect("lock").is_empty());

    // Driving the timer to the coalesced deadline invokes a single refresh at (120, 36).
    tokio::time::sleep_until(state.plugin_view_resize_deadline.expect("deadline")).await;
    assert_eq!(tokio::time::Instant::now(), coalesced);
    state.plugin_view_resize_deadline = None;
    flush_plugin_view_resize_debounce(
        &mut app,
        &mut host,
        state.terminal_size,
        &state.background_tx,
    );
    assert_eq!(*viewports.lock().expect("lock"), vec![(120, 36)]);

    let Some(FullscreenMode::PluginView(pv)) = app.fullscreen() else {
        panic!("expected open PluginView");
    };
    let gen1 = pv.generation;

    // A pending resize debounce defers post-apply catch-up until that debounce fires.
    _ = handle_terminal_select(
        Some(Ok(Event::Resize(140, 40))),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await
    .expect("third resize while refresh in flight");
    assert!(state.plugin_view_resize_deadline.is_some());
    handle_background_event(
        BackgroundEvent::PluginCommand(Box::new(plugin_view_resize_outcome((120, 36), gen1))),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(
        *viewports.lock().expect("lock"),
        vec![(120, 36)],
        "pending resize debounce must defer immediate post-apply catch-up"
    );

    // Once no debounce is pending, applying a stale-viewport response immediately catches up.
    state.plugin_view_resize_deadline = None;
    handle_background_event(
        BackgroundEvent::PluginCommand(Box::new(plugin_view_resize_outcome((120, 36), gen1))),
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(*viewports.lock().expect("lock"), vec![(120, 36), (140, 40)]);
}

#[tokio::test]
async fn focus_lost_and_resize_cancel_active_mouse_drag() {
    let mut app = test_app();
    _ = app.submit_user_message("selectable transcript line".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("assistant response text".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    draw_synchronized(&mut terminal, &mut app).expect("initial draw");
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 16), &mut app, &host);

    for (label, cancel_event) in [
        ("FocusLost", Event::FocusLost),
        ("Resize", Event::Resize(90, 20)),
    ] {
        _ = handle_terminal_select(
            Some(Ok(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }))),
            &mut terminal,
            &mut app,
            &mut state,
            &mut host,
        )
        .await
        .expect("mouse down");
        _ = handle_terminal_select(
            Some(Ok(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }))),
            &mut terminal,
            &mut app,
            &mut state,
            &mut host,
        )
        .await
        .expect("mouse drag");
        assert!(
            app.is_selecting_text(),
            "{label}: drag must enter selection"
        );

        _ = handle_terminal_select(
            Some(Ok(cancel_event)),
            &mut terminal,
            &mut app,
            &mut state,
            &mut host,
        )
        .await
        .expect("cancel event");
        assert!(
            !app.is_selecting_text(),
            "{label}: must cancel active mouse drag"
        );
    }
}

#[tokio::test]
async fn mouse_move_preserves_idle_compaction_and_activity_state() {
    let mut app = test_app();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("terminal");
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 16), &mut app, &host);

    let earlier = Instant::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or_else(Instant::now);
    app.record_activity(earlier);
    let (_gen, compact_cancel) = state.active_idle_compact.start();

    _ = handle_terminal_select(
        Some(Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }))),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await
    .expect("mouse moved");
    assert!(
        !compact_cancel.is_cancelled() && state.active_idle_compact.is_active(),
        "MouseEventKind::Moved must not cancel active idle compaction"
    );
    assert_eq!(
        app.last_activity_at(),
        earlier,
        "MouseEventKind::Moved must not advance activity timestamp"
    );

    _ = handle_terminal_select(
        Some(Ok(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }))),
        &mut terminal,
        &mut app,
        &mut state,
        &mut host,
    )
    .await
    .expect("mouse click");
    assert!(
        compact_cancel.is_cancelled() && !state.active_idle_compact.is_active(),
        "non-move mouse event must cancel active idle compaction"
    );
    assert_ne!(app.last_activity_at(), earlier);
}

fn line_events(text: &str) -> Vec<io::Result<Event>> {
    text.chars()
        .map(|ch| Ok(Event::Key(key(ch))))
        .chain(std::iter::once(Ok(Event::Key(key(KeyCode::Enter)))))
        .collect()
}

fn send_line(events_tx: &mpsc::UnboundedSender<io::Result<Event>>, text: &str) {
    for ch in text.chars() {
        events_tx.send(Ok(Event::Key(key(ch)))).expect("send char");
    }
    events_tx
        .send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");
}

async fn prompt_block_hook_runner(
    blocked_prompt: &'static str,
    reason: &'static str,
) -> HookRunner {
    let manifest = PluginManifest {
        hooks: vec![PluginHookSubscription {
            event: HookEvent::UserPromptSubmit,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        }],
        ..PluginManifest::new("prompt-guard", "0.1.0")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                let input: HookInput = serde_json::from_value(params).expect("parse HookInput");
                if input.prompt.as_deref() == Some(blocked_prompt) {
                    ScriptedReply::Result(json!({ "block": true, "reason": reason }))
                } else {
                    ScriptedReply::Result(json!({}))
                }
            })
            .connect()
            .await
            .expect("connect prompt-guard plugin"),
    );
    HookRunner::new(Vec::new()).with_plugins(vec![plugin])
}

fn assert_mouse_capture_notice(
    app: &App,
    severity: NoticeSeverity,
    expected_message: &str,
    context: &str,
) {
    let notice = app
        .notices()
        .get(MOUSE_CAPTURE_NOTICE_KEY)
        .unwrap_or_else(|| panic!("{context}: mouse capture notice should be present"));
    assert_eq!(notice.severity, severity, "{context}");
    assert_eq!(
        notice.lifetime,
        NoticeLifetime::Queued {
            duration: DEFAULT_TOAST_DURATION,
        },
        "{context}"
    );
    assert_eq!(notice.message, expected_message, "{context}");
}

async fn assert_transition_cancels_shells(
    label: &str,
    action: AppAction,
    terminal: &mut Terminal<TestBackend>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut TestHost<'_, TestBackend>,
) {
    let prev_gen = state.session_generation;
    let prev_cancel = state.shell_cancel.child_token();
    state.pending_injected_shells.push(pending_shell(
        &format!("echo pending-{label}"),
        "pending",
        prev_gen,
    ));
    {
        let mut ctx = state.context(terminal, app, host);
        _ = handle_app_action(&mut ctx, action)
            .await
            .expect("transition action");
    }
    assert!(prev_cancel.is_cancelled(), "{label} must cancel shells");
    assert!(
        state.pending_injected_shells.is_empty(),
        "{label} must clear pending_injected_shells"
    );
    assert_ne!(
        state.session_generation, prev_gen,
        "{label} must advance session_generation"
    );
}

fn pending_shell(command: &str, output: &str, session_generation: u64) -> ShellCommandOutcome {
    ShellCommandOutcome {
        command: command.into(),
        output: output.into(),
        exit_code: Some(0),
        inject: true,
        session_generation,
    }
}

fn shell_outcome(
    command: &str,
    output: &str,
    inject: bool,
    session_generation: u64,
) -> BackgroundEvent {
    BackgroundEvent::ShellCommand(ShellCommandOutcome {
        command: command.into(),
        output: output.into(),
        exit_code: Some(0),
        inject,
        session_generation,
    })
}

fn store_backed_host(
    store: &Arc<Mutex<SessionStore>>,
    initial_session_id: Option<&str>,
) -> TestHost<'static, TestBackend> {
    let attached_id: Arc<Mutex<Option<String>>> =
        Arc::new(Mutex::new(initial_session_id.map(str::to_owned)));
    let attached_ensure = Arc::clone(&attached_id);
    let attached_persist = Arc::clone(&attached_id);
    let attached_fork = Arc::clone(&attached_id);
    let attached_switch = Arc::clone(&attached_id);
    let attached_detach = Arc::clone(&attached_id);
    let store_ensure = Arc::clone(store);
    let store_persist = Arc::clone(store);
    let store_fork = Arc::clone(store);
    let store_switch = Arc::clone(store);

    TestHost::<TestBackend> {
        ensure_session: Box::new(move |title, model, working_dir| {
            let id = generate_session_id();
            store_ensure
                .lock()
                .expect("lock store")
                .create_session(&id, title, model, working_dir)
                .map_err(|e| e.to_string())?;
            *attached_ensure.lock().expect("lock id") = Some(id.clone());
            Ok(Some(id))
        }),
        persist_turn_messages: Box::new(move |messages, prefix_len, compacted| {
            let id = attached_persist
                .lock()
                .expect("lock id")
                .clone()
                .expect("session must be attached");
            store_persist
                .lock()
                .expect("lock store")
                .append_turn_messages(&id, messages, prefix_len, compacted)
                .map_err(|e| e.to_string())
        }),
        fork_session: Box::new(move |source_id, at, title| {
            let current = source_id
                .map(str::to_owned)
                .or_else(|| attached_fork.lock().expect("lock id").clone())
                .expect("session id for fork");
            fork_from_store(&store_fork, &current, at, title)
        }),
        switch_session: Box::new(move |id| {
            *attached_switch.lock().expect("lock id") = Some(id.to_owned());
            let guard = store_switch.lock().expect("lock store");
            Ok(guard.load_hydrated_active_history(id)?)
        }),
        detach_session: Box::new(move || {
            *attached_detach.lock().expect("lock id") = None;
        }),
        ..TestHost::default()
    }
}

fn plugin_view_resize_outcome(
    viewport: (u16, u16),
    generation: u64,
) -> super::super::PluginCommandOutcome {
    let resized_view_json = json!({
        "title": "Stats",
        "tabs": [{ "id": "t", "label": "Tab", "lines": ["resized"] }]
    });
    let resized_view =
        crate::render::plugin_view_types::CachedPluginView::from_value(resized_view_json.clone())
            .expect("valid resized view");
    super::super::PluginCommandOutcome {
        plugin: "stats".into(),
        command: "stats".into(),
        args: String::new(),
        viewport,
        resize_generation: Some(generation),
        recursion_depth: 0,
        parsed_view: Some(resized_view),
        refreshed_prompt_sections: None,
        result: Ok(ox_core::plugin::PluginCommandOutput {
            content: String::new(),
            description: None,
            mode: ox_core::plugin::PluginCommandOutputMode::Markdown,
            view: Some(resized_view_json),
            manifest: None,
            context_tags: Vec::new(),
        }),
    }
}
