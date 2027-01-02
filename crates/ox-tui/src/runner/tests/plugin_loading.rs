use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::agent::{
    Agent, AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, SteeringReceiver,
};
use ox_core::client::{StopReason, Usage};
use ox_core::message::{ContentBlock, Message};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    METHOD_SERVICE_RESTART, NoopHostCallback, PluginCapabilities, PluginClient, PluginManifest,
    RpcError, ServiceRestartResult,
};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{AgentTestBuilder, ScriptedPlugin, ScriptedReply, TEST_MODEL};
use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::super::actions::{
    apply_plugin_load_outcome, apply_service_restart_outcome, apply_single_plugin_task_outcome,
    reconcile_session_mode_after_plugin_load, spawn_service_restart, spawn_single_plugin_reload,
};
use super::super::{
    ActiveTurn, BackgroundEvent, PluginLoadOutcome, PluginReloadOutcome, PluginReloader,
    PreparedPluginPayload, PreparedPlugins, ServiceRestartOutcome, ServiceRestartTaskOutcome,
    SinglePluginPayload, SinglePluginReloadOutcome, SinglePluginTaskOutcome, run_loop,
};
use super::{
    RUN_LOOP_TEST_TIMEOUT, SnapshotBackend, TestHost, wait_for_frame, wait_for_frame_containing,
};
use crate::app::{App, PluginLoadKind, TranscriptEntry};
use crate::test_support::{ctrl, key};

#[tokio::test]
async fn startup_renders_loading_spinner_immediately_and_applies_plugins_on_ready() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let alpha = mock_named_plugin("alpha").await;
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_startup_plugin_load(true);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        assert!(!wait_for_prepare(&mut started_rx).await);

        let loading_frame = wait_for_frame_containing(&mut frames_rx, "Loading plugins...").await;
        assert!(loading_frame.contains("Loading plugins..."));

        gate_tx
            .send(Ok(PluginReloadOutcome {
                plugins: vec![Arc::clone(&alpha)],
                failed: Vec::new(),
            }))
            .expect("release prepare gate");

        let ready_frame = wait_for_frame(
            &mut frames_rx,
            |frame| !frame.contains("Loading plugins..."),
            "plugins loaded",
        )
        .await;
        assert!(!ready_frame.contains("Loading plugins..."));

        send_quit(&event_tx);
    };

    let host = TestHost {
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(reloader.apply_count(), 1);
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.plugins()[0].manifest().name, "alpha");
    assert!(app.notices().get("plugins.loading").is_none());
    assert!(
        app.entries().is_empty(),
        "clean startup load should not append transcript noise: {:?}",
        app.entries()
    );
}

#[tokio::test]
async fn submit_while_loading_queues_pending_submit_and_auto_dispatches_on_ready() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let alpha = mock_named_plugin("alpha").await;
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let started_turns = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let started_turns_for_host = Arc::clone(&started_turns);

    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_startup_plugin_load(true);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        assert!(!wait_for_prepare(&mut started_rx).await);
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins...").await;

        send_text(&event_tx, "hello plugins");
        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Enter))));

        let queued_frame =
            wait_for_frame_containing(&mut frames_rx, "Loading plugins (message queued)...").await;
        assert!(queued_frame.contains("Loading plugins (message queued)..."));
        assert!(
            started_turns.lock().expect("lock turns").is_empty(),
            "turn 1 must not start before plugins finish loading"
        );

        gate_tx
            .send(Ok(PluginReloadOutcome {
                plugins: vec![Arc::clone(&alpha)],
                failed: Vec::new(),
            }))
            .expect("release prepare gate");

        let dispatched = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, turn_rx.recv())
            .await
            .expect("queued submit should auto-dispatch")
            .expect("turn payload");
        assert_eq!(dispatched, vec!["hello plugins"]);

        _ = wait_for_frame(
            &mut frames_rx,
            |frame| !frame.contains("Loading plugins") && frame.contains("done"),
            "post-load done response",
        )
        .await;
        send_quit(&event_tx);
    };

    let host = TestHost {
        start_turn: Box::new(
            move |messages: Vec<Message>, _rx: SteeringReceiver, _cancel: CancellationToken| {
                let texts = message_texts(&messages);
                started_turns_for_host
                    .lock()
                    .expect("lock turns")
                    .push(texts.clone());
                _ = turn_tx.send(texts);
                Box::pin(stream::iter([
                    AgentEvent::TextDelta("done".into()),
                    AgentEvent::Done {
                        messages,
                        reason: AgentStopReason::Completed(StopReason::EndTurn),
                        turns: 1,
                    },
                ])) as AgentEventStream
            },
        ),
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(app.plugins().len(), 1);
    assert!(app.pending_submit().is_none());
    assert!(app.notices().get("plugins.loading").is_none());
    assert_eq!(
        *started_turns.lock().expect("lock turns"),
        vec![vec!["hello plugins".to_owned()]]
    );
}

