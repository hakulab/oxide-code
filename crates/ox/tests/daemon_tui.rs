//! Offline integration tests exercising `ox-tui`'s `DaemonRunnerHost` against a real
//! `ox-daemon::DaemonServer` on a `tempdir` Unix socket with `ScriptedWire` and `TestBackend`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ox_acp::{
    AcpSession, AcpSessionRequest, DetachedPermissionPolicy, SessionFactory, SessionHost,
    SessionHostConfig,
};
use ox_core::agent::CancellationToken;
use ox_core::message::ToolSpec;
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, TEST_MODEL, text_turn, tool_call_turn,
};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ox_daemon::{
    DaemonAttachMode, DaemonClient, DaemonServer, DaemonServerConfig, wait_for_daemon_connect,
};
use ox_tui::{App, DaemonSessionStartup, DaemonTuiOptions, run_tui_daemon_with_test_backend};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

struct GatedTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for GatedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gated_tool".to_owned(),
            description: "blocks until released".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::ok("gated-done"))
    }
}

struct DangerTool {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for DangerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "danger_tool".to_owned(),
            description: "mutating tool requiring permission".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.executions.fetch_add(1, Ordering::AcqRel);
        Ok(ToolOutput::ok("danger-ok"))
    }
}

struct TestSessionFactory {
    workdir: PathBuf,
    builder: Arc<dyn Fn(AcpSessionRequest, PathBuf) -> Result<AcpSession> + Send + Sync>,
}

#[async_trait]
impl SessionFactory for TestSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        (self.builder)(req, self.workdir.clone())
    }
}

fn spawn_test_daemon(
    dir: &TempDir,
    store: Option<Arc<Mutex<SessionStore>>>,
    builder: impl Fn(AcpSessionRequest, PathBuf) -> Result<AcpSession> + Send + Sync + 'static,
) -> (
    PathBuf,
    CancellationToken,
    tokio::task::JoinHandle<Result<()>>,
) {
    let socket_path = dir.path().join("daemon.sock");
    let mut host_cfg = SessionHostConfig::daemon(1024 * 1024);
    host_cfg.session_store = store;
    host_cfg.detached_permission_policy =
        DetachedPermissionPolicy::ParkWithTimeout(Some(Duration::from_secs(30)));

    let factory = Arc::new(TestSessionFactory {
        workdir: dir.path().to_path_buf(),
        builder: Arc::new(builder),
    });
    let host = SessionHost::new(host_cfg, factory);
    let shutdown = CancellationToken::new();
    let server = DaemonServer::new(
        DaemonServerConfig {
            socket_path: socket_path.clone(),
            auto_started: false,
            idle_timeout: None,
            shutdown: shutdown.clone(),
        },
        host,
    );
    let join = tokio::spawn(server.run());
    (socket_path, shutdown, join)
}

