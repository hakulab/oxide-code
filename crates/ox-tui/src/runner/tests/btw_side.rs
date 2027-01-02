use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::bail;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use futures_util::stream;
use ox_core::agent::{AgentEvent, AgentStopReason, CancellationToken};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::session::{ForkPoint, SessionStore};
use ox_core::subagent::{ModelResolution, SpawnRun};
use ox_core::test_support::{SessionSeed, TEST_MODEL};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::{mpsc, oneshot};

use super::super::{ActiveSideTurn, LoopState, handle_app_action, run_loop};
use super::{RUN_LOOP_TEST_TIMEOUT, TestHost, fork_from_store};
use crate::app::{App, AppAction, AppStatus, TranscriptEntry};
use crate::input::overlay::Overlay;
use crate::test_support::{ctrl, key, test_app, test_app_with_sessions};

type ObservedBtw = Arc<Mutex<Option<(Vec<Message>, String)>>>;
type TurnSlot = (
    mpsc::UnboundedReceiver<AgentEvent>,
    oneshot::Sender<()>,
    oneshot::Sender<()>,
);

struct TurnDriverEnd {
    tx: mpsc::UnboundedSender<AgentEvent>,
    started_rx: oneshot::Receiver<()>,
    eof_rx: oneshot::Receiver<()>,
}

#[tokio::test]
async fn btw_streams_and_cancels_without_mutating_active_turn_or_transcript() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app().with_messages(vec![
        Message::user("prior question"),
        Message::assistant("prior answer"),
    ]);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (main_tx, main_rx) = mpsc::unbounded_channel();
    let (btw_tx, btw_rx) = mpsc::unbounded_channel();
    let (main_started_tx, main_started_rx) = oneshot::channel();
    let (main_eof_tx, main_eof_rx) = oneshot::channel();
    let (btw_started_tx, btw_started_rx) = oneshot::channel();

    let main_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
    let btw_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
    let observed_btw_prompt: ObservedBtw = Arc::new(Mutex::new(None));

    let main_cancel_hook = Arc::clone(&main_cancel);
    let btw_cancel_hook = Arc::clone(&btw_cancel);
    let observed_btw_hook = Arc::clone(&observed_btw_prompt);

    let mut main_rx_slot = Some((main_rx, main_started_tx, main_eof_tx));
    let mut btw_rx_slot = Some((btw_rx, btw_started_tx));

    let driver = spawn_busy_btw_driver(
        ev_tx,
        main_tx,
        btw_tx,
        main_started_rx,
        main_eof_rx,
        btw_started_rx,
    );

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend> {
                start_turn: Box::new(move |_messages, _steering, cancel| {
                    *main_cancel_hook.lock().unwrap() = Some(cancel);
                    let (rx, started, eof) = main_rx_slot.take().expect("single main turn");
                    _ = started.send(());
                    unbounded_agent_stream(rx, Some(eof))
                }),
                start_ephemeral_fork: Box::new(move |history, prompt, cancel| {
                    *observed_btw_hook.lock().unwrap() = Some((history, prompt));
                    *btw_cancel_hook.lock().unwrap() = Some(cancel.clone());
                    let (rx, started) = btw_rx_slot.take().expect("single btw run");
                    _ = started.send(cancel);
                    Ok(unbounded_agent_stream(rx, None))
                }),
                ..TestHost::default()
            },
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    let (btw_history, btw_prompt) = observed_btw_prompt
        .lock()
        .unwrap()
        .take()
        .expect("btw fork should have been invoked");
    assert_eq!(btw_prompt, "what is the port?");
    assert_eq!(btw_history.len(), 3);

    assert!(
        btw_cancel
            .lock()
            .unwrap()
            .as_ref()
            .expect("btw cancel token")
            .is_cancelled(),
        "dismissing /btw overlay must cancel the ephemeral fork"
    );

    assert!(
        !main_cancel
            .lock()
            .unwrap()
            .as_ref()
            .expect("main cancel token")
            .is_cancelled(),
        "dismissing /btw overlay must not cancel the active main turn"
    );

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.overlay().is_none());
    assert_eq!(app.messages().len(), 4);

    assert!(
        !app.entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Assistant(text) if text.contains("8080"))),
        "/btw output must not enter the main transcript"
    );

    assert!(
        app.entries().iter().any(
            |e| matches!(e, TranscriptEntry::Assistant(text) if text == "main working... done.")
        ),
        "main turn must finish cleanly"
    );
}