#[tokio::test]
async fn esc_cancels_queued_pending_submit_and_restores_input_without_dispatching() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let alpha = mock_named_plugin("alpha").await;
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let started_turns = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let started_turns_for_host = Arc::clone(&started_turns);

    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_startup_plugin_load(true);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        assert!(!wait_for_prepare(&mut started_rx).await);
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins...").await;

        send_text(&event_tx, "cancel me");
        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins (message queued)...").await;

        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Esc))));
        let cancelled_frame = wait_for_frame(
            &mut frames_rx,
            |frame| {
                frame.contains("Loading plugins...")
                    && !frame.contains("message queued")
                    && frame.contains("cancel me")
            },
            "restored input after Esc",
        )
        .await;
        assert!(cancelled_frame.contains("cancel me"));

        gate_tx
            .send(Ok(PluginReloadOutcome {
                plugins: vec![Arc::clone(&alpha)],
                failed: Vec::new(),
            }))
            .expect("release prepare gate");
        _ = wait_for_frame(
            &mut frames_rx,
            |frame| !frame.contains("Loading plugins..."),
            "plugins loaded after cancel",
        )
        .await;

        _ = event_tx.send(Ok(Event::Key(ctrl('c'))));
        send_quit(&event_tx);
    };

    let host = TestHost {
        start_turn: Box::new(
            move |messages: Vec<Message>, _rx: SteeringReceiver, _cancel: CancellationToken| {
                started_turns_for_host
                    .lock()
                    .expect("lock turns")
                    .push(message_texts(&messages));
                Box::pin(stream::empty()) as AgentEventStream
            },
        ),
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(app.plugins().len(), 1);
    assert!(app.pending_submit().is_none());
    assert!(
        started_turns.lock().expect("lock turns").is_empty(),
        "cancelled queued submit must not dispatch when prepare() finishes"
    );
}

#[tokio::test]
async fn plugin_reload_runs_non_blockingly_rejects_concurrent_reload_and_swaps_plugins() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let alpha = mock_named_plugin("alpha").await;
    let beta = mock_named_plugin("beta").await;
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_plugins(vec![Arc::clone(&alpha)]);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        _ = wait_for_frame(&mut frames_rx, |_| true, "initial frame").await;

        send_text(&event_tx, "/plugin reload");
        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Enter))));

        assert!(wait_for_prepare(&mut started_rx).await);
        _ = wait_for_frame_containing(&mut frames_rx, "Reloading plugins...").await;

        send_text(&event_tx, "still responsive");
        let responsive_frame = wait_for_frame(
            &mut frames_rx,
            |frame| frame.contains("still responsive") && frame.contains("Reloading plugins..."),
            "responsive input while reloading plugins",
        )
        .await;
        assert!(responsive_frame.contains("still responsive"));

        _ = event_tx.send(Ok(Event::Key(ctrl('c'))));
        send_text(&event_tx, "/plugin reload");
        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        _ = wait_for_frame_containing(&mut frames_rx, "Plugin reload is already in progress.")
            .await;
        assert!(
            started_rx.try_recv().is_err(),
            "concurrent /plugin reload must not spawn a second prepare()"
        );

        gate_tx
            .send(Ok(PluginReloadOutcome {
                plugins: vec![Arc::clone(&beta)],
                failed: Vec::new(),
            }))
            .expect("release reload gate");

        _ = wait_for_frame(
            &mut frames_rx,
            |frame| !frame.contains("Reloading plugins...") && frame.contains("Reloaded 1 plugin."),
            "Reloaded 1 plugin.",
        )
        .await;
        send_quit(&event_tx);
    };

    let host = TestHost {
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(reloader.apply_count(), 1);
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.plugins()[0].manifest().name, "beta");
    assert!(app.notices().get("plugins.loading").is_none());
}

#[tokio::test]
async fn prepare_error_clears_loading_notice_surfaces_error_and_dispatches_queued_submit() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<Vec<String>>();

    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_startup_plugin_load(true);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        assert!(!wait_for_prepare(&mut started_rx).await);
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins...").await;

        send_text(&event_tx, "proceed anyway");
        _ = event_tx.send(Ok(Event::Key(key(KeyCode::Enter))));
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins (message queued)...").await;

        gate_tx
            .send(Err(anyhow!("plugin discovery failed")))
            .expect("release prepare gate with error");

        let dispatched = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, turn_rx.recv())
            .await
            .expect("queued submit should dispatch after prepare error")
            .expect("turn payload");
        assert_eq!(dispatched, vec!["proceed anyway"]);

        _ = wait_for_frame(
            &mut frames_rx,
            |frame| {
                !frame.contains("Loading plugins")
                    && frame.contains("failed to load plugins: plugin discovery failed")
                    && frame.contains("reply")
            },
            "plugin load failure and reply",
        )
        .await;
        send_quit(&event_tx);
    };

    let host = TestHost {
        start_turn: Box::new(
            move |messages: Vec<Message>, _rx: SteeringReceiver, _cancel: CancellationToken| {
                _ = turn_tx.send(message_texts(&messages));
                Box::pin(stream::iter([
                    AgentEvent::TextDelta("reply".into()),
                    AgentEvent::Done {
                        messages,
                        reason: AgentStopReason::Completed(StopReason::EndTurn),
                        turns: 1,
                    },
                ])) as AgentEventStream
            },
        ),
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(reloader.apply_count(), 0);
    assert!(app.plugins().is_empty());
    assert!(app.pending_submit().is_none());
    assert!(app.notices().get("plugins.loading").is_none());
}

