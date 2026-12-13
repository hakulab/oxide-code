use std::io;
use std::sync::{Arc, Mutex};

use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::agent::{AgentEvent, AgentStopReason, CancellationToken};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::session::SessionStore;
use ox_core::test_support::SessionSeed;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::{mpsc, oneshot};

use super::super::run_loop;
use super::{RUN_LOOP_TEST_TIMEOUT, TestHost, fork_from_store};
use crate::app::{App, AppStatus, TranscriptEntry};
use crate::input::overlay::Overlay;
use crate::test_support::{key, test_app, test_app_with_sessions};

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

type ObservedBtw = Arc<Mutex<Option<(Vec<Message>, String)>>>;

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
        }) if title == "btw: quick answer" && body == "Hello world!" && scroll.get() == 0
    ));
    assert_eq!(
        app.handle_key(key('c')),
        Some(crate::app::AppAction::CopyToClipboard(
            "Hello world!".into()
        ))
    );
    assert!(app.has_side_question_overlay());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(crate::app::AppAction::CancelSideQuestion)
    );
    assert!(app.overlay().is_none());
    assert_eq!(app.messages(), []);
}

fn switch_from_store(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> anyhow::Result<Vec<Message>> {
    let guard = store.lock().unwrap();
    Ok(guard.load_hydrated_active_messages(session_id)?)
}

fn app_with_parent_session() -> (App, Arc<Mutex<SessionStore>>) {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("root-1")
        .title("Root task")
        .messages([Message::user("hello"), Message::assistant("world")])]);
    let messages = switch_from_store(&store, "root-1").unwrap();
    app.set_session_id("root-1");
    app.replace_messages(messages);
    (app, store)
}

#[tokio::test]
async fn side_open_back_and_list_navigate_child_branches() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side investigate cache");
    type_command(&ev_tx, "/side back");
    type_command(&ev_tx, "/side");
    type_command(&ev_tx, "/side back");
    type_command(&ev_tx, "/side list");
    _ = ev_tx.send(Ok(Event::Key(key(KeyCode::Enter))));
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    let store_switch = Arc::clone(&store);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            fork_session: Box::new(move |source_id, at, title| {
                fork_from_store(&store_fork, source_id.unwrap_or("root-1"), at, title)
            }),
            switch_session: Box::new(move |sid| switch_from_store(&store_switch, sid)),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    let children = store.lock().unwrap().list_child_sessions("root-1").unwrap();
    assert_eq!(children.len(), 2);
    let titles: Vec<&str> = children.iter().map(|c| c.title.as_str()).collect();
    assert!(titles.contains(&"investigate cache"));
    assert!(titles.contains(&"Side chat"));

    assert_eq!(app.session_id(), Some(children[0].id.as_str()));
    assert_eq!(app.side_return_stack(), [] as [String; 0]);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side back");
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_switch = Arc::clone(&store);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            switch_session: Box::new(move |sid| switch_from_store(&store_switch, sid)),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    assert_eq!(app.session_id(), Some("root-1"));
}

#[tokio::test]
async fn side_open_is_idle_guarded_and_back_reports_missing_parent() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = app_with_parent_session();

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side back");
    type_command(&ev_tx, "/side list");
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_switch = Arc::clone(&store);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            switch_session: Box::new(move |sid| switch_from_store(&store_switch, sid)),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    assert!(app.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::System(msg) if msg == "No parent session to return to."
    )));
    assert!(app.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::System(msg) if msg == "No side chats for this session."
    )));

    app.submit_user_message("busy".into(), Vec::new());
    for ch in "/side nope".chars() {
        app.handle_key(key(ch));
    }
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::System(msg) if msg == "Cannot open a side chat while the agent is busy."
    )));
}

#[tokio::test]
async fn non_side_resume_and_fork_clear_stale_side_return_stack() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("root-1")
            .title("Root task")
            .messages([Message::user("hello"), Message::assistant("world")]),
        SessionSeed::new("other-1")
            .title("Other task")
            .messages([Message::user("other")]),
    ]);
    app.set_session_id("root-1");
    app.replace_messages(switch_from_store(&store, "root-1").unwrap());

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side branch-a");
    type_command(&ev_tx, "/resume other-1");
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    let store_switch = Arc::clone(&store);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            fork_session: Box::new(move |source_id, at, title| {
                fork_from_store(&store_fork, source_id.unwrap_or("root-1"), at, title)
            }),
            switch_session: Box::new(move |sid| switch_from_store(&store_switch, sid)),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    assert_eq!(app.session_id(), Some("other-1"));
    assert_eq!(app.side_return_stack(), [] as [String; 0]);

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    type_command(&ev_tx, "/side branch-b");
    type_command(&ev_tx, "/fork");
    drop(ev_tx);

    let mut events = unbounded_event_stream(ev_rx);
    let mut signals = stream::pending();
    let store_fork = Arc::clone(&store);
    let store_switch = Arc::clone(&store);
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::<TestBackend> {
            fork_session: Box::new(move |source_id, at, title| {
                fork_from_store(&store_fork, source_id.unwrap_or("other-1"), at, title)
            }),
            switch_session: Box::new(move |sid| switch_from_store(&store_switch, sid)),
            ..TestHost::default()
        },
    )
    .await
    .expect("run_loop should succeed");

    assert!(app.session_id().is_some());
    assert_ne!(app.session_id(), Some("other-1"));
    assert_eq!(app.side_return_stack(), [] as [String; 0]);
}