#[tokio::test]
async fn btw_completed_stream_stays_open_until_dismissed_and_supports_copy() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (btw_tx, btw_rx) = mpsc::unbounded_channel();
    let (btw_eof_tx, btw_eof_rx) = oneshot::channel();
    let mut btw_rx_slot = Some((btw_rx, btw_eof_tx));

    let driver = tokio::spawn(async move {
        type_command(&ev_tx, "/btw quick answer");
        _ = btw_tx.send(AgentEvent::TextDelta("Hello ".into()));
        _ = btw_tx.send(AgentEvent::TextDelta("world!".into()));
        drop(btw_tx);
        _ = btw_eof_rx.await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    });
    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();

    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            start_ephemeral_fork: Box::new(move |_history, _prompt, _cancel| {
                let (rx, eof) = btw_rx_slot.take().expect("single btw run");
                Ok(unbounded_agent_stream(rx, Some(eof)))
            }),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    assert!(matches!(
        app.overlay(),
        Some(Overlay::Info {
            title,
            body,
            streaming: false,
            scroll,
        }) if title == "btw: quick answer" && body == "Hello world!" && scroll.offset() == 0
    ));

    assert_eq!(
        app.handle_key(key('c')),
        Some(AppAction::CopyToClipboard("Hello world!".into()))
    );

    assert!(app.has_side_question_overlay());

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CancelSideQuestion)
    );

    assert!(app.overlay().is_none());
    assert_eq!(app.messages(), []);
}

#[tokio::test]
async fn side_chat_streams_concurrently_while_main_is_busy_and_persists_turns() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (main_drv, main_slot) = turn_channel();
    let (side1_drv, side1_slot) = turn_channel();
    let (side2_drv, side2_slot) = turn_channel();

    let mut main_slot = Some(main_slot);
    let mut side_slots = std::collections::VecDeque::from([side1_slot, side2_slot]);
    let observed_side_histories: Arc<Mutex<Vec<(usize, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let observed_hook = Arc::clone(&observed_side_histories);

    let driver = spawn_concurrent_side_driver(ev_tx, main_drv, side1_drv, side2_drv);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    let store_persist = Arc::clone(&store);
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend> {
                start_turn: Box::new(move |_messages, _steering, _cancel| {
                    let (rx, started, eof) = main_slot.take().expect("single main turn");
                    _ = started.send(());
                    unbounded_agent_stream(rx, Some(eof))
                }),
                fork_session: Box::new(move |source_id, at, title| {
                    fork_from_store(&store_fork, source_id.unwrap_or("root-1"), at, title)
                }),
                start_side_turn: Box::new(move |history, prompt, session_id, _cancel| {
                    observed_hook.lock().unwrap().push((history.len(), prompt));
                    let (rx, started, eof) = side_slots.pop_front().expect("two side turns");
                    _ = started.send(());
                    Ok(ox_core::subagent::SpawnRun {
                        stream: unbounded_agent_stream(rx, Some(eof)),
                        session_id,
                        model: ox_core::test_support::TEST_MODEL.to_owned(),
                        provider: None,
                        pricing: None,
                        resolution: ox_core::subagent::ModelResolution::Inherited,
                    })
                }),
                persist_side_messages: Box::new(move |sid, messages, prefix_len, _compacted| {
                    persist_to_store(&store_persist, sid, messages, prefix_len)
                }),
                ..TestHost::default()
            },
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    assert_eq!(app.session_id(), Some("root-1"));
    assert_eq!(app.status(), &AppStatus::Idle);

    assert_eq!(
        *observed_side_histories.lock().unwrap(),
        vec![
            (2, "how big is the cache?".to_owned()),
            (4, "what eviction policy?".to_owned()),
        ]
    );

    let side = app.side_chat().expect("side chat should remain open");
    assert_eq!(side.title, "cache design");
    assert!(!side.is_streaming());
    assert!(app.is_side_chat_open());
    assert!(
        !app.is_side_chat_focused(),
        "Esc should have unfocused back to main"
    );
    assert_eq!(side.messages.len(), 6);

    assert_eq!(
        side.entries,
        vec![
            TranscriptEntry::System("Forked from main (2 messages)".into()),
            TranscriptEntry::User("how big is the cache?".into()),
            TranscriptEntry::Assistant("64 entries.".into()),
            TranscriptEntry::User("what eviction policy?".into()),
            TranscriptEntry::Assistant("LRU eviction.".into()),
        ]
    );

    let child_id = side.session_id.as_deref().expect("persisted child id");
    let persisted = store
        .lock()
        .unwrap()
        .load_hydrated_active_messages(child_id)
        .unwrap();
    assert_eq!(persisted.len(), 6);
}