#[tokio::test]
async fn startup_partial_failure_marks_failed_plugin_unavailable_and_reports_details() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let alpha = mock_named_plugin("alpha").await;
    let (gate_tx, gate_rx) = oneshot::channel();
    let (reloader, mut started_rx) = FakePluginReloader::new(vec![gate_rx]);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(SnapshotBackend::new(100, 24, frames_tx)).expect("terminal");
    let mut app = App::new(TEST_MODEL).with_startup_plugin_load(true);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let reloader_for_apply = Arc::clone(&reloader);

    let driver = async {
        assert!(!wait_for_prepare(&mut started_rx).await);
        _ = wait_for_frame_containing(&mut frames_rx, "Loading plugins...").await;

        gate_tx
            .send(Ok(PluginReloadOutcome {
                plugins: vec![Arc::clone(&alpha)],
                failed: vec![("broken".to_owned(), "spawn failed".to_owned())],
            }))
            .expect("release prepare gate with partial failure");

        _ = wait_for_frame(
            &mut frames_rx,
            |frame| {
                !frame.contains("Loading plugins...")
                    && frame.contains("1 plugin unavailable")
                    && frame.contains("Failed to load 1 plugin (broken: spawn failed)")
            },
            "partial plugin failure notice",
        )
        .await;
        send_quit(&event_tx);
    };

    let host = TestHost {
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_prepared_plugins: Box::new(move |prepared| {
            reloader_for_apply.apply(&mut agent, prepared)
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert_eq!(reloader.apply_count(), 1);
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.plugins()[0].manifest().name, "alpha");
    assert!(app.unavailable_plugins().contains_key("broken"));
    assert!(app.notices().get("plugins.loading").is_none());
    assert!(app.notices().get("plugin.unavailable").is_some());
}

#[tokio::test]
async fn service_restart_rpc_updates_inspector_in_place_and_falls_back_when_unsupported() {
    let mcp_client = connect_restartable_service_plugin().await;

    let legacy_client = connect_service_plugin(
        "legacy",
        false,
        PluginServiceStatus {
            name: "svc".into(),
            state: PluginServiceState::Failed,
            summary: None,
            error: Some("offline".into()),
        },
    )
    .await;
    let legacy_recovered = connect_service_plugin(
        "legacy",
        false,
        PluginServiceStatus {
            name: "svc".into(),
            state: PluginServiceState::Ready,
            summary: Some("reconnected".into()),
            error: None,
        },
    )
    .await;

    let reloader = Arc::new(FallbackReloader {
        replacement: Arc::clone(&legacy_recovered),
        prepare_one_calls: AtomicUsize::new(0),
    });
    let reloader_for_apply = Arc::clone(&reloader);
    let service_restart_applied = Arc::new(AtomicUsize::new(0));
    let service_restart_applied_hook = Arc::clone(&service_restart_applied);

    let dir = tempfile::TempDir::new().expect("tempdir");
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let mut terminal =
        Terminal::new(SnapshotBackend::new(90, 24, frames_tx)).expect("test terminal");
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = App::new(TEST_MODEL).with_plugins(vec![mcp_client, legacy_client]);
    app.open_plugin_status_overlay();

    let driver = drive_service_restart_inspector(&event_tx, &mut frames_rx);

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    let host = TestHost {
        plugin_reloader: Some(Arc::clone(&reloader) as Arc<dyn PluginReloader>),
        on_apply_single_plugin: Box::new(move |name, prepared| {
            reloader_for_apply.apply_one(&mut agent, name, prepared)
        }),
        on_apply_service_restart: Box::new(move |plugin, _| {
            assert_eq!(plugin, "bridge");
            service_restart_applied_hook.fetch_add(1, Ordering::SeqCst);
        }),
        ..TestHost::default()
    };
    let mut events = stream::poll_fn(move |cx| event_rx.poll_recv(cx));
    let mut signals = stream::pending();

    let (loop_res, ()) = tokio::join!(
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        driver
    );
    loop_res.expect("run_loop should exit cleanly");

    assert!(app.overlay().is_none());
    assert_eq!(service_restart_applied.load(Ordering::SeqCst), 1);
    assert_eq!(reloader.prepare_one_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_single_plugin_preparation_preserves_live_plugin_state() {
    let client = mock_named_plugin("alpha").await;
    let mut app = App::new(TEST_MODEL).with_plugins(vec![Arc::clone(&client)]);
    let mut host = TestHost::<TestBackend>::default();

    for unavailable in [false, true] {
        if unavailable {
            app.mark_plugin_unavailable_with_reason("alpha", "plugin crashed");
        }
        app.begin_single_plugin_reload("alpha".to_owned());
        apply_single_plugin_task_outcome(
            &mut app,
            SinglePluginTaskOutcome {
                target: "alpha".to_owned(),
                payload: SinglePluginPayload::Prepared(Err(anyhow!("prepare_one failed"))),
            },
            &mut host,
        );

        assert!(!app.is_reloading_plugin("alpha"));
        assert!(Arc::ptr_eq(&app.plugins()[0], &client));
        assert_eq!(app.unavailable_plugins().contains_key("alpha"), unavailable);
        assert_eq!(
            app.unavailable_plugin_reason("alpha"),
            unavailable.then_some("plugin crashed")
        );
        assert!(
            matches!(app.entries().last(), Some(TranscriptEntry::System(msg)) if msg.contains("prepare_one failed"))
        );
    }
}

#[tokio::test]
async fn failed_single_plugin_in_place_reload_syncs_context_and_reconciles_auto_mode() {
    let mut manifest = PluginManifest::new("guard", "0.1.0");
    manifest.capabilities.permission_classifier = true;
    let guard = Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect guard"),
    );
    let mut app = App::new(TEST_MODEL)
        .with_plugins(vec![Arc::clone(&guard)])
        .with_session_mode(SessionMode::Auto);
    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_hook = Arc::clone(&sync_calls);
    let mode_changes = Arc::new(Mutex::new(Vec::new()));
    let mode_changes_hook = Arc::clone(&mode_changes);
    let mut host = TestHost::<TestBackend> {
        on_sync_context_metadata: Box::new(move |_| {
            sync_calls_hook.fetch_add(1, Ordering::SeqCst);
        }),
        on_set_session_mode: Box::new(move |mode| {
            mode_changes_hook.lock().expect("lock").push(mode);
        }),
        ..TestHost::default()
    };

    app.begin_single_plugin_reload("guard".to_owned());
    apply_single_plugin_task_outcome(
        &mut app,
        SinglePluginTaskOutcome {
            target: "guard".to_owned(),
            payload: SinglePluginPayload::InPlace(Err("restart crashed".to_owned())),
        },
        &mut host,
    );

    assert!(!app.is_reloading_plugin("guard"));
    assert!(app.unavailable_plugins().contains_key("guard"));
    assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        app.session_mode(),
        SessionMode::Manual,
        "failing the sole permission classifier in place must fall back from Auto to Manual"
    );
    assert_eq!(
        *mode_changes.lock().expect("lock"),
        vec![SessionMode::Manual]
    );
}

#[tokio::test]
async fn single_reload_and_service_restart_guards_fallback_and_errors() {
    let alpha = mock_named_plugin("alpha").await;
    let beta = mock_named_plugin("beta").await;
    let rpc_err_plugin = Arc::new(
        ScriptedPlugin::new(service_manifest(
            "bridge",
            true,
            PluginServiceStatus {
                name: "gh".into(),
                state: PluginServiceState::Failed,
                summary: None,
                error: Some("down".into()),
            },
        ))
        .on_request(METHOD_SERVICE_RESTART, |_| {
            ScriptedReply::Error(RpcError::method_not_found(METHOD_SERVICE_RESTART))
        })
        .connect()
        .await
        .expect("connect bridge"),
    );

    let mut app = App::new(TEST_MODEL).with_plugins(vec![
        Arc::clone(&alpha),
        Arc::clone(&beta),
        Arc::clone(&rpc_err_plugin),
    ]);
    let mut host = TestHost::<TestBackend>::default();
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

    spawn_single_plugin_reload(&mut app, &host, &bg_tx, "missing".into());
    assert!(bg_rx.try_recv().is_err());

    spawn_single_plugin_reload(&mut app, &host, &bg_tx, "alpha".into());
    assert!(app.is_reloading_plugin("alpha"));
    spawn_single_plugin_reload(&mut app, &host, &bg_tx, "alpha".into());
    let BackgroundEvent::SinglePluginTask(outcome) =
        tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, bg_rx.recv())
            .await
            .expect("in-place reload completes")
            .expect("outcome")
    else {
        panic!("expected BackgroundEvent::SinglePluginTask");
    };
    apply_single_plugin_task_outcome(&mut app, outcome, &mut host);
    assert!(!app.is_reloading_plugin("alpha"));
    assert!(app.unavailable_plugins().contains_key("alpha"));

    spawn_service_restart(&mut app, &host, &bg_tx, "bridge".into(), "gh".into());
    assert!(app.has_restarting_service_for_plugin("bridge"));
    spawn_single_plugin_reload(&mut app, &host, &bg_tx, "bridge".into());
    let BackgroundEvent::ServiceRestart(svc_outcome) =
        tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, bg_rx.recv())
            .await
            .expect("service restart completes")
            .expect("svc outcome")
    else {
        panic!("expected BackgroundEvent::ServiceRestart");
    };
    assert!(matches!(
        svc_outcome.outcome,
        ServiceRestartOutcome::FallbackToPluginReload
    ));
    apply_service_restart_outcome(&mut app, svc_outcome, &mut host, &bg_tx);
    assert!(!app.has_restarting_service_for_plugin("bridge"));
    assert!(app.is_reloading_plugin("bridge"));

    app.begin_service_restart("bridge".into(), "gh".into());
    apply_service_restart_outcome(
        &mut app,
        ServiceRestartTaskOutcome {
            plugin: "bridge".into(),
            service: "gh".into(),
            outcome: ServiceRestartOutcome::Completed(Err("boom".into())),
        },
        &mut host,
        &bg_tx,
    );
    assert!(!app.has_restarting_service_for_plugin("bridge"));

    let mut full_host = TestHost::<TestBackend> {
        on_apply_single_plugin: Box::new(move |_, _| {
            SinglePluginReloadOutcome::Full(PluginReloadOutcome {
                plugins: vec![Arc::clone(&beta)],
                failed: Vec::new(),
            })
        }),
        ..TestHost::default()
    };
    apply_single_plugin_task_outcome(
        &mut app,
        SinglePluginTaskOutcome {
            target: "beta".into(),
            payload: SinglePluginPayload::Prepared(Ok(PreparedPlugins::new(()))),
        },
        &mut full_host,
    );
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.plugins()[0].manifest().name, "beta");
}

