//! Offline integration tests exercising `ox-tui`'s `DaemonRunnerHost` against a real
//! `ox-daemon::DaemonServer` on a `tempdir` Unix socket with `ScriptedWire` and `TestBackend`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use ox_core::message::{Message, ToolSpec};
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

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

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
            parallel_safe: false,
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
            parallel_safe: false,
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

struct Gate {
    fired: AtomicBool,
    notify: Notify,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fired: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    fn signal(&self) {
        if !self.fired.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    async fn wait(&self, label: &str) {
        if self.fired.load(Ordering::Acquire) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, self.notify.notified())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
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
            config_path: None,
            auto_started: false,
            idle_timeout: None,
            shutdown: shutdown.clone(),
        },
        host,
    );
    let join = tokio::spawn(async move { server.bind()?.run_with_cleanup(|| async {}).await });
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

fn format_entries(app: &App) -> String {
    app.entries()
        .iter()
        .map(|entry| format!("{entry:?}"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wait_for_session_state(
    socket_path: &Path,
    session_id: &str,
    expected_state: &str,
    min_clients: usize,
) {
    let mut probe = DaemonClient::connect(socket_path).await.expect("probe");
    _ = probe.initialize(None).await.expect("init probe");
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    loop {
        let list = probe.list_sessions(None).await.expect("list");
        if list.sessions.iter().any(|s| {
            s.session_id == session_id
                && s.state == expected_state
                && s.attached_clients >= min_clients
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for session {session_id} state={expected_state} clients>={min_clients}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    _ = probe.close_connection().await;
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
        untrusted: false,
    };

    let tui_task = tokio::task::spawn_local(async move {
        let exit = run_tui_daemon_with_test_backend(
            &mut terminal,
            ev_rx,
            client,
            options,
            &mut app,
            |_| {},
        )
        .await
        .expect("run_tui_daemon_with_test_backend");
        (exit, app)
    });

    send_text_and_enter(&ev_tx, "run gated");
    tokio::time::timeout(TEST_TIMEOUT, started.notified())
        .await
        .expect("gated tool started");

    send_text_and_enter(&ev_tx, "/detach");
    let (exit, _app1) = tokio::time::timeout(TEST_TIMEOUT, tui_task)
        .await
        .expect("tui detached")
        .expect("tui join");
    let session_id = exit
        .detached_session_id
        .expect("detached_session_id must be returned");

    release.notify_one();
    wait_for_session_state(&socket_path, &session_id, "idle", 0).await;

    let (rendered, was_busy) = attach_and_wait_for_replay(
        &socket_path,
        dir.path(),
        &session_id,
        DaemonAttachMode::Interactive,
        "turn finished while detached",
    )
    .await;
    assert!(
        rendered.contains("turn finished while detached"),
        "re-attached TUI should replay completed turn, got: {rendered}"
    );
    assert!(
        !was_busy,
        "idle re-attached session must not remain stuck in busy status"
    );

    assert_observer_attach_blocked(&socket_path, dir.path(), &session_id, &store).await;

    shutdown.cancel();
    _ = server_join.await;
}

async fn assert_observer_attach_blocked(
    socket_path: &Path,
    cwd: &Path,
    session_id: &str,
    store: &Mutex<SessionStore>,
) {
    let persisted_before = count_persisted_messages(store, session_id);
    let (obs_rendered, obs_busy) = attach_and_wait_for_replay(
        socket_path,
        cwd,
        session_id,
        DaemonAttachMode::Observer,
        "turn finished while detached",
    )
    .await;
    assert!(obs_rendered.contains("turn finished while detached"));
    assert!(
        !obs_rendered.contains("blocked observer prompt"),
        "observer prompt must not be submitted into the transcript, got: {obs_rendered}"
    );
    assert!(!obs_busy, "idle observer session must not stay busy");
    assert_eq!(
        count_persisted_messages(store, session_id),
        persisted_before,
        "observer attach must not persist an extra turn"
    );
}

fn count_persisted_messages(store: &Mutex<SessionStore>, session_id: &str) -> usize {
    store
        .lock()
        .expect("lock store")
        .load_messages(session_id)
        .expect("load persisted messages")
        .len()
}

async fn attach_and_wait_for_replay(
    socket_path: &Path,
    cwd: &Path,
    session_id: &str,
    mode: DaemonAttachMode,
    expected_text: &str,
) -> (String, bool) {
    let client = DaemonClient::connect(socket_path).await.expect("connect 2");
    let (reattach_tx, reattach_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal 2");
    let mut app = App::new(TEST_MODEL);
    let options = DaemonTuiOptions {
        cwd: cwd.to_path_buf(),
        startup: DaemonSessionStartup::Attach {
            session_id: session_id.to_owned(),
            mode,
        },
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };

    let replay_done = Gate::new();
    let replay_done_cb = Arc::clone(&replay_done);
    let expected = expected_text.to_owned();
    let task = tokio::task::spawn_local(async move {
        let exit = run_tui_daemon_with_test_backend(
            &mut terminal,
            reattach_rx,
            client,
            options,
            &mut app,
            move |app| {
                if !app.is_busy() && format_entries(app).contains(&expected) {
                    replay_done_cb.signal();
                }
            },
        )
        .await
        .expect("reattach tui");
        (exit, app)
    });

    replay_done
        .wait("replayed transcript and idle status")
        .await;
    if mode == DaemonAttachMode::Observer {
        send_text_and_enter(&reattach_tx, "blocked observer prompt");
        // Blocked submit leaves text in the composer, so clear the line before /detach.
        _ = reattach_tx.send(Event::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
    }
    send_text_and_enter(&reattach_tx, "/detach");
    let (_exit, app) = tokio::time::timeout(TEST_TIMEOUT, task)
        .await
        .expect("reattach exit")
        .expect("join 2");

    (format_entries(&app), app.is_busy())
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

fn spawn_observed_tui(
    client: DaemonClient,
    cwd: PathBuf,
    startup: DaemonSessionStartup,
    on_iteration: impl FnMut(&App) + 'static,
) -> (
    mpsc::UnboundedSender<Event>,
    tokio::task::JoinHandle<(ox_tui::DaemonTuiExit, App)>,
) {
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    let mut app = App::new(TEST_MODEL);
    let options = DaemonTuiOptions {
        cwd,
        startup,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let handle = tokio::task::spawn_local(async move {
        let exit = run_tui_daemon_with_test_backend(
            &mut terminal,
            ev_rx,
            client,
            options,
            &mut app,
            on_iteration,
        )
        .await
        .expect("run_tui_daemon_with_test_backend");
        (exit, app)
    });
    (ev_tx, handle)
}

async fn create_detached_session(socket_path: &Path, cwd: &Path) -> String {
    let mut client = wait_for_daemon_connect(socket_path, Duration::from_secs(3))
        .await
        .expect("connect setup");
    _ = client.initialize(None).await.expect("init");
    let created = client
        .call("session/new", json!({ "cwd": cwd.display().to_string() }))
        .await
        .expect("session/new");
    let session_id = created["sessionId"].as_str().expect("sid").to_owned();
    _ = client.detach(&session_id).await;
    _ = client.close_connection().await;
    session_id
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

    let session_id = create_detached_session(&socket_path, dir.path()).await;
    let client1 = DaemonClient::connect(&socket_path).await.expect("c1");
    let client2 = DaemonClient::connect(&socket_path).await.expect("c2");
    let attach = DaemonSessionStartup::Attach {
        session_id: session_id.clone(),
        mode: DaemonAttachMode::Interactive,
    };

    let c1_prompted = Gate::new();
    let c1_done = Gate::new();
    let c2_prompted = Gate::new();
    let c2_dismissed = Gate::new();
    let (c1_p, c1_d) = (Arc::clone(&c1_prompted), Arc::clone(&c1_done));
    let (c2_p, c2_dis) = (Arc::clone(&c2_prompted), Arc::clone(&c2_dismissed));

    let (first_tx, t1) = spawn_observed_tui(
        client1,
        dir.path().to_path_buf(),
        attach.clone(),
        move |app| {
            if app.active_permission_prompt().is_some() {
                c1_p.signal();
            }
            if format_entries(app).contains("approved and done") {
                c1_d.signal();
            }
        },
    );
    let (second_tx, t2) =
        spawn_observed_tui(client2, dir.path().to_path_buf(), attach, move |app| {
            if app.active_permission_prompt().is_some() {
                c2_p.signal();
            } else if c2_p.fired.load(Ordering::Acquire) {
                c2_dis.signal();
            }
        });

    wait_for_session_state(&socket_path, &session_id, "idle", 2).await;
    send_text_and_enter(&first_tx, "run danger");

    c1_prompted.wait("client 1 permission prompt").await;
    c2_prompted.wait("client 2 permission prompt").await;

    _ = first_tx.send(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    c2_dismissed
        .wait("client 2 permission dismissed via $/cancel_request")
        .await;
    c1_done.wait("client 1 turn completion").await;

    send_text_and_enter(&first_tx, "/detach");
    send_text_and_enter(&second_tx, "/detach");

    let (_, app1) = tokio::time::timeout(TEST_TIMEOUT, t1)
        .await
        .expect("t1 exit")
        .expect("t1 join");
    let (_, app2) = tokio::time::timeout(TEST_TIMEOUT, t2)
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
    let session_read_only_flags = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let flags_clone = Arc::clone(&session_read_only_flags);

    let (socket_path, shutdown, server_join) =
        spawn_test_daemon(&dir, Some(Arc::clone(&store)), move |req, workdir| {
            flags_clone
                .lock()
                .expect("lock flags")
                .push((req.session_id.clone(), req.read_only));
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

    let (main_done, btw_delivered, side_opened, side_delivered) =
        (Gate::new(), Gate::new(), Gate::new(), Gate::new());
    let (main_cb, btw_cb, opened_cb, reply_cb) = (
        Arc::clone(&main_done),
        Arc::clone(&btw_delivered),
        Arc::clone(&side_opened),
        Arc::clone(&side_delivered),
    );
    let (ev_tx, tui_task) = spawn_observed_tui(
        client,
        dir.path().to_path_buf(),
        DaemonSessionStartup::New,
        move |app| {
            if !app.is_busy() && format_entries(app).contains("main turn reply") {
                main_cb.signal();
            }
            if app
                .overlay()
                .is_some_and(|overlay| format!("{overlay:?}").contains("ephemeral btw reply"))
            {
                btw_cb.signal();
            }
            if let Some(side) = app.side_chat() {
                opened_cb.signal();
                if side
                    .entries
                    .iter()
                    .any(|entry| format!("{entry:?}").contains("side read-only reply"))
                {
                    reply_cb.signal();
                }
            }
        },
    );

    send_text_and_enter(&ev_tx, "hello main");
    main_done.wait("main turn reply").await;

    send_text_and_enter(&ev_tx, "/btw quick side question");
    btw_delivered.wait("ephemeral btw reply").await;
    _ = ev_tx.send(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));

    send_text_and_enter(&ev_tx, "/side investigate");
    side_opened.wait("side chat open").await;
    send_text_and_enter(&ev_tx, "side prompt");
    side_delivered.wait("side read-only reply").await;

    _ = ev_tx.send(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    send_text_and_enter(&ev_tx, "/detach");

    let (exit, _app) = tokio::time::timeout(TEST_TIMEOUT, tui_task)
        .await
        .expect("tui exit")
        .expect("tui join");
    let main_id = exit.detached_session_id.expect("main session id");

    assert_eq!(call_count.load(Ordering::Acquire), 2);
    let flags = session_read_only_flags.lock().expect("lock flags").clone();
    assert_eq!(flags.len(), 2);
    assert!(!flags[0].1, "primary session must be read-write");
    assert!(flags[1].1, "/side forked session must be read_only: true");
    assert_btw_not_persisted(&store, &main_id);

    shutdown.cancel();
    _ = server_join.await;
}

fn assert_btw_not_persisted(store: &Mutex<SessionStore>, main_id: &str) {
    let persisted_main = store
        .lock()
        .expect("lock")
        .load_messages(main_id)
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
}

#[tokio::test]
async fn daemon_tui_resume_loads_offline_persisted_session_history() {
    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(daemon_tui_resume_loads_offline_persisted_session_history_inner()))
        .await;
}

async fn daemon_tui_resume_loads_offline_persisted_session_history_inner() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(SessionStore::open(&db_path).expect("open db")));
    let offline_id = "offline-session-1";
    {
        let guard = store.lock().expect("lock store");
        _ = guard
            .create_session(
                offline_id,
                "Offline session",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("create offline session");
        guard
            .append_turn_messages(
                offline_id,
                &[
                    Message::user("saved offline question"),
                    Message::assistant("saved offline answer"),
                ],
                0,
                false,
            )
            .expect("append offline messages");
    }

    let store_clone = Arc::clone(&store);
    let (socket_path, shutdown, server_join) =
        spawn_test_daemon(&dir, Some(Arc::clone(&store)), move |req, workdir| {
            let wire = Arc::new(ScriptedWire::new(Vec::new()));
            let agent = AgentTestBuilder::new(&workdir)
                .wire(wire)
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
        startup: DaemonSessionStartup::Resume(offline_id.to_owned()),
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };

    let replayed = Gate::new();
    let replayed_cb = Arc::clone(&replayed);
    let tui_task = tokio::task::spawn_local(async move {
        let exit = run_tui_daemon_with_test_backend(
            &mut terminal,
            ev_rx,
            client,
            options,
            &mut app,
            move |app| {
                let entries = format_entries(app);
                if !app.is_busy()
                    && entries.contains("saved offline question")
                    && entries.contains("saved offline answer")
                {
                    replayed_cb.signal();
                }
            },
        )
        .await
        .expect("resume offline tui");
        (exit, app)
    });

    replayed.wait("offline session/load replay").await;
    send_text_and_enter(&ev_tx, "/detach");
    let (exit, app) = tokio::time::timeout(TEST_TIMEOUT, tui_task)
        .await
        .expect("tui exit")
        .expect("tui join");
    assert_eq!(exit.detached_session_id.as_deref(), Some(offline_id));
    assert!(!app.is_busy());
    let rendered = format_entries(&app);
    assert!(rendered.contains("saved offline question"));
    assert!(rendered.contains("saved offline answer"));

    shutdown.cancel();
    _ = server_join.await;
}