#[tokio::test]
async fn side_list_reopens_child_in_pane_using_forked_from_seq_and_close_clears_pane() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let forked = store
        .lock()
        .unwrap()
        .fork_session("root-1", ox_core::session::ForkPoint::Head, Some("audit"))
        .unwrap();
    {
        let guard = store.lock().unwrap();
        guard
            .append_message(&forked.id, &Message::user("side q1"))
            .unwrap();
        guard
            .append_message(&forked.id, &Message::assistant("side a1"))
            .unwrap();
    }

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side list");
    _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend>::default(),
    )
    .await
    .expect("run_loop should succeed");

    assert_eq!(
        app.session_id(),
        Some("root-1"),
        "/side list must load into the side pane without switching main"
    );

    let side = app.side_chat().expect("side chat loaded from /side list");
    assert_eq!(side.session_id.as_deref(), Some(forked.id.as_str()));
    assert_eq!(side.title, "audit");
    assert_eq!(side.messages.len(), 4);

    assert_eq!(
        side.entries,
        vec![
            TranscriptEntry::System("Forked from main (2 messages)".into()),
            TranscriptEntry::User("side q1".into()),
            TranscriptEntry::Assistant("side a1".into()),
        ]
    );

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    _ = ev_tx.send(Ok(Event::Key(alt('s'))));
    type_command(&ev_tx, "/side close");
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend>::default(),
    )
    .await
    .expect("run_loop should succeed");

    assert!(app.side_chat().is_none());

    assert!(
        store
            .lock()
            .unwrap()
            .get_session(&forked.id)
            .unwrap()
            .is_some(),
        "/side close must keep the persisted child session in SQLite"
    );
}

#[tokio::test]
async fn side_chat_falls_back_to_ephemeral_and_ctrl_c_cancels_clears_and_hides() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let mut app = test_app().with_messages(vec![Message::user("ephemeral main")]);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (_side_tx, side_rx) = mpsc::unbounded_channel();
    let (started_tx, started_rx) = oneshot::channel();
    let mut side_slot = Some((side_rx, started_tx));

    let driver = tokio::spawn(async move {
        _ = ev_tx.send(Ok(Event::Key(alt('s'))));
        type_command(&ev_tx, "long question");
        let cancel_tok: CancellationToken = started_rx.await.expect("side turn started");

        _ = ev_tx.send(Ok(Event::Key(ctrl('c'))));
        cancel_tok.cancelled().await;

        _ = ev_tx.send(Ok(Event::Key(key('d'))));
        _ = ev_tx.send(Ok(Event::Key(ctrl('c'))));
        _ = ev_tx.send(Ok(Event::Key(ctrl('c'))));
        tokio::task::yield_now().await;
        drop(ev_tx);
    });

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend> {
                start_side_turn: Box::new(move |_history, _prompt, session_id, cancel| {
                    let (rx, started) = side_slot.take().expect("single side turn");
                    _ = started.send(cancel);
                    Ok(ox_core::subagent::SpawnRun {
                        stream: unbounded_agent_stream(rx, None),
                        session_id,
                        model: ox_core::test_support::TEST_MODEL.to_owned(),
                        provider: None,
                        pricing: None,
                        resolution: ox_core::subagent::ModelResolution::Inherited,
                    })
                }),
                ..TestHost::default()
            },
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    let side = app
        .side_chat()
        .expect("hidden side chat should remain in state");
    assert_eq!(side.session_id, None);
    assert_eq!(side.title, "Side chat");
    assert!(!side.is_streaming());
    assert!(!app.is_side_chat_open());
    assert!(!app.is_side_chat_focused());
    assert_eq!(side.input(), "");

    assert!(
        side.entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "Interrupted."))
    );

    assert_eq!(app.handle_key(alt('s')), None);
    assert!(app.side_chat().is_some());
    assert!(app.is_side_chat_open());
    assert!(app.is_side_chat_focused());

    assert_eq!(app.handle_key(alt('s')), None);
    assert!(app.side_chat().is_some());
    assert!(app.is_side_chat_open());
    assert!(!app.is_side_chat_focused());

    assert_eq!(app.handle_key(alt('s')), None);
    assert!(app.is_side_chat_focused());

    app.unfocus_side_chat();
    for ch in "/side close".chars() {
        app.handle_key(key(ch));
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CloseSideChat { session_id: None })
    );
    assert!(app.side_chat().is_none());
}