#[test]
fn reconcile_session_mode_after_plugin_load_handles_startup_user_override_and_reload_downgrade() {
    let make_host = |recorded: Arc<Mutex<Vec<SessionMode>>>| TestHost::<TestBackend> {
        on_set_session_mode: Box::new(move |mode| {
            recorded.lock().expect("lock recorded").push(mode);
        }),
        ..TestHost::default()
    };

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut host = make_host(Arc::clone(&recorded));
    let mut app = App::new(TEST_MODEL).with_permission_classifier(true);
    assert_eq!(app.session_mode(), SessionMode::Manual);
    reconcile_session_mode_after_plugin_load(&mut app, &mut host, PluginLoadKind::Startup);
    assert_eq!(app.session_mode(), SessionMode::Auto);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Auto]
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut host = make_host(Arc::clone(&recorded));
    let mut app = App::new(TEST_MODEL)
        .with_permission_classifier(true)
        .with_pending_auto_mode();
    app.set_input("/mode manual".into());
    _ = app.handle_key(key(KeyCode::Enter));
    assert!(app.user_selected_session_mode());
    reconcile_session_mode_after_plugin_load(&mut app, &mut host, PluginLoadKind::Startup);
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        Vec::<SessionMode>::new()
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut host = make_host(Arc::clone(&recorded));
    let mut app = App::new(TEST_MODEL)
        .with_permission_classifier(false)
        .with_session_mode(SessionMode::Auto);
    reconcile_session_mode_after_plugin_load(&mut app, &mut host, PluginLoadKind::Reload);
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Manual]
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut host = make_host(Arc::clone(&recorded));
    let mut app = App::new(TEST_MODEL)
        .with_permission_classifier(false)
        .with_pending_auto_mode();
    reconcile_session_mode_after_plugin_load(&mut app, &mut host, PluginLoadKind::Startup);
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        Vec::<SessionMode>::new()
    );
    assert!(
        app.notices().iter().any(|notice| notice
            .message
            .contains("Auto mode requires a permission classifier")),
        "expected warning notice when requested Auto mode has no classifier after startup load"
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut host = make_host(Arc::clone(&recorded));
    let mut app = App::new(TEST_MODEL)
        .with_permission_classifier(true)
        .with_pending_auto_mode();
    reconcile_session_mode_after_plugin_load(&mut app, &mut host, PluginLoadKind::Startup);
    assert_eq!(app.session_mode(), SessionMode::Auto);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Auto]
    );
}