fn send_text_and_enter(tx: &mpsc::UnboundedSender<Event>, text: &str) {
    for ch in text.chars() {
        _ = tx.send(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    _ = tx.send(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
}

#[tokio::test]
async fn daemon_tui_submit_detach_completes_in_daemon_and_reattach_replays() {
    let local = tokio::task::LocalSet::new();
    Box::pin(
        local.run_until(daemon_tui_submit_detach_completes_in_daemon_and_reattach_replays_inner()),
    )
    .await;
}

async fn daemon_tui_submit_detach_completes_in_daemon_and_reattach_replays_inner() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(SessionStore::open(&db_path).expect("open db")));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);
    let release_clone = Arc::clone(&release);
    let store_clone = Arc::clone(&store);

    let (socket_path, shutdown, server_join) =
        spawn_test_daemon(&dir, Some(Arc::clone(&store)), move |req, workdir| {
            let wire = Arc::new(ScriptedWire::new(vec![
                tool_call_turn("call_1", "gated_tool", json!({})),
                text_turn("turn finished while detached"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(GatedTool {
                started: Arc::clone(&started_clone),
                release: Arc::clone(&release_clone),
            }));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build()
                .with_session(Arc::clone(&store_clone), req.session_id);
            Ok(AcpSession::new(agent))
        });

    let client = wait_for_daemon_connect(&socket_path, Duration::from_secs(3))
        .await
        .expect("connect");

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    let mut app = App::new(TEST_MODEL);
    let options = DaemonTuiOptions {
        cwd: dir.path().to_path_buf(),
        startup: DaemonSessionStartup::New,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
    };

    let tui_task = tokio::task::spawn_local(async move {
        let exit =
            run_tui_daemon_with_test_backend(&mut terminal, ev_rx, client, options, &mut app)
                .await
                .expect("run_tui_daemon_with_test_backend");
        (exit, app)
    });

    // Submit a prompt that invokes GatedTool, then wait until GatedTool starts.
    send_text_and_enter(&ev_tx, "run gated");
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("gated tool started");

    // Detach while the turn is still running!
    send_text_and_enter(&ev_tx, "/detach");
    let (exit, _app1) = tokio::time::timeout(Duration::from_secs(5), tui_task)
        .await
        .expect("tui detached")
        .expect("tui join");
    let session_id = exit
        .detached_session_id
        .expect("detached_session_id must be returned");

    // Release the tool so the turn completes inside the daemon with zero clients attached.
    release.notify_one();
    wait_for_session_idle(&socket_path, &session_id).await;

    // Re-attach a second TUI client and verify the full completed turn is replayed cleanly.
    let rendered = reattach_and_capture_entries(&socket_path, dir.path(), &session_id).await;
    assert!(
        rendered.contains("turn finished while detached"),
        "re-attached TUI should replay completed turn, got: {rendered}"
    );

    shutdown.cancel();
    _ = server_join.await;
}

async fn reattach_and_capture_entries(
    socket_path: &std::path::Path,
    cwd: &std::path::Path,
    session_id: &str,
) -> String {
    let client = DaemonClient::connect(socket_path).await.expect("connect 2");
    let (reattach_tx, reattach_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal 2");
    let mut app = App::new(TEST_MODEL);
    let options = DaemonTuiOptions {
        cwd: cwd.to_path_buf(),
        startup: DaemonSessionStartup::Attach {
            session_id: session_id.to_owned(),
            mode: DaemonAttachMode::Interactive,
        },
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
    };

    let task = tokio::task::spawn_local(async move {
        let exit =
            run_tui_daemon_with_test_backend(&mut terminal, reattach_rx, client, options, &mut app)
                .await
                .expect("reattach tui");
        (exit, app)
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    send_text_and_enter(&reattach_tx, "/detach");
    let (_exit, app) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("reattach exit")
        .expect("join 2");

    app.entries()
        .iter()
        .map(|e| format!("{e:?}"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wait_for_session_idle(socket_path: &std::path::Path, session_id: &str) {
    let mut probe = DaemonClient::connect(socket_path).await.expect("probe");
    _ = probe.initialize(None).await.expect("init probe");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list = probe.list_sessions(None).await.expect("list");
        if list
            .sessions
            .iter()
            .any(|s| s.session_id == session_id && s.state == "idle")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for detached turn to finish"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    _ = probe.close_connection().await;
}

#[tokio::test]
async fn daemon_tui_multi_client_permission_arbitration_dismisses_second_client() {
    let local = tokio::task::LocalSet::new();
    Box::pin(
        local.run_until(
            daemon_tui_multi_client_permission_arbitration_dismisses_second_client_inner(),
        ),
    )
    .await;
}

async fn daemon_tui_multi_client_permission_arbitration_dismisses_second_client_inner() {
    let dir = TempDir::new().expect("tempdir");
    let executions = Arc::new(AtomicUsize::new(0));
    let exec_clone = Arc::clone(&executions);

    let (socket_path, shutdown, server_join) =
        spawn_test_daemon(&dir, None, move |req, workdir| {
            let wire = Arc::new(ScriptedWire::new(vec![
                tool_call_turn("call_danger", "danger_tool", json!({})),
                text_turn("approved and done"),
            ]));
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(DangerTool {
                executions: Arc::clone(&exec_clone),
            }));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .tools(tools)
                .build()
                .with_permission_handler(req.permission_handler);
            Ok(AcpSession::new(agent))
        });

    // Create a session via raw client 1 so both TUI clients attach to the exact same session.
    let mut setup_client = wait_for_daemon_connect(&socket_path, Duration::from_secs(3))
        .await
        .expect("connect setup");
    _ = setup_client.initialize(None).await.expect("init");
    let created = setup_client
        .call(
            "session/new",
            json!({ "cwd": dir.path().display().to_string() }),
        )
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sid").to_owned();
    _ = setup_client.detach(&session_id).await;
    _ = setup_client.close_connection().await;

    // Attach TUI client 1 and TUI client 2 as interactive clients.
    let client1 = DaemonClient::connect(&socket_path).await.expect("c1");
    let client2 = DaemonClient::connect(&socket_path).await.expect("c2");
    let (first_tx, first_rx) = mpsc::unbounded_channel();
    let (second_tx, second_rx) = mpsc::unbounded_channel();
    let mut term1 = Terminal::new(TestBackend::new(100, 30)).expect("t1");
    let mut term2 = Terminal::new(TestBackend::new(100, 30)).expect("t2");
    let mut app1 = App::new(TEST_MODEL);
    let mut app2 = App::new(TEST_MODEL);

    let opts1 = DaemonTuiOptions {
        cwd: dir.path().to_path_buf(),
        startup: DaemonSessionStartup::Attach {
            session_id: session_id.clone(),
            mode: DaemonAttachMode::Interactive,
        },
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
    };
    let opts2 = opts1.clone();

    let t1 = tokio::task::spawn_local(async move {
        let exit =
            run_tui_daemon_with_test_backend(&mut term1, first_rx, client1, opts1, &mut app1)
                .await
                .expect("t1");
        (exit, app1)
    });
    let t2 = tokio::task::spawn_local(async move {
        let exit =
            run_tui_daemon_with_test_backend(&mut term2, second_rx, client2, opts2, &mut app2)
                .await
                .expect("t2");
        (exit, app2)
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    // Client 1 triggers danger_tool which broadcasts session/request_permission to both clients.
    send_text_and_enter(&first_tx, "run danger");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Client 1 approves the permission prompt (Enter selects Allow once).
    _ = first_tx.send(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Detach both clients cleanly.
    send_text_and_enter(&first_tx, "/detach");
    send_text_and_enter(&second_tx, "/detach");

    let (_, app1) = tokio::time::timeout(Duration::from_secs(5), t1)
        .await
        .expect("t1 exit")
        .expect("t1 join");
    let (_, app2) = tokio::time::timeout(Duration::from_secs(5), t2)
        .await
        .expect("t2 exit")
        .expect("t2 join");

    assert_eq!(executions.load(Ordering::Acquire), 1);
    assert!(app1.active_permission_prompt().is_none());
    assert!(
        app2.active_permission_prompt().is_none(),
        "second client permission prompt must be dismissed by $/cancel_request"
    );

    shutdown.cancel();
    _ = server_join.await;
}

#[tokio::test]
async fn daemon_tui_btw_is_non_persistent_and_side_forks_read_only() {
    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(daemon_tui_btw_is_non_persistent_and_side_forks_read_only_inner()))
        .await;
}

async fn daemon_tui_btw_is_non_persistent_and_side_forks_read_only_inner() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(SessionStore::open(&db_path).expect("open db")));
    let store_clone = Arc::clone(&store);
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_clone = Arc::clone(&call_count);

    let (socket_path, shutdown, server_join) =
        spawn_test_daemon(&dir, Some(Arc::clone(&store)), move |req, workdir| {
            let idx = call_clone.fetch_add(1, Ordering::AcqRel);
            let turns = if idx == 0 {
                vec![
                    text_turn("main turn reply"),
                    text_turn("ephemeral btw reply"),
                ]
            } else {
                vec![text_turn("side read-only reply")]
            };
            let wire = Arc::new(ScriptedWire::new(turns));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
                .build()
                .with_permission_handler(req.permission_handler)
                .with_session(Arc::clone(&store_clone), req.session_id);
            Ok(AcpSession::new(agent))
        });

    let client = wait_for_daemon_connect(&socket_path, Duration::from_secs(3))
        .await
        .expect("connect");
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    let mut app = App::new(TEST_MODEL);
    let options = DaemonTuiOptions {
        cwd: dir.path().to_path_buf(),
        startup: DaemonSessionStartup::New,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
    };

    let tui_task = tokio::task::spawn_local(async move {
        let exit =
            run_tui_daemon_with_test_backend(&mut terminal, ev_rx, client, options, &mut app)
                .await
                .expect("tui");
        (exit, app)
    });

    send_text_and_enter(&ev_tx, "hello main");
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Ask an ephemeral /btw question.
    send_text_and_enter(&ev_tx, "/btw quick side question");
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Close the /btw overlay with Esc.
    _ = ev_tx.send(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));

    // Open a /side chat and send a message.
    send_text_and_enter(&ev_tx, "/side investigate");
    tokio::time::sleep(Duration::from_millis(150)).await;
    send_text_and_enter(&ev_tx, "side prompt");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Close /side and detach.
    _ = ev_tx.send(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    send_text_and_enter(&ev_tx, "/detach");

    let (exit, _app) = tokio::time::timeout(Duration::from_secs(5), tui_task)
        .await
        .expect("tui exit")
        .expect("tui join");
    let main_id = exit.detached_session_id.expect("main session id");

    // Verify /btw was NOT persisted into the main session's SQLite messages.
    let persisted_main = store
        .lock()
        .expect("lock")
        .load_messages(&main_id)
        .expect("load main messages");
    let joined: String = persisted_main
        .iter()
        .map(|m| format!("{m:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("main turn reply"),
        "main session should persist main turn"
    );
    assert!(
        !joined.contains("ephemeral btw reply"),
        "/btw must not be persisted into main session history"
    );

    shutdown.cancel();
    _ = server_join.await;
}