#[tokio::test]
async fn side_chat_handles_stream_errors_unexpected_eof_and_persistence_failures() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (t1_err_tx, t1_err_rx) = oneshot::channel();
    let (side2_drv, side2_slot) = turn_channel();
    let (side3_drv, side3_slot) = turn_channel();
    let (side4_drv, side4_slot) = turn_channel();
    let (persist_done_tx, persist_done_rx) = oneshot::channel();

    let mut t1_err_tx = Some(t1_err_tx);
    let mut side_slots = std::collections::VecDeque::from([side2_slot, side3_slot, side4_slot]);
    let mut persist_done_tx = Some(persist_done_tx);
    let mut turn_num = 0usize;

    let driver = spawn_side_error_driver(
        ev_tx,
        t1_err_rx,
        side2_drv,
        side3_drv,
        side4_drv,
        persist_done_rx,
    );

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend> {
                fork_session: Box::new(move |source_id, at, title| {
                    fork_from_store(&store_fork, source_id.unwrap_or("root-1"), at, title)
                }),
                start_side_turn: Box::new(move |_history, _prompt, session_id, _cancel| {
                    turn_num += 1;
                    if turn_num == 1 {
                        if let Some(tx) = t1_err_tx.take() {
                            _ = tx.send(());
                        }
                        return Err("spawn failed".into());
                    }
                    let (rx, started, eof) = side_slots.pop_front().expect("streaming side turn");
                    _ = started.send(());
                    Ok(ox_core::subagent::SpawnRun {
                        stream: unbounded_agent_stream(rx, Some(eof)),
                        session_id,
                        model: ox_core::test_support::TEST_MODEL.to_owned(),
                        provider: None,
                        pricing: None,
                        resolution: ox_core::subagent::ModelResolution::Inherited,
                    })
                }),
                persist_side_messages: Box::new(move |_, _, _, _| {
                    if let Some(tx) = persist_done_tx.take() {
                        _ = tx.send(());
                    }
                    Err("disk full".into())
                }),
                ..TestHost::default()
            },
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    let side = app.side_chat().expect("side chat should be open");
    assert!(
        app.is_side_chat_focused(),
        "/side with no args must refocus existing pane"
    );
    assert!(!side.is_streaming());

    assert!(
        side.entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "error: spawn failed"))
    );

    assert!(
        side.entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System(msg) if msg == "error: provider error"))
    );

    assert!(side.entries.iter().any(|e| matches!(
        e,
        TranscriptEntry::System(msg) if msg == "error: side chat stream ended unexpectedly"
    )));

    assert!(side.entries.iter().any(|e| matches!(
        e,
        TranscriptEntry::System(msg) if msg == "failed to persist side chat: disk full"
    )));
}