#[test]
fn plugin_lifecycle_unavailable_and_restarted_resync_classifier_and_mode_picker() {
    let classifier_active = Arc::new(AtomicBool::new(false));
    let classifier_flag = Arc::clone(&classifier_active);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_modes = Arc::clone(&recorded);
    let mut host = TestHost::<TestBackend> {
        has_permission_classifier: Box::new(move || classifier_flag.load(Ordering::SeqCst)),
        on_set_session_mode: Box::new(move |mode| {
            recorded_modes.lock().expect("lock recorded").push(mode);
        }),
        ..TestHost::default()
    };

    let mut app = App::new(TEST_MODEL)
        .with_permission_classifier(true)
        .with_session_mode(SessionMode::Auto);

    super::super::handle_plugin_lifecycle_event(
        ox_core::plugin::PluginLifecycleEvent::Unavailable {
            plugin: "ox-plugin-guard".to_owned(),
            reason: "process exited unexpectedly".to_owned(),
        },
        &mut app,
        &mut host,
    );
    assert!(!app.has_permission_classifier());
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Manual]
    );
    app.open_mode_picker();
    let Some(crate::input::overlay::Overlay::Select { details, .. }) = app.overlay() else {
        panic!("expected mode picker overlay");
    };
    assert_eq!(
        details,
        &[
            "Auto unavailable: ox-plugin-guard failed (process exited unexpectedly). Run /plugin reload or /doctor.",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );

    classifier_active.store(true, Ordering::SeqCst);
    super::super::handle_plugin_lifecycle_event(
        ox_core::plugin::PluginLifecycleEvent::Restarted {
            plugin: "ox-plugin-guard".to_owned(),
        },
        &mut app,
        &mut host,
    );
    assert!(app.has_permission_classifier());
}