#[tokio::test]
async fn failed_side_open_or_load_keeps_active_streaming_side_chat_intact() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (side_tx, side_rx) = mpsc::unbounded_channel();
    let (started_tx, started_rx) = oneshot::channel();
    let (eof_tx, eof_rx) = oneshot::channel();
    let mut side_slot = Some((side_rx, started_tx, eof_tx));
    let (failed_fork_tx, failed_fork_rx) = oneshot::channel();
    let mut failed_fork_tx = Some(failed_fork_tx);
    let fork_attempts = Arc::new(AtomicUsize::new(0));
    let fork_attempts_host = Arc::clone(&fork_attempts);

    let driver = tokio::spawn(async move {
        type_command(&ev_tx, "/side initial");
        type_command(&ev_tx, "still streaming");
        let cancel_tok: CancellationToken = started_rx.await.expect("side turn started");

        _ = side_tx.send(AgentEvent::TextDelta("part 1 ".into()));
        // Unfocus side chat and attempt a failing /side fork while the existing side chat streams.
        _ = ev_tx.send(Ok(Event::Key(alt('s'))));
        type_command(&ev_tx, "/side broken-topic");
        failed_fork_rx
            .await
            .expect("failing /side fork must execute before assertions");
        assert!(
            !cancel_tok.is_cancelled(),
            "failing /side open must not cancel the active side chat turn"
        );

        _ = side_tx.send(AgentEvent::TextDelta("part 2".into()));
        _ = side_tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("hello"),
                Message::assistant("world"),
                Message::user("still streaming"),
                Message::assistant("part 1 part 2"),
            ],
        });
        drop(side_tx);
        _ = eof_rx.await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    });

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(
            &mut terminal,
            &mut app,
            &mut events,
            &mut signals,
            TestHost::<TestBackend> {
                fork_session: Box::new(move |source_id, at, title| {
                    if fork_attempts_host.fetch_add(1, Ordering::SeqCst) == 0 {
                        fork_from_store(&store_fork, source_id.unwrap_or("root-1"), at, title)
                    } else {
                        if let Some(tx) = failed_fork_tx.take() {
                            _ = tx.send(());
                        }
                        bail!("fork failed intentionally")
                    }
                }),
                start_side_turn: Box::new(move |_history, _prompt, session_id, cancel| {
                    let (rx, started, eof) = side_slot.take().expect("single side turn");
                    _ = started.send(cancel);
                    Ok(SpawnRun {
                        stream: unbounded_agent_stream(rx, Some(eof)),
                        session_id,
                        model: TEST_MODEL.to_owned(),
                        provider: None,
                        pricing: None,
                        resolution: ModelResolution::Inherited,
                    })
                }),
                ..TestHost::default()
            },
        ),
    )
    .await
    .expect("run_loop should complete before timeout")
    .expect("run_loop should succeed");
    driver.await.expect("driver should succeed");

    let side = app.side_chat().expect("original side chat remains open");
    assert_eq!(side.title, "initial");
    assert!(!side.is_streaming());
    assert!(
        side.entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Assistant(text) if text == "part 1 part 2")),
        "existing side chat must receive full streamed reply after failed /side open: {:?}",
        side.entries
    );
    assert!(
        app.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::System(msg) if msg.contains("failed to open side chat: fork failed intentionally")
        )),
        "main transcript should report failed /side open"
    );
}

#[tokio::test]
async fn failed_persisted_side_chat_load_keeps_active_side_turn_intact() {
    let (mut app, _store) = app_with_parent_session();
    let cancel_probe = CancellationToken::new();
    let active_side = ActiveSideTurn {
        stream: Some(Box::pin(stream::pending())),
        cancel: Some(cancel_probe.clone()),
        session_id: Some("keep-me".into()),
        prefix_len: 2,
        compacted: false,
    };
    let mut host = TestHost::<TestBackend>::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut state = LoopState::new((80, 12), &mut app, &host);
    state.active_side = active_side;
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::OpenSideChat {
                topic: None,
                session_id: Some("nonexistent-side-id".into()),
            },
        )
        .await
        .expect("handle_app_action");
    }
    assert!(
        !cancel_probe.is_cancelled(),
        "failed persisted side-chat load must not cancel active_side"
    );
    assert_eq!(state.active_side.session_id.as_deref(), Some("keep-me"));
    assert!(state.active_side.stream.is_some());
}

fn spawn_busy_btw_driver(
    ev_tx: mpsc::UnboundedSender<io::Result<Event>>,
    main_tx: mpsc::UnboundedSender<AgentEvent>,
    btw_tx: mpsc::UnboundedSender<AgentEvent>,
    main_started_rx: oneshot::Receiver<()>,
    main_eof_rx: oneshot::Receiver<()>,
    btw_started_rx: oneshot::Receiver<CancellationToken>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        type_command(&ev_tx, "main prompt");
        _ = main_started_rx.await;

        _ = main_tx.send(AgentEvent::TextDelta("main working...".into()));
        type_command(&ev_tx, "/btw what is the port?");
        let btw_token: CancellationToken = btw_started_rx.await.expect("btw should start");

        _ = btw_tx.send(AgentEvent::TextDelta("Port is 8080.".into()));
        tokio::task::yield_now().await;
        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Esc))));
        btw_token.cancelled().await;

        _ = main_tx.send(AgentEvent::TextDelta(" done.".into()));
        _ = main_tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("prior question"),
                Message::assistant("prior answer"),
                Message::user("main prompt"),
                Message::assistant("main working... done."),
            ],
        });
        drop(main_tx);
        _ = main_eof_rx.await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    })
}