#[tokio::test]
async fn single_plugin_reload_downgrades_auto_mode_when_classifier_is_removed() {
    let guard = mock_named_plugin("guard").await;

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_prepared = Arc::clone(&recorded);
    let mut host = TestHost::<TestBackend> {
        on_apply_single_plugin: Box::new(|_, _| SinglePluginReloadOutcome::Single {
            client: None,
            error: None,
        }),
        on_set_session_mode: Box::new(move |mode| {
            recorded_prepared.lock().expect("lock recorded").push(mode);
        }),
        ..TestHost::default()
    };
    let mut app = App::new(TEST_MODEL)
        .with_plugins(vec![Arc::clone(&guard)])
        .with_permission_classifier(false)
        .with_session_mode(SessionMode::Auto);

    apply_single_plugin_task_outcome(
        &mut app,
        SinglePluginTaskOutcome {
            target: "guard".to_owned(),
            payload: SinglePluginPayload::Prepared(Ok(PreparedPlugins::new(()))),
        },
        &mut host,
    );

    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Manual]
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_in_place = Arc::clone(&recorded);
    let mut host = TestHost::<TestBackend> {
        on_set_session_mode: Box::new(move |mode| {
            recorded_in_place.lock().expect("lock recorded").push(mode);
        }),
        ..TestHost::default()
    };
    let mut app = App::new(TEST_MODEL)
        .with_plugins(vec![Arc::clone(&guard)])
        .with_permission_classifier(false)
        .with_session_mode(SessionMode::Auto);

    apply_single_plugin_task_outcome(
        &mut app,
        SinglePluginTaskOutcome {
            target: "guard".to_owned(),
            payload: SinglePluginPayload::InPlace(Ok(guard)),
        },
        &mut host,
    );

    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![SessionMode::Manual]
    );
}

#[tokio::test]
async fn service_restart_refreshes_dynamic_prompt_sections() {
    let mut manifest = service_manifest(
        "bridge",
        true,
        PluginServiceStatus {
            name: "gh".into(),
            state: PluginServiceState::Failed,
            summary: None,
            error: Some("down".into()),
        },
    );
    manifest.capabilities.dynamic_prompt_sections = true;
    let ready_service = PluginServiceStatus {
        name: "gh".into(),
        state: PluginServiceState::Ready,
        summary: Some("ok".into()),
        error: None,
    };
    let mut restarted_manifest = service_manifest("bridge", true, ready_service.clone());
    restarted_manifest.capabilities.dynamic_prompt_sections = true;
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request(METHOD_SERVICE_RESTART, move |_| {
                ScriptedReply::Result(
                    serde_json::to_value(ServiceRestartResult {
                        service: ready_service.clone(),
                        manifest: Some(restarted_manifest.clone()),
                    })
                    .expect("serialize ServiceRestartResult"),
                )
            })
            .on_request("prompt/sections", |_| {
                ScriptedReply::Result(serde_json::json!({
                    "sections": [{
                        "name": "mcp-gh",
                        "content": "Refreshed MCP prompt after restart",
                    }]
                }))
            })
            .connect()
            .await
            .expect("connect bridge"),
    );

    let captured = Arc::new(Mutex::new(None));
    let captured_cb = Arc::clone(&captured);
    let mut app = App::new(TEST_MODEL)
        .with_cwd("/tmp")
        .with_workspace_trust(true)
        .with_plugins(vec![Arc::clone(&client)]);
    let mut host = TestHost::<TestBackend> {
        on_apply_service_restart: Box::new(move |plugin, sections| {
            assert_eq!(plugin, "bridge");
            *captured_cb.lock().expect("lock captured") = sections;
        }),
        ..TestHost::default()
    };
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

    spawn_service_restart(&mut app, &host, &bg_tx, "bridge".into(), "gh".into());
    let BackgroundEvent::ServiceRestart(svc_outcome) =
        tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, bg_rx.recv())
            .await
            .expect("service restart completes")
            .expect("svc outcome")
    else {
        panic!("expected BackgroundEvent::ServiceRestart");
    };
    apply_service_restart_outcome(&mut app, svc_outcome, &mut host, &bg_tx);

    let sections = captured
        .lock()
        .expect("lock captured")
        .clone()
        .expect("refreshed dynamic prompt sections must be forwarded");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].content, "Refreshed MCP prompt after restart");
}

async fn wait_for_prepare(started_rx: &mut mpsc::UnboundedReceiver<bool>) -> bool {
    tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, started_rx.recv())
        .await
        .expect("prepare should start")
        .expect("prepare started signal")
}

struct FakePluginReloader {
    started_tx: mpsc::UnboundedSender<bool>,
    gates: Mutex<VecDeque<oneshot::Receiver<Result<PluginReloadOutcome>>>>,
    apply_count: AtomicUsize,
}

impl FakePluginReloader {
    fn new(
        gates: Vec<oneshot::Receiver<Result<PluginReloadOutcome>>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<bool>) {
        let (started_tx, started_rx) = mpsc::unbounded_channel();
        let reloader = Arc::new(Self {
            started_tx,
            gates: Mutex::new(gates.into()),
            apply_count: AtomicUsize::new(0),
        });
        (reloader, started_rx)
    }

    fn apply_count(&self) -> usize {
        self.apply_count.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PluginReloader for FakePluginReloader {
    async fn prepare(&self, reload_config: bool) -> Result<PreparedPlugins> {
        _ = self.started_tx.send(reload_config);
        let rx = self
            .gates
            .lock()
            .expect("lock gates")
            .pop_front()
            .expect("unexpected prepare() call");
        let outcome = rx.await.expect("gate sender dropped")?;
        Ok(PreparedPlugins::new(outcome))
    }

    fn apply(&self, _agent: &mut Agent, prepared: PreparedPlugins) -> PluginReloadOutcome {
        self.apply_count.fetch_add(1, Ordering::SeqCst);
        prepared
            .downcast::<PluginReloadOutcome>()
            .expect("FakePluginReloader payload")
    }
}

async fn mock_named_plugin(name: &str) -> Arc<PluginClient> {
    let manifest = PluginManifest::new(name, "0.1.0");
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (server_read, mut server_write) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
                line.clear();
                continue;
            };
            let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let result = match method {
                "initialize" => serde_json::to_value(&manifest).expect("serialize manifest"),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
            let mut encoded = serde_json::to_string(&resp).expect("encode response");
            encoded.push('\n');
            if server_write.write_all(encoded.as_bytes()).await.is_err() {
                break;
            }
            _ = server_write.flush().await;
            line.clear();
        }
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    Arc::new(
        PluginClient::from_io(
            client_read,
            client_write,
            serde_json::Value::Null,
            Duration::from_secs(2),
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("initialize mock plugin"),
    )
}

fn send_text(tx: &mpsc::UnboundedSender<io::Result<Event>>, text: &str) {
    for ch in text.chars() {
        _ = tx.send(Ok(Event::Key(key(ch))));
    }
}

fn send_quit(tx: &mpsc::UnboundedSender<io::Result<Event>>) {
    _ = tx.send(Ok(Event::Key(ctrl('c'))));
    _ = tx.send(Ok(Event::Key(ctrl('c'))));
}

fn message_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|msg| {
            msg.content.iter().find_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .collect()
}

struct FallbackReloader {
    replacement: Arc<PluginClient>,
    prepare_one_calls: AtomicUsize,
}

#[async_trait]
impl PluginReloader for FallbackReloader {
    async fn prepare(&self, _reload_config: bool) -> Result<PreparedPlugins> {
        Ok(PreparedPlugins::new(()))
    }

    fn apply(&self, _agent: &mut Agent, _prepared: PreparedPlugins) -> PluginReloadOutcome {
        PluginReloadOutcome::default()
    }

    async fn prepare_one(&self, name: &str) -> Result<PreparedPlugins> {
        assert_eq!(name, "legacy");
        self.prepare_one_calls.fetch_add(1, Ordering::SeqCst);
        Ok(PreparedPlugins::new(Arc::clone(&self.replacement)))
    }

    fn apply_one(
        &self,
        _agent: &mut Agent,
        _name: &str,
        prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        let client = prepared
            .downcast::<Arc<PluginClient>>()
            .expect("downcast replacement");
        SinglePluginReloadOutcome::Single {
            client: Some(client),
            error: None,
        }
    }
}

async fn connect_restartable_service_plugin() -> Arc<PluginClient> {
    let manifest = service_manifest(
        "bridge",
        true,
        PluginServiceStatus {
            name: "github".into(),
            state: PluginServiceState::Failed,
            summary: None,
            error: Some("auth expired".into()),
        },
    );
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request(METHOD_SERVICE_RESTART, |_| {
                ScriptedReply::Result(
                    serde_json::to_value(ServiceRestartResult {
                        service: PluginServiceStatus {
                            name: "github".into(),
                            state: PluginServiceState::Ready,
                            summary: Some("3 tools".into()),
                            error: None,
                        },
                        manifest: None,
                    })
                    .unwrap(),
                )
            })
            .connect()
            .await
            .expect("connect mcp_client"),
    )
}

async fn connect_service_plugin(
    name: &str,
    service_restart: bool,
    service: PluginServiceStatus,
) -> Arc<PluginClient> {
    Arc::new(
        ScriptedPlugin::new(service_manifest(name, service_restart, service))
            .connect()
            .await
            .expect("connect scripted plugin"),
    )
}

async fn drive_service_restart_inspector(
    event_tx: &mpsc::UnboundedSender<io::Result<Event>>,
    frames_rx: &mut mpsc::UnboundedReceiver<String>,
) {
    let send_key_event = |code: KeyCode| {
        _ = event_tx.send(Ok(Event::Key(key(code))));
    };

    _ = wait_for_frame(
        frames_rx,
        |frame| {
            frame.contains("Plugins") && frame.contains("github") && frame.contains("auth expired")
        },
        "initial plugin inspector with auth expired",
    )
    .await;

    send_key_event(KeyCode::Down);
    send_key_event(KeyCode::Char('r'));
    _ = wait_for_frame(
        frames_rx,
        |frame| frame.contains("github") && frame.contains("3 tools"),
        "github service restarted with 3 tools",
    )
    .await;

    send_key_event(KeyCode::Down);
    send_key_event(KeyCode::Down);
    send_key_event(KeyCode::Char('r'));
    let final_frame = wait_for_frame(
        frames_rx,
        |frame| frame.contains("Plugins") && frame.contains("svc") && frame.contains("reconnected"),
        "legacy service reconnected",
    )
    .await;
    assert!(final_frame.contains("Plugins"));

    send_key_event(KeyCode::Char('q'));
    _ = wait_for_frame(
        frames_rx,
        |frame| !frame.contains("R reload all"),
        "plugin inspector closed",
    )
    .await;
    send_quit(event_tx);
}

fn service_manifest(
    name: &str,
    service_restart: bool,
    service: PluginServiceStatus,
) -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities {
            service_restart,
            ..PluginCapabilities::default()
        },
        services: vec![service],
        ..PluginManifest::new(name, "0.1.0")
    }
}