fn type_command(tx: &mpsc::UnboundedSender<io::Result<Event>>, cmd: &str) {
    for ch in cmd.chars() {
        _ = tx.send(Ok(Event::Key(key(ch))));
    }
    _ = tx.send(Ok(Event::Key(key(KeyCode::Enter))));
}

fn unbounded_event_stream(
    rx: mpsc::UnboundedReceiver<io::Result<Event>>,
) -> impl futures_util::Stream<Item = io::Result<Event>> + Unpin {
    Box::pin(stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

fn unbounded_agent_stream(
    rx: mpsc::UnboundedReceiver<AgentEvent>,
    on_eof: Option<oneshot::Sender<()>>,
) -> ox_core::agent::AgentEventStream {
    Box::pin(stream::unfold(
        (rx, on_eof),
        |(mut rx, mut on_eof)| async move {
            if let Some(item) = rx.recv().await {
                Some((item, (rx, on_eof)))
            } else {
                if let Some(tx) = on_eof.take() {
                    _ = tx.send(());
                }
                None
            }
        },
    ))
}

fn app_with_parent_session() -> (App, Arc<Mutex<SessionStore>>) {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("root-1")
        .title("Root task")
        .messages([Message::user("hello"), Message::assistant("world")])]);
    let messages = switch_from_store(&store, "root-1").unwrap();
    app.set_session_id("root-1");
    app.replace_transcript_from_messages(messages);
    (app, store)
}

fn switch_from_store(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> anyhow::Result<Vec<Message>> {
    let guard = store.lock().unwrap();
    Ok(guard.load_hydrated_active_messages(session_id)?)
}

fn turn_channel() -> (TurnDriverEnd, TurnSlot) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (started_tx, started_rx) = oneshot::channel();
    let (eof_tx, eof_rx) = oneshot::channel();
    (
        TurnDriverEnd {
            tx,
            started_rx,
            eof_rx,
        },
        (rx, started_tx, eof_tx),
    )
}

fn spawn_concurrent_side_driver(
    ev_tx: mpsc::UnboundedSender<io::Result<Event>>,
    main: TurnDriverEnd,
    side1: TurnDriverEnd,
    side2: TurnDriverEnd,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        type_command(&ev_tx, "main task");
        _ = main.started_rx.await;
        _ = main
            .tx
            .send(AgentEvent::TextDelta("main working...".into()));

        type_command(&ev_tx, "/side cache design");
        type_command(&ev_tx, "how big is the cache?");
        _ = side1.started_rx.await;

        _ = side1.tx.send(AgentEvent::TextDelta("64 entries.".into()));
        _ = side1.tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("hello"),
                Message::assistant("world"),
                Message::user("how big is the cache?"),
                Message::assistant("64 entries."),
            ],
        });
        drop(side1.tx);
        _ = side1.eof_rx.await;

        type_command(&ev_tx, "what eviction policy?");
        _ = side2.started_rx.await;

        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Esc))));
        tokio::task::yield_now().await;

        _ = side2.tx.send(AgentEvent::TextDelta("LRU eviction.".into()));
        _ = side2.tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("hello"),
                Message::assistant("world"),
                Message::user("how big is the cache?"),
                Message::assistant("64 entries."),
                Message::user("what eviction policy?"),
                Message::assistant("LRU eviction."),
            ],
        });
        drop(side2.tx);
        _ = side2.eof_rx.await;

        _ = main.tx.send(AgentEvent::TextDelta(" finished.".into()));
        _ = main.tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("hello"),
                Message::assistant("world"),
                Message::user("main task"),
                Message::assistant("main working... finished."),
            ],
        });
        drop(main.tx);
        _ = main.eof_rx.await;
        tokio::task::yield_now().await;
        drop(ev_tx);
    })
}

fn persist_to_store(
    store: &Arc<Mutex<SessionStore>>,
    session_id: Option<&str>,
    messages: &[Message],
    prefix_len: usize,
) -> Result<(), String> {
    let Some(session_id) = session_id else {
        return Ok(());
    };
    let guard = store.lock().unwrap();
    for msg in messages.iter().skip(prefix_len) {
        guard
            .append_message(session_id, msg)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn alt(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)
}

fn spawn_side_error_driver(
    ev_tx: mpsc::UnboundedSender<io::Result<Event>>,
    t1_err_rx: oneshot::Receiver<()>,
    side2: TurnDriverEnd,
    side3: TurnDriverEnd,
    side4: TurnDriverEnd,
    persist_done_rx: oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        type_command(&ev_tx, "/side error-case");

        type_command(&ev_tx, "turn 1 start err");
        _ = t1_err_rx.await;

        type_command(&ev_tx, "turn 2 stream err");
        _ = side2.started_rx.await;
        _ = side2.tx.send(AgentEvent::Error("provider error".into()));
        drop(side2.tx);
        _ = side2.eof_rx.await;

        type_command(&ev_tx, "turn 3 eof");
        _ = side3.started_rx.await;
        drop(side3.tx);
        _ = side3.eof_rx.await;

        type_command(&ev_tx, "turn 4 persist err");
        _ = side4.started_rx.await;
        _ = side4.tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: vec![
                Message::user("hello"),
                Message::assistant("world"),
                Message::user("turn 4 persist err"),
                Message::assistant("ok"),
            ],
        });
        drop(side4.tx);
        _ = persist_done_rx.await;

        _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Esc))));
        type_command(&ev_tx, "/side");
        tokio::task::yield_now().await;
        drop(ev_tx);
    })
}

#[tokio::test]
async fn replacing_and_clearing_side_chat_closes_previous_session_but_reopening_same_does_not() {
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();
    let parent_id = app.session_id().expect("parent session id").to_owned();
    let child_a = {
        let guard = store.lock().expect("lock store");
        guard
            .fork_session(&parent_id, ForkPoint::Head, None)
            .expect("fork child_a")
    };
    let child_b = {
        let guard = store.lock().expect("lock store");
        guard
            .fork_session(&parent_id, ForkPoint::Head, None)
            .expect("fork child_b")
    };

    let closed = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let closed_hook = Arc::clone(&closed);
    let child_b_for_fork = child_b.clone();
    let mut host = TestHost::<TestBackend> {
        fork_session: Box::new(move |_src, _at, _title| {
            Ok(Some(ox_core::subagent::ForkedSession {
                record: child_b_for_fork.clone(),
                messages: Vec::new(),
            }))
        }),
        close_side_session: Box::new(move |sid| {
            closed_hook.lock().expect("lock closed").push(sid);
        }),
        ..TestHost::default()
    };
    let mut state =
        crate::runner::state::LoopState::new::<TestBackend, _>((120, 30), &mut app, &host);

    let mut ctx = crate::runner::LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut host,
    };

    // Open persisted child_a, then reopen the exact same session -> must NOT close it.
    _ = crate::runner::handle_app_action(
        &mut ctx,
        AppAction::OpenSideChat {
            topic: None,
            session_id: Some(child_a.id.clone()),
        },
    )
    .await
    .expect("open child_a");
    _ = crate::runner::handle_app_action(
        &mut ctx,
        AppAction::OpenSideChat {
            topic: None,
            session_id: Some(child_a.id.clone()),
        },
    )
    .await
    .expect("reopen child_a");
    assert!(closed.lock().expect("lock").is_empty());

    // Replace with a new /side fork -> closes child_a.
    _ = crate::runner::handle_app_action(
        &mut ctx,
        AppAction::OpenSideChat {
            topic: Some("Side B".to_owned()),
            session_id: None,
        },
    )
    .await
    .expect("replace with child_b");
    assert_eq!(
        closed.lock().expect("lock").as_slice(),
        &[Some(child_a.id.clone())]
    );

    // /clear closes child_b.
    _ = crate::runner::handle_app_action(&mut ctx, AppAction::Clear)
        .await
        .expect("clear");
    assert!(ctx.app.side_chat().is_none());
    assert_eq!(
        closed.lock().expect("lock").as_slice(),
        &[Some(child_a.id), Some(child_b.id)]
    );
}