#[tokio::test]
async fn apply_plugin_load_outcome_dispatches_queued_root_prompt_while_busy_subagent_focused() {
    let mut app = App::new(TEST_MODEL);
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-1".into(),
        description: "audit".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: Usage::default(),
        lifecycle: SpawnLifecycle::Persistent,
        state: TeammateState::Running,
        turns: 1,
        session_id: Some("sub-1".into()),
    }));
    app.begin_plugin_load(PluginLoadKind::Startup);
    app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "queued for root".into(),
            citations: Vec::new(),
        }],
        Vec::new(),
        None,
    );
    assert!(app.focus_subagent("worker-1"));
    assert!(app.is_busy());
    assert!(!app.root_is_busy());

    let started = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let started_cb = Arc::clone(&started);
    let mut host = TestHost::<TestBackend> {
        start_turn: Box::new(move |messages, _steering, _cancel| {
            started_cb.lock().expect("lock").push(messages);
            Box::pin(stream::pending())
        }),
        ..TestHost::default()
    };
    let mut active_turn = ActiveTurn::default();
    let outcome = PluginLoadOutcome {
        kind: PluginLoadKind::Startup,
        payload: PreparedPluginPayload::InPlace(PluginReloadOutcome {
            plugins: Vec::new(),
            failed: Vec::new(),
        }),
    };

    apply_plugin_load_outcome(&mut app, outcome, &mut active_turn, &mut host).await;

    let recorded = started.lock().expect("lock");
    assert_eq!(recorded.len(), 1, "queued root prompt must dispatch");
    assert_eq!(recorded[0], vec![Message::user("queued for root")]);
    assert!(active_turn.stream.is_some());
    assert!(app.root_is_busy());
}
