use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt as _;
use indoc::indoc;
use ox_core::agent::{
    AgentEvent, CancellationToken, DetachHandle, SteeringMessage, SteeringMode, SteeringOrigin,
    steering_channel,
};
use ox_core::client::ReasoningEffort;
use ox_core::compaction::{CompactionError, CompactionTrigger};
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::permissions::{PermissionDecisionScope, SessionMode};
use ox_core::session::ForkPoint;
use ox_core::test_support::TEST_MODEL;
use ox_daemon::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD, DaemonAttachMode,
    DaemonClient, SESSION_BTW_METHOD, SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_FORK_METHOD, SESSION_INJECT_CONTEXT_METHOD,
    SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD, SESSION_STEERING_METHOD,
};
use ox_jsonrpc::{
    LineReader, Notification as RpcNotification, ParsedFrame, Request as RpcRequest,
    Response as RpcResponse, RpcError, write_message,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Notify, mpsc};

use super::super::{
    DaemonHostEvent, DaemonRunnerHost, DaemonSessionStartup, DaemonTuiOptions, EffortUpdate,
};
use crate::app::{App, AppAction};
use crate::notices::{DEFAULT_TOAST_DURATION, NoticeSeverity};
use crate::runner::events::apply_daemon_host_event;
use crate::runner::host::{CompactPrepared, DaemonPluginCommandRequest, RunnerHost};
use crate::runner::state::{BackgroundEvent, LoopState};
use crate::runner::{LoopContext, apply_daemon_handshake, handle_app_action};

struct MockDaemon {
    _dir: TempDir,
    socket_path: PathBuf,
    recorded: Arc<Mutex<Vec<(String, Value)>>>,
    recorded_notify: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl MockDaemon {
    fn spawn(
        handler: impl Fn(RpcRequest, &mut OwnedWriteHalf) -> futures_util::future::BoxFuture<'_, bool>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let socket_path = dir.path().join("mock.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind mock unix socket");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let recorded_notify = Arc::new(Notify::new());
        let recorded_notify_clone = Arc::clone(&recorded_notify);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            while let Ok(Some(line)) = reader.read_line().await {
                let Ok(frame) = ox_jsonrpc::parse_frame(&line) else {
                    continue;
                };
                match frame {
                    ParsedFrame::Request(req) => {
                        recorded_clone.lock().expect("lock").push((
                            req.method.clone(),
                            req.params.clone().unwrap_or(Value::Null),
                        ));
                        recorded_notify_clone.notify_waiters();
                        if !handler(req, &mut write_half).await {
                            break;
                        }
                    }
                    ParsedFrame::Response(resp) => {
                        recorded_clone.lock().expect("lock").push((
                            "__client_response__".to_owned(),
                            resp.result.unwrap_or(Value::Null),
                        ));
                        recorded_notify_clone.notify_waiters();
                    }
                }
            }
        });

        Self {
            _dir: dir,
            socket_path,
            recorded,
            recorded_notify,
            task,
        }
    }

    async fn wait_for_recorded(&self, mut predicate: impl FnMut(&str, &Value) -> bool) {
        let notified = self.recorded_notify.notified();
        tokio::pin!(notified);
        loop {
            notified.as_mut().enable();
            if self
                .recorded
                .lock()
                .expect("lock")
                .iter()
                .any(|(m, p)| predicate(m, p))
            {
                return;
            }
            notified.as_mut().await;
            notified.set(self.recorded_notify.notified());
        }
    }

    async fn connect(&self) -> DaemonClient {
        DaemonClient::connect(&self.socket_path)
            .await
            .expect("connect mock daemon")
    }

    fn methods(&self) -> Vec<String> {
        self.recorded
            .lock()
            .expect("lock")
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }
}

impl Drop for MockDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn send_ok(writer: &mut OwnedWriteHalf, req: &RpcRequest, result: Value) {
    if let Some(id) = req.id.clone() {
        _ = write_message(writer, &RpcResponse::ok(id, result)).await;
    }
}

async fn send_err(writer: &mut OwnedWriteHalf, req: &RpcRequest, msg: &str) {
    if let Some(id) = req.id.clone() {
        _ = write_message(writer, &RpcResponse::err(id, RpcError::new(-32000, msg))).await;
    }
}

async fn send_update(writer: &mut OwnedWriteHalf, session_id: &str, update: Value) {
    let notification = RpcNotification::new(
        "session/update",
        json!({ "sessionId": session_id, "update": update }),
    );
    _ = write_message(writer, &notification).await;
}

fn default_session_payload(session_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "modes": { "currentModeId": "plan" },
        "configOptions": [
            { "id": "model", "currentValue": "mock-model" },
            { "id": "thought_level", "currentValue": "high" }
        ]
    })
}

async fn standard_handler(req: RpcRequest, writer: &mut OwnedWriteHalf) -> bool {
    match req.method.as_str() {
        "initialize" => send_ok(writer, &req, json!({ "protocolVersion": 1 })).await,
        "session/new" => send_ok(writer, &req, default_session_payload("s-new")).await,
        "session/load" => {
            let sid = req
                .params
                .as_ref()
                .and_then(|p| p["sessionId"].as_str())
                .unwrap_or("s-load");
            send_update(
                writer,
                sid,
                json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "loaded user" } }),
            )
            .await;
            send_ok(writer, &req, default_session_payload(sid)).await;
        }
        "session/list" => {
            send_ok(
                writer,
                &req,
                json!({ "sessions": [{ "sessionId": "s-listed" }] }),
            )
            .await;
        }
        DAEMON_LIST_SESSIONS_METHOD => {
            send_ok(
                writer,
                &req,
                json!({
                    "sessions": [{
                        "sessionId": "s-live",
                        "cwd": "/work",
                        "title": "Live",
                        "model": "mock-model",
                        "mode": "manual",
                        "state": "idle",
                        "attachedClients": 1,
                        "latestSeq": 2
                    }]
                }),
            )
            .await;
        }
        DAEMON_ATTACH_METHOD => {
            let sid = req
                .params
                .as_ref()
                .and_then(|p| p["sessionId"].as_str())
                .unwrap_or("");
            if sid == "s-offline" {
                send_err(writer, &req, "not live").await;
            } else {
                send_update(
                    writer,
                    sid,
                    json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "replayed user" } }),
                )
                .await;
                send_ok(
                    writer,
                    &req,
                    json!({
                        "sessionId": sid,
                        "mode": "interactive",
                        "state": "idle",
                        "latestSeq": 1,
                        "replayedFrom": "snapshot",
                        "modes": { "currentModeId": "auto" },
                        "configOptions": [{ "id": "model", "currentValue": "mock-model" }]
                    }),
                )
                .await;
            }
        }
        SESSION_CONTEXT_METADATA_METHOD => {
            send_ok(
                writer,
                &req,
                serde_json::to_value(ox_core::context::AgentContextMetadata::default())
                    .expect("meta"),
            )
            .await;
        }
        "shutdown" => {
            send_ok(writer, &req, json!({ "ok": true })).await;
            return false;
        }
        _ => handle_session_mutation_rpc(req, writer).await,
    }
    true
}

async fn handle_session_mutation_rpc(req: RpcRequest, writer: &mut OwnedWriteHalf) {
    match req.method.as_str() {
        SESSION_FORK_METHOD => {
            let ro = req
                .params
                .as_ref()
                .and_then(|p| p["readOnly"].as_bool())
                .unwrap_or(false);
            let sid = if ro { "s-side-fork" } else { "s-forked" };
            send_ok(writer, &req, default_session_payload(sid)).await;
        }
        SESSION_REWIND_METHOD => {
            send_ok(writer, &req, json!({ "turnIndex": 0, "messageCount": 2 })).await;
        }
        SESSION_COMPACT_METHOD => {
            let focus = req.params.as_ref().and_then(|p| p["focus"].as_str());
            match focus {
                Some("noop") => send_ok(writer, &req, json!({ "compacted": false })).await,
                Some("fail") => send_err(writer, &req, "compact failed").await,
                _ => {
                    send_ok(
                        writer,
                        &req,
                        json!({ "compacted": true, "beforeMessages": 10, "afterMessages": 3 }),
                    )
                    .await;
                }
            }
        }
        SESSION_BTW_METHOD => {
            let sid = req
                .params
                .as_ref()
                .and_then(|p| p["sessionId"].as_str())
                .unwrap_or("s-new");
            let btw_id = req
                .params
                .as_ref()
                .and_then(|p| p["btwId"].as_str())
                .unwrap_or("btw-1");
            let notification = RpcNotification::new(
                "session/update",
                json!({
                    "sessionId": sid,
                    "_meta": { "btwId": btw_id },
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "btw-chunk" } }
                }),
            );
            _ = write_message(writer, &notification).await;
            send_ok(writer, &req, json!({ "stopReason": "end_turn" })).await;
        }
        "session/prompt" => {
            let sid = req
                .params
                .as_ref()
                .and_then(|p| p["sessionId"].as_str())
                .unwrap_or("s-new");
            send_update(
                writer,
                sid,
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "prompt-reply" } }),
            )
            .await;
            send_ok(
                writer,
                &req,
                json!({
                    "stopReason": "max_tokens",
                    "usage": { "inputTokens": 12, "outputTokens": 5 }
                }),
            )
            .await;
        }
        "session/set_mode" | "session/set_config_option" | DAEMON_DETACH_METHOD => {
            send_ok(writer, &req, json!({ "ok": true })).await;
        }
        SESSION_CLOSE_METHOD => {
            send_ok(
                writer,
                &req,
                json!({ "closed": true, "detached": false, "remainingClients": 0 }),
            )
            .await;
        }
        _ => {}
    }
}

#[tokio::test]
async fn handshake_startup_variants_and_initial_options() {
    for (startup, expected_sid) in [
        (DaemonSessionStartup::New, Some("s-new")),
        (DaemonSessionStartup::Continue, Some("s-live")),
        (DaemonSessionStartup::Fork(None), Some("s-forked")),
        (
            DaemonSessionStartup::Fork(Some("s-src".to_owned())),
            Some("s-forked"),
        ),
        (
            DaemonSessionStartup::Resume("s-offline".to_owned()),
            Some("s-offline"),
        ),
        (DaemonSessionStartup::Pick, None),
    ] {
        let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
        let client = daemon.connect().await;
        let opts = DaemonTuiOptions {
            cwd: PathBuf::from("/work"),
            startup,
            initial_model: Some("override-model".to_owned()),
            initial_effort: Some(ReasoningEffort::Low),
            initial_mode: Some(SessionMode::Yolo),
            untrusted: false,
        };
        let res = DaemonRunnerHost::connect(client, opts, None, false)
            .await
            .expect("connect");
        assert_eq!(res.initial_session_id.as_deref(), expected_sid);
        if expected_sid.is_some() {
            assert_eq!(res.initial_config.model.as_deref(), Some("override-model"));
            assert_eq!(
                res.initial_config.effort,
                super::super::EffortUpdate::Set(ReasoningEffort::Low)
            );
            assert_eq!(res.initial_config.mode, Some(SessionMode::Yolo));
        }
        let exit = res.host.finish().await;
        assert_eq!(exit.detached_session_id.as_deref(), expected_sid);
    }
}

fn default_daemon_opts(startup: DaemonSessionStartup) -> DaemonTuiOptions {
    DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    }
}

#[tokio::test]
async fn runner_host_commands_compact_rewind_fork_switch_side_btw_and_clear() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Pick),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut daemon_rx =
        RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("daemon_rx");
    let mut app = App::new("mock-model").with_daemon_mode(true);

    // Pick starts unbound, so the first prompt creates a session via NewSessionForPrompt.
    let (_stx, srx) = steering_channel();
    let cancel = CancellationToken::new();
    let mut stream = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user_blocks(vec![
            ContentBlock::Text {
                text: "hi".to_owned(),
                citations: Vec::new(),
            },
            ContentBlock::Attachment {
                media_type: "text/plain".to_owned(),
                filename: Some("a.txt".to_owned()),
                source: AttachmentSource::Base64 {
                    data: "QQ==".to_owned(),
                },
            },
        ])],
        srx,
        cancel.clone(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    let mut saw_reply = false;
    while let Some(ev) = stream.next().await {
        if matches!(ev, AgentEvent::TextDelta(ref t) if t == "prompt-reply") {
            saw_reply = true;
        }
    }
    assert!(saw_reply);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv()).await,
        Ok(Some(DaemonHostEvent::SessionBound { ref session_id })) if session_id == "s-new"
    ));

    assert!(RunnerHost::<TestBackend>::send_daemon_steering(
        &mut res.host,
        SteeringMessage::text("steer"),
        SteeringMode::Queue,
    ));
    assert!(RunnerHost::<TestBackend>::detach_daemon_task(&mut res.host));
    RunnerHost::<TestBackend>::set_session_mode(&mut res.host, SessionMode::Auto);
    assert!(
        RunnerHost::<TestBackend>::switch_daemon_model(&mut res.host, "m2")
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        RunnerHost::<TestBackend>::set_reasoning_effort(&mut res.host, ReasoningEffort::High, None),
        Some(ReasoningEffort::High)
    );
    RunnerHost::<TestBackend>::sync_context_metadata(&res.host, &mut app);
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
    RunnerHost::<TestBackend>::fetch_daemon_sessions(
        &res.host,
        Some(PathBuf::from("/work")),
        &bg_tx,
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), bg_rx.recv()).await,
        Ok(Some(BackgroundEvent::DaemonSessionsLoaded(ref s))) if s.len() == 1
    ));

    RunnerHost::<TestBackend>::on_rewind(&mut res.host, 0)
        .await
        .expect("rewind");
    let forked =
        RunnerHost::<TestBackend>::fork_session(&mut res.host, None, ForkPoint::Head, None, true)
            .await
            .expect("fork")
            .expect("forked");
    assert_eq!(forked.record.id, "s-side-fork");
    _ = RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-live")
        .await
        .expect("switch live");
    _ = RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-offline")
        .await
        .expect("switch offline");

    RunnerHost::<TestBackend>::persist_turn_messages(&mut res.host, &[], 0, false)
        .await
        .expect("persist turn");
    RunnerHost::<TestBackend>::persist_side_messages(&mut res.host, None, &[], 0, false)
        .await
        .expect("persist side");
    RunnerHost::<TestBackend>::detach_session(&mut res.host);

    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id, None);
    let methods = daemon.methods();
    assert!(methods.contains(&"session/load".to_owned()));
    assert!(methods.contains(&SESSION_REWIND_METHOD.to_owned()));
}

#[tokio::test]
async fn runner_host_compact_btw_and_side_turn_paths() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    for focus in [None, Some("noop".to_owned()), Some("fail".to_owned())] {
        let fut = RunnerHost::<TestBackend>::start_compact(
            &mut res.host,
            Vec::new(),
            CompactionTrigger::Manual,
            focus.clone(),
            CancellationToken::new(),
        )
        .expect("compact fut");
        let outcome = fut.await.expect("compact result");
        match focus.as_deref() {
            None => assert!(matches!(outcome, Ok(CompactPrepared::Daemon))),
            Some("noop") => assert!(matches!(outcome, Err(CompactionError::NothingToCompact))),
            Some("fail") => assert!(
                matches!(outcome, Err(CompactionError::Failed(ref msg)) if msg == "compact failed")
            ),
            other => panic!("unexpected compact focus {other:?}"),
        }
    }

    let mut btw_stream = RunnerHost::<TestBackend>::start_ephemeral_fork(
        &mut res.host,
        Vec::new(),
        "quick?".to_owned(),
        CancellationToken::new(),
    )
    .expect("btw");
    assert!(matches!(
        btw_stream.next().await,
        Some(AgentEvent::TextDelta(ref s)) if s == "btw-chunk"
    ));

    let mut side_run = RunnerHost::<TestBackend>::start_side_turn(
        &mut res.host,
        Vec::new(),
        "side q".to_owned(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("side fork");
    assert!(matches!(
        side_run.stream.next().await,
        Some(AgentEvent::TextDelta(ref s)) if s == "prompt-reply"
    ));

    _ = RunnerHost::<TestBackend>::open_editor(&mut res.host, &mut terminal, "draft").expect("ed");
    RunnerHost::<TestBackend>::set_mouse_capture(&mut res.host, &mut terminal, true).expect("mc");
    RunnerHost::<TestBackend>::on_suspend(&mut res.host, &mut terminal).expect("suspend");
    RunnerHost::<TestBackend>::on_resume(&mut res.host, &mut terminal).expect("res");

    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id.as_deref(), Some("s-new"));
    assert!(
        daemon
            .methods()
            .contains(&SESSION_COMPACT_METHOD.to_owned())
    );
}

#[tokio::test]
async fn observer_guards_reject_mutations_and_preserve_observer_on_switch() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-live".to_owned(),
            mode: DaemonAttachMode::Observer,
        }),
        None,
        false,
    )
    .await
    .expect("connect observer");
    assert!(res.initial_read_only);

    let (_stx, srx) = steering_channel();
    let mut stream = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user("blocked")],
        srx,
        CancellationToken::new(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    assert!(matches!(stream.next().await, Some(AgentEvent::Error(_))));
    assert!(
        RunnerHost::<TestBackend>::start_ephemeral_fork(
            &mut res.host,
            Vec::new(),
            "q".to_owned(),
            CancellationToken::new()
        )
        .is_err()
    );
    assert!(
        RunnerHost::<TestBackend>::start_side_turn(
            &mut res.host,
            Vec::new(),
            "q".to_owned(),
            None,
            CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert!(
        RunnerHost::<TestBackend>::on_rewind(&mut res.host, 0)
            .await
            .is_err()
    );
    assert!(
        RunnerHost::<TestBackend>::fork_session(&mut res.host, None, ForkPoint::Head, None, false)
            .await
            .is_err()
    );
    assert!(
        RunnerHost::<TestBackend>::start_compact(
            &mut res.host,
            Vec::new(),
            CompactionTrigger::Manual,
            None,
            CancellationToken::new()
        )
        .is_none()
    );
    assert!(
        RunnerHost::<TestBackend>::switch_daemon_model(&mut res.host, "m")
            .unwrap()
            .is_err()
    );
    assert_eq!(
        RunnerHost::<TestBackend>::set_reasoning_effort(&mut res.host, ReasoningEffort::High, None),
        None
    );
    RunnerHost::<TestBackend>::set_session_mode(&mut res.host, SessionMode::Yolo);
    assert!(RunnerHost::<TestBackend>::send_daemon_steering(
        &mut res.host,
        SteeringMessage::text("s"),
        SteeringMode::Interrupt
    ));
    assert!(RunnerHost::<TestBackend>::detach_daemon_task(&mut res.host));

    _ = RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-live-2")
        .await
        .expect("switch observer");
    _ = res.host.finish().await;

    let attach_modes: Vec<String> = daemon
        .recorded
        .lock()
        .expect("lock")
        .iter()
        .filter(|(m, _)| m == DAEMON_ATTACH_METHOD)
        .filter_map(|(_, p)| p["mode"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(attach_modes, vec!["observer", "observer"]);
}

async fn notification_and_permission_handler(req: RpcRequest, w: &mut OwnedWriteHalf) -> bool {
    match req.method.as_str() {
        "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
        "session/new" => send_ok(w, &req, default_session_payload("s-primary")).await,
        SESSION_CONTEXT_METADATA_METHOD => {
            send_ok(w, &req, json!({})).await;
            send_update(
                w,
                "s-other",
                json!({ "sessionUpdate": "notice", "level": "info", "message": "stale" }),
            )
            .await;
            send_update(
                w,
                "s-primary",
                json!({ "sessionUpdate": "notice", "level": "info", "message": "primary" }),
            )
            .await;
            send_update(
                w,
                "s-primary",
                json!({ "sessionUpdate": "usage_update", "used": 42, "size": 1000 }),
            )
            .await;
            send_update(
                w,
                "s-primary",
                json!({ "sessionUpdate": "current_mode_update", "currentModeId": "auto" }),
            )
            .await;
            send_update(
                w,
                "s-other",
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{ "name": "stale-cmd", "description": "Stale" }]
                }),
            )
            .await;
            send_update(
                w,
                "s-primary",
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{ "name": "primary-cmd", "description": "Primary" }]
                }),
            )
            .await;
            send_update(
                w,
                "s-primary",
                json!({ "sessionUpdate": "session_rewound", "turnIndex": 1, "filesOnly": false }),
            )
            .await;
            let perm = RpcRequest::new(
                json!("perm-7"),
                "session/request_permission",
                json!({
                    "sessionId": "s-primary",
                    "toolCall": { "title": "bash", "rawInput": {} },
                    "options": [{ "optionId": "allow_always" }]
                }),
            );
            _ = write_message(w, &perm).await;
        }
        _ => return false,
    }
    true
}

#[tokio::test]
async fn pump_filters_non_primary_notifications_handles_permissions_and_disconnect() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(notification_and_permission_handler(req, w)));

    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");

    let mut saw_primary_notice = false;
    let mut saw_stale_notice = false;
    let mut saw_primary_commands = false;
    let mut saw_stale_commands = false;
    let mut saw_usage = false;
    let mut saw_mode = false;
    let mut saw_rewind = false;
    let mut saw_perm = false;

    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        match ev {
            DaemonHostEvent::Notice {
                message: Some(message),
                ..
            } if message == "primary" => {
                saw_primary_notice = true;
            }
            DaemonHostEvent::Notice {
                message: Some(message),
                ..
            } if message == "stale" => {
                saw_stale_notice = true;
            }
            DaemonHostEvent::AvailableCommands(cmds) => {
                if cmds.iter().any(|c| c.name == "primary-cmd") {
                    saw_primary_commands = true;
                }
                if cmds.iter().any(|c| c.name == "stale-cmd") {
                    saw_stale_commands = true;
                }
            }
            DaemonHostEvent::UsageUpdate {
                used_tokens: 42, ..
            } => saw_usage = true,
            DaemonHostEvent::ModeUpdated {
                mode: SessionMode::Auto,
            } => saw_mode = true,
            DaemonHostEvent::SessionRewound { turn_index: 1, .. } => saw_rewind = true,
            DaemonHostEvent::PermissionRequest(req) => {
                saw_perm = true;
                req.respond_with_scope(PermissionDecision::Allow, PermissionDecisionScope::Session);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_primary_notice);
    assert!(!saw_stale_notice);
    assert!(saw_primary_commands);
    assert!(!saw_stale_commands);
    assert!(saw_usage);
    assert!(saw_mode);
    assert!(saw_rewind);
    assert!(saw_perm);

    // Wait for PermissionResponse to reach the mock server before dropping it to trigger EOF.
    tokio::time::timeout(
        Duration::from_secs(2),
        daemon.wait_for_recorded(|m, p| {
            m == "__client_response__" && p["outcome"]["optionId"] == "allow_always"
        }),
    )
    .await
    .expect("timed out waiting for permission response");
    drop(daemon);

    let mut saw_disconnect = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        if matches!(ev, DaemonHostEvent::Disconnected(_)) {
            saw_disconnect = true;
            break;
        }
    }
    assert!(saw_disconnect);
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id, None);
}

#[tokio::test]
async fn quit_closes_when_last_client_and_detaches_when_other_clients_remain() {
    // Sole-client interactive `/quit` sends `session/close` with `ifLastClient: true` and returns
    // `detached_session_id: None`.
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            if req.method == SESSION_CLOSE_METHOD {
                send_ok(
                    w,
                    &req,
                    json!({ "closed": true, "detached": false, "remainingClients": 0 }),
                )
                .await;
                return true;
            }
            standard_handler(req, w).await
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect sole");
    assert!(RunnerHost::<TestBackend>::quit_daemon_session(
        &mut res.host
    ));
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id, None);
    assert_eq!(exit.detached_other_clients, 0);
    assert_eq!(exit.detach_notice(), None);
    let recorded = daemon.recorded.lock().expect("lock").clone();
    let close_idx = recorded
        .iter()
        .position(|(m, p)| {
            m == SESSION_CLOSE_METHOD && p["sessionId"] == "s-new" && p["ifLastClient"] == true
        })
        .expect("session/close with ifLastClient: true must be recorded");
    let shutdown_idx = recorded
        .iter()
        .position(|(m, _)| m == "shutdown")
        .expect("shutdown must be recorded after session/close");
    assert!(shutdown_idx > close_idx);
    assert!(!recorded.iter().any(|(m, _)| m == DAEMON_DETACH_METHOD));

    // Multi-client interactive `/quit` reports detached session + remaining clients.
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            if req.method == SESSION_CLOSE_METHOD {
                send_ok(
                    w,
                    &req,
                    json!({ "closed": false, "detached": true, "remainingClients": 2 }),
                )
                .await;
                return true;
            }
            standard_handler(req, w).await
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect shared");
    assert!(RunnerHost::<TestBackend>::quit_daemon_session(
        &mut res.host
    ));
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id.as_deref(), Some("s-new"));
    assert_eq!(exit.detached_other_clients, 2);
    assert_eq!(
        exit.detach_notice().as_deref(),
        Some(
            "[daemon] detached from s-new (2 other clients still attached, re-attach with: ox attach s-new)"
        )
    );
    assert_eq!(
        super::super::DaemonTuiExit {
            detached_session_id: Some("s-new".to_owned()),
            detached_other_clients: 1,
        }
        .detach_notice()
        .as_deref(),
        Some(
            "[daemon] detached from s-new (1 other client still attached, re-attach with: ox attach s-new)"
        )
    );
}

#[tokio::test]
async fn observer_quit_and_interactive_detach_never_send_session_close() {
    // Observer `/quit` detaches without sending `session/close`.
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-live".to_owned(),
            mode: DaemonAttachMode::Observer,
        }),
        None,
        false,
    )
    .await
    .expect("connect observer");
    assert!(RunnerHost::<TestBackend>::quit_daemon_session(
        &mut res.host
    ));
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id.as_deref(), Some("s-live"));
    assert_eq!(exit.detached_other_clients, 0);
    let methods = daemon.methods();
    assert!(methods.contains(&DAEMON_DETACH_METHOD.to_owned()));
    assert!(!methods.contains(&SESSION_CLOSE_METHOD.to_owned()));

    // Interactive `/detach` detaches without sending `session/close`.
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect detach");
    assert!(RunnerHost::<TestBackend>::detach_from_daemon(&mut res.host));
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id.as_deref(), Some("s-new"));
    assert_eq!(exit.detached_other_clients, 0);
    assert_eq!(
        exit.detach_notice().as_deref(),
        Some("[daemon] detached from s-new (re-attach with: ox attach s-new)")
    );
    let methods = daemon.methods();
    assert!(methods.contains(&DAEMON_DETACH_METHOD.to_owned()));
    assert!(!methods.contains(&SESSION_CLOSE_METHOD.to_owned()));
}

#[tokio::test]
async fn handshake_fails_fast_when_initial_model_is_rejected() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => send_ok(w, &req, default_session_payload("s-new")).await,
                "session/set_config_option" => {
                    if let Some(id) = req.id.clone() {
                        _ = write_message(
                            w,
                            &RpcResponse::err(
                                id,
                                RpcError::new(
                                    -32602,
                                    "unknown model `missing-model`: expected one of primary, alt",
                                ),
                            ),
                        )
                        .await;
                    }
                }
                _ => send_ok(w, &req, json!({})).await,
            }
            true
        })
    });
    let client = daemon.connect().await;
    let opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::New,
        initial_model: Some("missing-model".to_owned()),
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let err = DaemonRunnerHost::connect(client, opts, None, false)
        .await
        .err()
        .expect("unknown initial model must fail handshake");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("unknown model `missing-model`: expected one of primary, alt"),
        "expected daemon error detail in handshake failure: {chain}"
    );
}

#[tokio::test]
async fn runtime_model_switch_confirms_on_ok_and_preserves_model_on_error() {
    let daemon = spawn_model_switch_daemon();
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    assert_eq!(res.initial_config.model.as_deref(), Some("primary"));
    assert_eq!(res.initial_config.model_options.len(), 2);
    assert_eq!(res.initial_config.model_options[0].value, "primary");
    assert_eq!(res.initial_config.model_options[1].value, "alt");

    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");

    assert_eq!(
        RunnerHost::<TestBackend>::switch_daemon_model(&mut res.host, "alt"),
        Some(Ok(()))
    );
    let mut saw_config = false;
    let mut saw_result = false;
    let mut saw_meta = false;
    while !(saw_config && saw_result && saw_meta) {
        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for model switch events")
            .expect("daemon event");
        match ev {
            DaemonHostEvent::ConfigOptionsUpdated(update) => {
                assert_eq!(update.model.as_deref(), Some("alt"));
                assert_eq!(update.model_options.len(), 2);
                assert_eq!(update.effort, super::super::EffortUpdate::Clear);
                saw_config = true;
            }
            DaemonHostEvent::ModelSwitchResult(Ok(model)) => {
                assert_eq!(model, "alt");
                saw_result = true;
            }
            DaemonHostEvent::ContextMetadata(_) => saw_meta = true,
            other => panic!("unexpected daemon event during confirmed model switch: {other:?}"),
        }
    }

    assert_eq!(
        RunnerHost::<TestBackend>::switch_daemon_model(&mut res.host, "missing-model"),
        Some(Ok(()))
    );
    let err_ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for model switch error result")
        .expect("daemon event");
    match err_ev {
        DaemonHostEvent::ModelSwitchResult(Err(msg)) => {
            assert!(
                msg.contains("missing-model"),
                "unexpected model switch error message: {msg}"
            );
        }
        other => panic!("expected ModelSwitchResult(Err), got {other:?}"),
    }

    _ = res.host.finish().await;
    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(
                ev,
                DaemonHostEvent::ConfigOptionsUpdated(_) | DaemonHostEvent::ContextMetadata(_)
            ),
            "rejected model switch must not emit config or metadata updates: {ev:?}"
        );
    }
}

#[tokio::test]
async fn daemon_handle_switch_model_does_not_optimistically_mutate_and_guards_unbound_session() {
    let daemon = spawn_model_switch_daemon();
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Pick),
        None,
        false,
    )
    .await
    .expect("connect unbound");
    assert_eq!(
        RunnerHost::<TestBackend>::switch_daemon_model(&mut res.host, "alt"),
        Some(Err("no active daemon session".to_owned()))
    );

    let mut app = App::new("primary").with_daemon_mode(true);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut state =
        crate::runner::state::LoopState::new::<TestBackend, _>((80, 24), &mut app, &res.host);
    let mut ctx = crate::runner::state::LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        host: &mut res.host,
        state: &mut state,
    };
    _ = crate::runner::actions::handle_app_action(
        &mut ctx,
        crate::app::AppAction::SwitchModel("alt".to_owned()),
    )
    .await;
    assert_eq!(app.model(), "primary");
    let err_notice = app
        .notices()
        .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
        .expect("unbound switch error notice");
    assert_eq!(err_notice.severity, crate::notices::NoticeSeverity::Error);
    assert!(err_notice.message.contains("no active daemon session"));
    _ = res.host.finish().await;

    let daemon2 = spawn_model_switch_daemon();
    let client2 = daemon2.connect().await;
    let mut bound = DaemonRunnerHost::connect(
        client2,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect bound");
    let mut app2 = App::new("primary").with_daemon_mode(true);
    let mut state2 =
        crate::runner::state::LoopState::new::<TestBackend, _>((80, 24), &mut app2, &bound.host);
    let mut ctx2 = crate::runner::state::LoopContext {
        terminal: &mut terminal,
        app: &mut app2,
        host: &mut bound.host,
        state: &mut state2,
    };
    _ = crate::runner::actions::handle_app_action(
        &mut ctx2,
        crate::app::AppAction::SwitchModel("alt".to_owned()),
    )
    .await;
    assert_eq!(
        app2.model(),
        "primary",
        "daemon switch_model must not optimistically mutate app.model() before RPC confirmation"
    );
    assert!(
        app2.notices()
            .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
            .is_none(),
        "daemon switch_model must wait for RPC confirmation before emitting a notice"
    );
    _ = bound.host.finish().await;
}

#[tokio::test]
async fn untrusted_option_propagates_to_session_new_load_and_fork_and_omits_when_false() {
    for untrusted in [false, true] {
        for (startup, method) in [
            (DaemonSessionStartup::New, "session/new"),
            (
                DaemonSessionStartup::Resume("s-offline".to_owned()),
                "session/load",
            ),
            (
                DaemonSessionStartup::Fork(Some("s-1".to_owned())),
                SESSION_FORK_METHOD,
            ),
        ] {
            let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
            let client = daemon.connect().await;
            let opts = DaemonTuiOptions {
                cwd: PathBuf::from("/work"),
                startup,
                initial_model: None,
                initial_effort: None,
                initial_mode: None,
                untrusted,
            };
            let res = DaemonRunnerHost::connect(client, opts, None, false)
                .await
                .expect("connect");
            _ = res.host.finish().await;

            let recorded = daemon.recorded.lock().expect("lock");
            let (_, params) = recorded
                .iter()
                .find(|(m, _)| m == method)
                .unwrap_or_else(|| panic!("expected {method} RPC"));
            if untrusted {
                assert_eq!(params.get("untrusted"), Some(&json!(true)), "{method}");
            } else {
                assert!(
                    params.get("untrusted").is_none(),
                    "{method} must omit untrusted when false: {params}"
                );
            }
        }
    }
}

#[tokio::test]
async fn untrusted_option_propagates_to_runtime_fork_side_switch_and_clear_turn() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut opts = default_daemon_opts(DaemonSessionStartup::New);
    opts.untrusted = true;
    let mut res = DaemonRunnerHost::connect(client, opts, None, false)
        .await
        .expect("connect");
    _ = RunnerHost::<TestBackend>::fork_session(&mut res.host, None, ForkPoint::Head, None, false)
        .await
        .expect("fork_session");
    let mut side = RunnerHost::<TestBackend>::start_side_turn(
        &mut res.host,
        Vec::new(),
        "side q".to_owned(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("start_side_turn");
    _ = side.stream.next().await;
    _ = RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-live")
        .await
        .expect("switch_session");
    RunnerHost::<TestBackend>::detach_session(&mut res.host);
    let (_stx, srx) = steering_channel();
    let mut turn = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user("fresh")],
        srx,
        CancellationToken::new(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    _ = turn.next().await;
    _ = res.host.finish().await;

    let recorded = daemon.recorded.lock().expect("lock");
    assert!(
        !recorded.iter().any(|(m, _)| m == DAEMON_ATTACH_METHOD),
        "untrusted client must skip daemon/attach and load via session/load"
    );
    let new_calls: Vec<&Value> = recorded
        .iter()
        .filter(|(m, _)| m == "session/new")
        .map(|(_, p)| p)
        .collect();
    assert_eq!(new_calls.len(), 2);
    assert!(
        new_calls
            .iter()
            .all(|p| p.get("untrusted") == Some(&json!(true)))
    );
    let fork_calls: Vec<&Value> = recorded
        .iter()
        .filter(|(m, _)| m == SESSION_FORK_METHOD)
        .map(|(_, p)| p)
        .collect();
    assert_eq!(fork_calls.len(), 2);
    assert!(
        fork_calls
            .iter()
            .all(|p| p.get("untrusted") == Some(&json!(true)))
    );
    let load_call = recorded
        .iter()
        .find(|(m, _)| m == "session/load")
        .map(|(_, p)| p)
        .expect("expected session/load on switch_session");
    assert_eq!(load_call.get("untrusted"), Some(&json!(true)));
    assert!(
        load_call.get("cwd").is_none(),
        "switch_session session/load must omit cwd so cross-directory live sessions attach cleanly: {load_call}"
    );
}

fn spawn_model_switch_daemon() -> MockDaemon {
    MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => {
                    send_ok(
                        w,
                        &req,
                        json!({
                            "sessionId": "s-models",
                            "modes": { "currentModeId": "manual" },
                            "configOptions": [
                                {
                                    "id": "model",
                                    "currentValue": "primary",
                                    "options": [
                                        { "value": "primary", "name": "primary", "description": "Primary model" },
                                        { "value": "alt", "name": "alt", "description": "Alt model" }
                                    ]
                                },
                                { "id": "thought_level", "currentValue": "high" }
                            ]
                        }),
                    )
                    .await;
                }
                "session/set_config_option" => {
                    let target = req
                        .params
                        .as_ref()
                        .and_then(|p| p["value"].as_str())
                        .unwrap_or_default();
                    if target == "alt" {
                        send_ok(
                            w,
                            &req,
                            json!({
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "currentValue": "alt",
                                        "options": [
                                            { "value": "primary", "name": "primary", "description": "Primary model" },
                                            { "value": "alt", "name": "alt", "description": "Alt model" }
                                        ]
                                    }
                                ]
                            }),
                        )
                        .await;
                    } else if let Some(id) = req.id.clone() {
                        _ = write_message(
                            w,
                            &RpcResponse::err(
                                id,
                                RpcError::new(
                                    -32602,
                                    "unknown model `missing-model`: expected one of primary, alt",
                                ),
                            ),
                        )
                        .await;
                    }
                }
                SESSION_CONTEXT_METADATA_METHOD => {
                    send_ok(
                        w,
                        &req,
                        serde_json::to_value(ox_core::context::AgentContextMetadata::default())
                            .expect("meta"),
                    )
                    .await;
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    })
}

#[tokio::test]
async fn pump_inject_context_sends_rpc_and_surfaces_error_notice() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let daemon = spawn_inject_context_daemon(Arc::clone(&seen));

    let client = daemon.connect().await;
    let opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::New,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let mut res = DaemonRunnerHost::connect(client, opts, None, false)
        .await
        .expect("connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");

    let ok_body = indoc! {"
        $ echo ok
        (exit 0)
        ok"
    };
    let busy_body = indoc! {"
        $ echo busy
        (exit 0)
        busy"
    };
    assert_eq!(
        RunnerHost::<TestBackend>::inject_daemon_context(&mut res.host, ok_body.to_owned()),
        Some(Ok(()))
    );

    // Wait for the marker emitted right after the first RPC succeeds and confirm no spurious
    // `shell.inject` notice was emitted.
    let mut saw_marker = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        match ev {
            DaemonHostEvent::Notice {
                key: Some(ref key), ..
            } if key == "shell.inject" => {
                panic!("unexpected shell.inject notice on successful RPC");
            }
            DaemonHostEvent::Notice {
                message: Some(ref msg),
                ..
            } if msg == "inject-ok-marker" => {
                saw_marker = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_marker, "expected marker after first inject RPC");

    assert_eq!(
        RunnerHost::<TestBackend>::inject_daemon_context(&mut res.host, busy_body.to_owned()),
        Some(Ok(()))
    );

    let mut saw_error_notice = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        if let DaemonHostEvent::Notice {
            key,
            level,
            message: Some(msg),
            ..
        } = ev
            && key.as_deref() == Some("shell.inject")
            && level == "error"
            && msg.contains("cannot inject context while a turn is running")
        {
            saw_error_notice = true;
            break;
        }
    }
    assert!(
        saw_error_notice,
        "expected error notice on inject RPC error"
    );

    let recorded = seen.lock().expect("lock").clone();
    assert_eq!(
        recorded,
        vec![
            ("s-inject".to_owned(), ok_body.to_owned()),
            ("s-inject".to_owned(), busy_body.to_owned()),
        ]
    );

    _ = res.host.finish().await;
}

#[tokio::test]
async fn pump_inject_context_rejects_observer_and_lazy_creates_session_when_unbound() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let daemon = spawn_inject_context_daemon(Arc::clone(&seen));

    // Read-only observer mode rejects locally without sending an RPC.
    let obs_client = daemon.connect().await;
    let obs_opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::Attach {
            session_id: "s-inject".to_owned(),
            mode: DaemonAttachMode::Observer,
        },
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let mut obs = DaemonRunnerHost::connect(obs_client, obs_opts, None, false)
        .await
        .expect("observer connect");
    let err = RunnerHost::<TestBackend>::inject_daemon_context(&mut obs.host, "blocked".to_owned())
        .expect("daemon mode returns Some")
        .expect_err("observer mode must fail");
    assert!(err.contains("read-only observer mode"));
    _ = obs.host.finish().await;
    assert!(
        seen.lock().expect("lock").is_empty(),
        "observer rejection must not send _session/inject_context"
    );

    // Unbound startup (`Pick` / after `/new`) coalesces concurrent injects onto one `session/new`.
    let pick_daemon = spawn_inject_context_daemon(Arc::clone(&seen));
    let pick_client = pick_daemon.connect().await;
    let pick_opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::Pick,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let mut pick = DaemonRunnerHost::connect(pick_client, pick_opts, None, false)
        .await
        .expect("pick connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut pick.host).expect("rx");
    let body_first = indoc! {"
        $ pwd
        (exit 0)
        /work"
    };
    let body_second = indoc! {"
        $ ls
        (exit 0)
        README.md"
    };
    assert_eq!(
        RunnerHost::<TestBackend>::inject_daemon_context(&mut pick.host, body_first.to_owned()),
        Some(Ok(()))
    );
    assert_eq!(
        RunnerHost::<TestBackend>::inject_daemon_context(&mut pick.host, body_second.to_owned()),
        Some(Ok(()))
    );

    let mut bound_sid = None;
    let mut saw_error_after_second = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        match ev {
            DaemonHostEvent::SessionBound { session_id } => bound_sid = Some(session_id),
            DaemonHostEvent::Notice {
                key: Some(ref key),
                level,
                ..
            } if key == "shell.inject" && level == "error" => {
                saw_error_after_second = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(bound_sid.as_deref(), Some("s-inject"));
    assert!(saw_error_after_second);
    assert_eq!(
        *seen.lock().expect("lock"),
        vec![
            ("s-inject".to_owned(), body_first.to_owned()),
            ("s-inject".to_owned(), body_second.to_owned()),
        ]
    );
    assert_eq!(
        pick_daemon
            .methods()
            .iter()
            .filter(|method| method.as_str() == "session/new")
            .count(),
        1,
        "concurrent unbound injects must coalesce onto one session/new RPC"
    );

    _ = pick.host.finish().await;
}

fn spawn_inject_context_daemon(seen: Arc<Mutex<Vec<(String, String)>>>) -> MockDaemon {
    MockDaemon::spawn(move |req, w| {
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => {
                    send_ok(
                        w,
                        &req,
                        json!({
                            "sessionId": "s-inject",
                            "modes": { "currentModeId": "manual" },
                            "configOptions": []
                        }),
                    )
                    .await;
                }
                DAEMON_ATTACH_METHOD => {
                    send_ok(
                        w,
                        &req,
                        json!({
                            "sessionId": "s-inject",
                            "mode": "observer",
                            "state": "idle",
                            "latestSeq": 0,
                            "replayedFrom": "delta",
                            "modes": { "currentModeId": "manual" },
                            "configOptions": []
                        }),
                    )
                    .await;
                }
                SESSION_INJECT_CONTEXT_METHOD => {
                    let params = req.params.clone().unwrap_or(Value::Null);
                    let sid = params["sessionId"].as_str().unwrap_or("").to_owned();
                    let content = params["content"].as_str().unwrap_or("").to_owned();
                    let count = {
                        let mut guard = seen.lock().expect("lock");
                        guard.push((sid.clone(), content));
                        guard.len()
                    };
                    if count == 1 {
                        send_ok(w, &req, json!({ "messageCount": 1 })).await;
                        let marker = RpcNotification::new(
                            "session/update",
                            json!({
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "notice",
                                    "level": "info",
                                    "message": "inject-ok-marker"
                                }
                            }),
                        );
                        _ = write_message(w, &marker).await;
                    } else if let Some(id) = req.id.clone() {
                        _ = write_message(
                            w,
                            &RpcResponse::err(
                                id,
                                RpcError::invalid_request(
                                    "cannot inject context while a turn is running",
                                ),
                            ),
                        )
                        .await;
                    }
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    })
}

#[tokio::test]
async fn runner_host_invoke_daemon_plugin_command_forwards_render_and_parses_view() {
    let daemon = spawn_plugin_command_daemon();
    let client = daemon.connect().await;
    let opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::New,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let mut res = DaemonRunnerHost::connect(client, opts, None, false)
        .await
        .expect("connect");

    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
    let render = json!({ "width": 100, "height": 28 });
    assert!(RunnerHost::<TestBackend>::invoke_daemon_plugin_command(
        &mut res.host,
        DaemonPluginCommandRequest {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: "week".to_owned(),
            render: Some(render.clone()),
            viewport: (104, 30),
            resize_generation: None,
            recursion_depth: 1,
        },
        &bg_tx,
    ));

    let event = tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
        .await
        .expect("plugin command outcome before timeout")
        .expect("bg channel open");
    let BackgroundEvent::PluginCommand(outcome) = event else {
        panic!("expected BackgroundEvent::PluginCommand");
    };
    assert_eq!(outcome.plugin, "ox-plugin-stats");
    assert_eq!(outcome.command, "stats");
    assert_eq!(outcome.args, "week");
    assert_eq!(outcome.viewport, (104, 30));
    assert_eq!(outcome.recursion_depth, 1);
    let view = outcome.parsed_view.expect("parsed CachedPluginView");
    assert_eq!(view.title, "Stats");
    assert_eq!(view.active_filter.as_deref(), Some("week"));
    assert_eq!(view.tabs.len(), 1);
    let output = outcome.result.expect("plugin command output");
    assert_eq!(output.description.as_deref(), Some("Usage Stats"));

    _ = res.host.finish().await;

    let recorded = daemon.recorded.lock().expect("recorded").clone();
    let invoke = recorded
        .iter()
        .find(|(method, _)| method == SESSION_INVOKE_PLUGIN_COMMAND_METHOD)
        .expect("recorded _session/invoke_plugin_command");
    assert_eq!(invoke.1["sessionId"], "s-plugin");
    assert_eq!(invoke.1["plugin"], "ox-plugin-stats");
    assert_eq!(invoke.1["command"], "stats");
    assert_eq!(invoke.1["args"], "week");
    assert_eq!(invoke.1["render"], render);
}

#[tokio::test]
async fn runner_host_invoke_daemon_plugin_command_handles_resize_refresh_error_and_malformed_view()
{
    let daemon = spawn_plugin_command_daemon();
    let client = daemon.connect().await;
    let opts = DaemonTuiOptions {
        cwd: PathBuf::from("/work"),
        startup: DaemonSessionStartup::New,
        initial_model: None,
        initial_effort: None,
        initial_mode: None,
        untrusted: false,
    };
    let mut res = DaemonRunnerHost::connect(client, opts, None, false)
        .await
        .expect("connect");
    let mut daemon_rx =
        RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("daemon_rx");
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();

    // 1. Resize generation + manifest_refreshed triggers a follow-up context_metadata query.
    assert!(RunnerHost::<TestBackend>::invoke_daemon_plugin_command(
        &mut res.host,
        DaemonPluginCommandRequest {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: "refresh".to_owned(),
            render: None,
            viewport: (120, 32),
            resize_generation: Some(9),
            recursion_depth: 0,
        },
        &bg_tx,
    ));
    let BackgroundEvent::PluginCommand(outcome) =
        tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("refresh outcome")
            .expect("channel open")
    else {
        panic!("expected PluginCommand");
    };
    assert_eq!(outcome.resize_generation, Some(9));
    assert!(outcome.result.is_ok());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv()).await,
        Ok(Some(DaemonHostEvent::ContextMetadata(_)))
    ));

    // 2. Malformed view falls back to parsed_view = None while keeping result Ok.
    assert!(RunnerHost::<TestBackend>::invoke_daemon_plugin_command(
        &mut res.host,
        DaemonPluginCommandRequest {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: "bad-view".to_owned(),
            render: None,
            viewport: (104, 30),
            resize_generation: None,
            recursion_depth: 0,
        },
        &bg_tx,
    ));
    let BackgroundEvent::PluginCommand(bad_view) =
        tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("bad view outcome")
            .expect("channel open")
    else {
        panic!("expected PluginCommand");
    };
    assert!(bad_view.result.is_ok());
    assert!(bad_view.parsed_view.is_none());

    // 3. RPC error propagates as Err(PluginError::Protocol(..)).
    assert!(RunnerHost::<TestBackend>::invoke_daemon_plugin_command(
        &mut res.host,
        DaemonPluginCommandRequest {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: "fail".to_owned(),
            render: None,
            viewport: (104, 30),
            resize_generation: None,
            recursion_depth: 0,
        },
        &bg_tx,
    ));
    let BackgroundEvent::PluginCommand(err_outcome) =
        tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("error outcome")
            .expect("channel open")
    else {
        panic!("expected PluginCommand");
    };
    let err = err_outcome.result.expect_err("expected RPC error");
    assert!(err.to_string().contains("boom"), "got: {err}");

    _ = res.host.finish().await;
}

fn spawn_plugin_command_daemon() -> MockDaemon {
    MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => {
                    send_ok(
                        w,
                        &req,
                        json!({
                            "sessionId": "s-plugin",
                            "modes": { "currentModeId": "manual", "availableModes": [] },
                            "configOptions": []
                        }),
                    )
                    .await;
                }
                SESSION_CONTEXT_METADATA_METHOD => {
                    send_ok(
                        w,
                        &req,
                        serde_json::to_value(ox_core::context::AgentContextMetadata::default())
                            .expect("meta"),
                    )
                    .await;
                }
                SESSION_INVOKE_PLUGIN_COMMAND_METHOD => {
                    let args = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("args"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    match args {
                        "fail" => {
                            if let Some(id) = req.id.clone() {
                                _ = write_message(
                                    w,
                                    &RpcResponse::err(id, RpcError::internal_error("boom")),
                                )
                                .await;
                            }
                        }
                        "bad-view" => {
                            send_ok(
                                w,
                                &req,
                                json!({
                                    "mode": "markdown",
                                    "content": "# Fallback",
                                    "view": { "notAValidView": 123 }
                                }),
                            )
                            .await;
                        }
                        "refresh" => {
                            send_ok(
                                w,
                                &req,
                                json!({
                                    "mode": "system",
                                    "content": "Refreshed",
                                    "manifestRefreshed": true
                                }),
                            )
                            .await;
                        }
                        _ => {
                            send_ok(
                                w,
                                &req,
                                json!({
                                    "mode": "markdown",
                                    "content": "# Stats",
                                    "description": "Usage Stats",
                                    "view": {
                                        "title": "Stats",
                                        "active_filter": "week",
                                        "tabs": [{
                                            "id": "overview",
                                            "label": "Overview",
                                            "filterable": true,
                                            "lines": ["tokens: 100"]
                                        }]
                                    }
                                }),
                            )
                            .await;
                        }
                    }
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    })
}

#[tokio::test]
async fn interrupt_turn_cancels_attached_busy_daemon_session_unless_read_only() {
    for (mode, expect_cancel) in [
        (DaemonAttachMode::Interactive, true),
        (DaemonAttachMode::Observer, false),
    ] {
        let daemon = MockDaemon::spawn(move |req, w| {
            Box::pin(async move {
                if req.method == DAEMON_ATTACH_METHOD {
                    let mode_str = if mode == DaemonAttachMode::Observer {
                        "observer"
                    } else {
                        "interactive"
                    };
                    send_ok(
                        w,
                        &req,
                        json!({
                            "sessionId": "s-busy",
                            "mode": mode_str,
                            "state": "running",
                            "latestSeq": 1,
                            "replayedFrom": "snapshot",
                            "modes": { "currentModeId": "auto" },
                            "configOptions": []
                        }),
                    )
                    .await;
                    return true;
                }
                standard_handler(req, w).await
            })
        });
        let client = daemon.connect().await;
        let mut res = DaemonRunnerHost::connect(
            client,
            default_daemon_opts(DaemonSessionStartup::Attach {
                session_id: "s-busy".to_owned(),
                mode,
            }),
            None,
            false,
        )
        .await
        .expect("connect");

        let mut app = App::new(TEST_MODEL)
            .with_daemon_mode(true)
            .with_read_only(res.initial_read_only);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &res.host);
        let mut ctx = LoopContext {
            terminal: &mut terminal,
            app: &mut app,
            state: &mut state,
            host: &mut res.host,
        };

        _ = handle_app_action(&mut ctx, AppAction::InterruptTurn)
            .await
            .expect("interrupt");
        _ = res.host.finish().await;

        let cancel_sent = daemon
            .recorded
            .lock()
            .expect("lock")
            .iter()
            .any(|(m, p)| m == "session/cancel" && p["sessionId"] == "s-busy");
        assert_eq!(cancel_sent, expect_cancel, "mode={mode:?}");
    }
}

#[tokio::test]
async fn clear_action_under_no_session_detaches_daemon_session() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    app.set_session_id("s-new");
    app.append_replayed_user_chunk(
        ContentBlock::Text {
            text: "hello".to_owned(),
            citations: Vec::new(),
        },
        None,
        false,
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &res.host);
    let mut ctx = LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut res.host,
    };

    _ = handle_app_action(&mut ctx, AppAction::Clear)
        .await
        .expect("clear");

    assert!(app.session_id().is_none());
    assert_eq!(app.messages(), []);

    let (_steer_tx, steer_rx) = steering_channel();
    let mut stream = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user("after clear")],
        steer_rx,
        CancellationToken::new(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    while let Some(ev) = stream.next().await {
        if matches!(ev, AgentEvent::Done { .. }) {
            break;
        }
    }

    let new_session_count = daemon
        .methods()
        .iter()
        .filter(|m| m.as_str() == "session/new")
        .count();
    assert_eq!(new_session_count, 2, "methods: {:?}", daemon.methods());
    let detached_before_finish = daemon
        .recorded
        .lock()
        .expect("lock")
        .iter()
        .any(|(m, p)| m == DAEMON_DETACH_METHOD && p["sessionId"] == "s-new");
    assert!(detached_before_finish, "methods: {:?}", daemon.methods());

    let mut ctx = LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut res.host,
    };
    _ = handle_app_action(&mut ctx, AppAction::Clear)
        .await
        .expect("second clear");
    let exit = res.host.finish().await;
    assert_eq!(exit.detached_session_id, None);
}

#[tokio::test]
async fn lazy_session_new_emits_config_options_and_queries_context_metadata() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Pick),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut daemon_rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).unwrap();

    let (_steer_tx, steer_rx) = steering_channel();
    let mut stream = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user("hi")],
        steer_rx,
        CancellationToken::new(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    while let Some(ev) = stream.next().await {
        if matches!(ev, AgentEvent::Done { .. }) {
            break;
        }
    }

    let mut bound = None;
    let mut config = None;
    let mut got_metadata = false;
    while bound.is_none() || config.is_none() || !got_metadata {
        let ev = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
            .await
            .expect("daemon event timeout")
            .expect("daemon channel open");
        match ev {
            DaemonHostEvent::SessionBound { session_id } => bound = Some(session_id),
            DaemonHostEvent::ConfigOptionsUpdated(update) => config = Some(update),
            DaemonHostEvent::ContextMetadata(_) => got_metadata = true,
            _ => {}
        }
    }

    assert_eq!(bound.as_deref(), Some("s-new"));
    let cfg = config.expect("config");
    assert_eq!(cfg.mode, Some(SessionMode::Plan));
    assert_eq!(cfg.model.as_deref(), Some("mock-model"));
    assert_eq!(cfg.effort, EffortUpdate::Set(ReasoningEffort::High));
    assert!(got_metadata);

    _ = res.host.finish().await;
    assert!(
        daemon
            .methods()
            .contains(&SESSION_CONTEXT_METADATA_METHOD.to_owned())
    );
}

#[tokio::test]
async fn lazy_side_fork_binds_session_id_so_followup_reuses_fork() {
    let (daemon, mut host, app) = connect_with_forked_side_chat(true).await;

    let bound_sid = app
        .side_chat()
        .and_then(|side| side.session_id.clone())
        .expect("side session id bound");
    assert_eq!(bound_sid, "s-side-fork");

    let mut second = RunnerHost::<TestBackend>::start_side_turn(
        &mut host,
        Vec::new(),
        "second".to_owned(),
        Some(bound_sid),
        CancellationToken::new(),
    )
    .await
    .expect("second side turn");
    while let Some(ev) = second.stream.next().await {
        if matches!(ev, AgentEvent::Done { .. }) {
            break;
        }
    }

    _ = host.finish().await;

    let fork_count = daemon
        .methods()
        .iter()
        .filter(|m| m.as_str() == SESSION_FORK_METHOD)
        .count();
    assert_eq!(fork_count, 1, "methods: {:?}", daemon.methods());
}

#[tokio::test]
async fn side_close_sends_session_close_if_last_client_for_forked_side_session() {
    for apply_bound_event in [true, false] {
        let (daemon, mut host, mut app) = connect_with_forked_side_chat(apply_bound_event).await;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");
        let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &host);

        let side_id = app.close_side_chat();
        assert_eq!(
            side_id.as_deref(),
            apply_bound_event.then_some("s-side-fork")
        );
        let mut ctx = LoopContext {
            terminal: &mut terminal,
            app: &mut app,
            state: &mut state,
            host: &mut host,
        };
        _ = handle_app_action(
            &mut ctx,
            AppAction::CloseSideChat {
                session_id: side_id,
            },
        )
        .await
        .expect("close side chat");

        _ = host.finish().await;

        let recorded = daemon.recorded.lock().expect("lock");
        let close_count = recorded
            .iter()
            .filter(|(m, p)| {
                m == SESSION_CLOSE_METHOD
                    && p["sessionId"] == "s-side-fork"
                    && p["ifLastClient"] == true
            })
            .count();
        assert_eq!(
            close_count, 1,
            "apply_bound_event={apply_bound_event}: expected 1 session/close for s-side-fork, got: {recorded:?}"
        );
    }
}

#[tokio::test]
async fn cancelled_lazy_side_fork_closes_forked_session_without_leaking() {
    let (fork_seen_tx, fork_seen_rx) = tokio::sync::oneshot::channel();
    let (release_fork_tx, release_fork_rx) = tokio::sync::oneshot::channel();
    let (close_seen_tx, close_seen_rx) = tokio::sync::oneshot::channel();
    let fork_seen_tx = Arc::new(Mutex::new(Some(fork_seen_tx)));
    let release_fork_rx = Arc::new(tokio::sync::Mutex::new(Some(release_fork_rx)));
    let close_seen_tx = Arc::new(Mutex::new(Some(close_seen_tx)));

    let daemon = MockDaemon::spawn(move |req, w| {
        let fork_seen_tx = Arc::clone(&fork_seen_tx);
        let release_fork_rx = Arc::clone(&release_fork_rx);
        let close_seen_tx = Arc::clone(&close_seen_tx);
        Box::pin(async move {
            if req.method == SESSION_FORK_METHOD {
                if let Some(tx) = fork_seen_tx.lock().expect("lock").take() {
                    _ = tx.send(());
                }
                let rx = release_fork_rx.lock().await.take();
                if let Some(rx) = rx {
                    _ = rx.await;
                }
                send_ok(w, &req, default_session_payload("s-side-cancelled")).await;
                return true;
            }
            if req.method == SESSION_CLOSE_METHOD {
                if let Some(tx) = close_seen_tx.lock().expect("lock").take() {
                    _ = tx.send(req.params.clone().unwrap_or(Value::Null));
                }
                send_ok(
                    w,
                    &req,
                    json!({ "closed": true, "detached": false, "remainingClients": 0 }),
                )
                .await;
                return true;
            }
            standard_handler(req, w).await
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let side_run = RunnerHost::<TestBackend>::start_side_turn(
        &mut res.host,
        Vec::new(),
        "aborted".to_owned(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("start side turn");
    tokio::time::timeout(Duration::from_secs(2), fork_seen_rx)
        .await
        .expect("fork request timeout")
        .expect("fork seen");
    drop(side_run);
    _ = release_fork_tx.send(());

    let close_params = tokio::time::timeout(Duration::from_secs(2), close_seen_rx)
        .await
        .expect("session/close timeout")
        .expect("session/close received");
    assert_eq!(close_params["sessionId"], "s-side-cancelled");
    assert_eq!(close_params["ifLastClient"], true);

    _ = res.host.finish().await;
}

#[tokio::test]
async fn quit_with_open_side_chat_closes_side_and_primary_sessions() {
    for apply_bound_event in [true, false] {
        let (daemon, mut host, mut app) = connect_with_forked_side_chat(apply_bound_event).await;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");
        let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &host);

        let mut ctx = LoopContext {
            terminal: &mut terminal,
            app: &mut app,
            state: &mut state,
            host: &mut host,
        };
        _ = handle_app_action(&mut ctx, AppAction::Quit)
            .await
            .expect("quit");

        _ = host.finish().await;

        let recorded = daemon.recorded.lock().expect("lock");
        for sid in ["s-side-fork", "s-new"] {
            let count = recorded
                .iter()
                .filter(|(m, p)| {
                    m == SESSION_CLOSE_METHOD && p["sessionId"] == sid && p["ifLastClient"] == true
                })
                .count();
            assert_eq!(
                count, 1,
                "apply_bound_event={apply_bound_event}: expected 1 session/close for {sid}, got: {recorded:?}"
            );
        }
    }
}

#[tokio::test]
async fn observer_close_side_session_does_not_send_session_close() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-live".to_owned(),
            mode: DaemonAttachMode::Observer,
        }),
        None,
        false,
    )
    .await
    .expect("connect observer");

    RunnerHost::<TestBackend>::close_side_session(&mut res.host, Some("s-side-fork"));
    _ = res.host.finish().await;

    assert!(
        !daemon.methods().contains(&SESSION_CLOSE_METHOD.to_owned()),
        "observer must not send session/close, got: {:?}",
        daemon.methods()
    );
}

async fn connect_with_forked_side_chat(
    apply_bound_event: bool,
) -> (MockDaemon, DaemonRunnerHost, App) {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut daemon_rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).unwrap();

    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    app.open_side_chat(None, "Side".to_owned(), Vec::new(), 0);

    let mut turn = RunnerHost::<TestBackend>::start_side_turn(
        &mut res.host,
        Vec::new(),
        "first".to_owned(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("first side turn");
    while let Some(ev) = turn.stream.next().await {
        if matches!(ev, AgentEvent::Done { .. }) {
            break;
        }
    }

    if apply_bound_event {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
                .await
                .expect("side bound timeout")
                .expect("daemon channel open");
            let is_bound = matches!(ev, DaemonHostEvent::SideSessionBound { .. });
            _ = apply_daemon_host_event(ev, &mut app);
            if is_bound {
                break;
            }
        }
    }

    (daemon, res.host, app)
}

#[tokio::test]
async fn daemon_session_with_auto_mode_allows_command_and_shift_tab_roundtrip() {
    let (daemon, mut host, mut app) = connect_session_with_modes("s-auto", "auto", true).await;
    assert_eq!(app.session_mode(), SessionMode::Auto);
    assert!(app.has_permission_classifier());

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");
    let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &host);

    let to_manual = submit_slash_command(&mut app, "/mode manual").expect("/mode manual action");
    assert_eq!(to_manual, AppAction::SetSessionMode(SessionMode::Manual));
    dispatch_action(&mut terminal, &mut app, &mut state, &mut host, to_manual).await;
    assert_eq!(app.session_mode(), SessionMode::Manual);

    let back_to_auto = submit_slash_command(&mut app, "/mode auto").expect("/mode auto action");
    assert_eq!(back_to_auto, AppAction::SetSessionMode(SessionMode::Auto));
    dispatch_action(&mut terminal, &mut app, &mut state, &mut host, back_to_auto).await;
    assert_eq!(app.session_mode(), SessionMode::Auto);

    for expected in [
        SessionMode::Plan,
        SessionMode::Manual,
        SessionMode::Yolo,
        SessionMode::Auto,
    ] {
        let action = app
            .handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
            .expect("shift-tab action");
        assert_eq!(action, AppAction::SetSessionMode(expected));
        dispatch_action(&mut terminal, &mut app, &mut state, &mut host, action).await;
        assert_eq!(app.session_mode(), expected);
    }

    _ = host.finish().await;

    assert_eq!(
        recorded_set_modes(&daemon),
        vec!["manual", "auto", "plan", "manual", "yolo", "auto"]
    );
}

#[tokio::test]
async fn daemon_session_without_auto_mode_rejects_auto_and_skips_on_shift_tab() {
    let (daemon, mut host, mut app) =
        connect_session_with_modes("s-no-auto", "manual", false).await;
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert!(!app.has_permission_classifier());

    assert_eq!(submit_slash_command(&mut app, "/mode auto"), None);
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert!(
        app.notices()
            .iter()
            .any(|notice| notice.message.contains("permission classifier")),
        "expected classifier unavailable notice, got: {:?}",
        app.notices()
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");
    let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &host);
    for expected in [SessionMode::Plan, SessionMode::Yolo, SessionMode::Manual] {
        let action = app
            .handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
            .expect("shift-tab action");
        assert_eq!(action, AppAction::SetSessionMode(expected));
        dispatch_action(&mut terminal, &mut app, &mut state, &mut host, action).await;
    }

    _ = host.finish().await;

    assert_eq!(recorded_set_modes(&daemon), vec!["plan", "yolo", "manual"]);
}

#[tokio::test]
async fn daemon_attach_session_switch_and_config_update_sync_permission_classifier() {
    let daemon = spawn_classifier_switch_daemon();
    let client = daemon.connect().await;
    let handshake = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-with-guard".to_owned(),
            mode: DaemonAttachMode::Interactive,
        }),
        None,
        false,
    )
    .await
    .expect("attach");

    let mut app = App::new(TEST_MODEL);
    let mut host = apply_daemon_handshake(handshake, &mut app, false);
    let mut daemon_rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut host).unwrap();

    assert!(app.has_permission_classifier());
    assert_eq!(app.session_mode(), SessionMode::Auto);

    drain_daemon_events_until(&mut daemon_rx, &mut app, |ev| {
        matches!(ev, DaemonHostEvent::ReplayComplete { .. })
    })
    .await;

    _ = RunnerHost::<TestBackend>::switch_session(&mut host, "s-no-guard")
        .await
        .expect("switch to s-no-guard");
    drain_daemon_events_until(&mut daemon_rx, &mut app, |ev| {
        matches!(ev, DaemonHostEvent::ReplayComplete { .. })
    })
    .await;

    assert!(!app.has_permission_classifier());
    assert_eq!(app.session_mode(), SessionMode::Manual);
    assert_eq!(submit_slash_command(&mut app, "/mode auto"), None);

    RunnerHost::<TestBackend>::set_session_mode(&mut host, SessionMode::Plan);
    drain_daemon_events_until(&mut daemon_rx, &mut app, |ev| {
        matches!(ev, DaemonHostEvent::ConfigOptionsUpdated(_))
    })
    .await;

    assert!(app.has_permission_classifier());
    assert_eq!(
        submit_slash_command(&mut app, "/mode auto"),
        Some(AppAction::SetSessionMode(SessionMode::Auto))
    );

    _ = host.finish().await;
}

async fn connect_session_with_modes(
    session_id: &'static str,
    current_mode: &'static str,
    include_auto: bool,
) -> (MockDaemon, DaemonRunnerHost, App) {
    let daemon = MockDaemon::spawn(move |req, w| {
        Box::pin(async move {
            if req.method == "session/new" {
                send_ok(
                    w,
                    &req,
                    json!({
                        "sessionId": session_id,
                        "modes": modes_payload(current_mode, include_auto),
                        "configOptions": [{ "id": "model", "currentValue": "mock-model" }]
                    }),
                )
                .await;
                return true;
            }
            standard_handler(req, w).await
        })
    });
    let client = daemon.connect().await;
    let handshake = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let mut app = App::new(TEST_MODEL);
    let host = apply_daemon_handshake(handshake, &mut app, false);
    (daemon, host, app)
}

async fn dispatch_action(
    terminal: &mut Terminal<TestBackend>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut DaemonRunnerHost,
    action: AppAction,
) {
    let mut ctx = LoopContext {
        terminal,
        app,
        state,
        host,
    };
    _ = handle_app_action(&mut ctx, action)
        .await
        .expect("handle_app_action");
}

fn recorded_set_modes(daemon: &MockDaemon) -> Vec<String> {
    daemon
        .recorded
        .lock()
        .expect("lock")
        .iter()
        .filter(|(m, _)| m == "session/set_mode")
        .filter_map(|(_, p)| p.get("modeId").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn submit_slash_command(app: &mut App, command: &str) -> Option<AppAction> {
    for ch in command.chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
}

fn modes_payload(current_mode: &str, include_auto: bool) -> Value {
    let mut available = vec![
        json!({ "id": "manual", "name": "Manual", "description": "Manual approval" }),
        json!({ "id": "plan", "name": "Plan", "description": "Read-only planning" }),
        json!({ "id": "yolo", "name": "Yolo", "description": "Allow all tools" }),
    ];
    if include_auto {
        available.insert(
            1,
            json!({ "id": "auto", "name": "Auto", "description": "Classifier-gated auto" }),
        );
    }
    json!({
        "currentModeId": current_mode,
        "availableModes": available,
    })
}

async fn drain_daemon_events_until(
    daemon_rx: &mut mpsc::UnboundedReceiver<DaemonHostEvent>,
    app: &mut App,
    mut predicate: impl FnMut(&DaemonHostEvent) -> bool,
) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
            .await
            .expect("daemon event timeout")
            .expect("daemon channel open");
        let done = predicate(&ev);
        _ = apply_daemon_host_event(ev, app);
        if done {
            break;
        }
    }
}

fn spawn_classifier_switch_daemon() -> MockDaemon {
    MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            if req.method == DAEMON_ATTACH_METHOD {
                let sid = req
                    .params
                    .as_ref()
                    .and_then(|p| p["sessionId"].as_str())
                    .unwrap_or("");
                let has_auto = sid == "s-with-guard";
                let current_mode = if has_auto { "auto" } else { "manual" };
                send_ok(
                    w,
                    &req,
                    json!({
                        "sessionId": sid,
                        "mode": "interactive",
                        "state": "idle",
                        "latestSeq": 1,
                        "replayedFrom": "snapshot",
                        "modes": modes_payload(current_mode, has_auto),
                        "configOptions": [{ "id": "model", "currentValue": "mock-model" }]
                    }),
                )
                .await;
                return true;
            }
            if req.method == "session/set_mode" {
                let sid = req
                    .params
                    .as_ref()
                    .and_then(|p| p["sessionId"].as_str())
                    .unwrap_or("s-no-guard");
                send_ok(w, &req, json!({})).await;
                if sid == "s-no-guard" {
                    send_update(
                        w,
                        sid,
                        json!({
                            "sessionUpdate": "config_option_update",
                            "configOptions": [{
                                "id": "mode",
                                "currentValue": "plan",
                                "options": [
                                    { "value": "manual", "name": "Manual" },
                                    { "value": "auto", "name": "Auto" },
                                    { "value": "plan", "name": "Plan" },
                                    { "value": "yolo", "name": "Yolo" }
                                ]
                            }]
                        }),
                    )
                    .await;
                }
                return true;
            }
            standard_handler(req, w).await
        })
    })
}

fn spawn_steering_pump_daemon(seen: Arc<Mutex<Vec<Value>>>) -> MockDaemon {
    let pop_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    MockDaemon::spawn(move |req, w| {
        let seen = Arc::clone(&seen);
        let pop_count = Arc::clone(&pop_count);
        Box::pin(async move {
            if req.method == SESSION_STEERING_METHOD {
                let params = req.params.clone().unwrap_or(Value::Null);
                seen.lock().expect("lock").push(params.clone());
                match params["action"].as_str() {
                    Some("pop_last") => {
                        let n = pop_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let res = if n == 0 {
                            json!({
                                "message": {
                                    "content": [
                                        { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
                                        { "type": "text", "text": "recalled" }
                                    ]
                                }
                            })
                        } else {
                            json!({ "message": null })
                        };
                        send_ok(w, &req, res).await;
                    }
                    Some("promote") => {
                        send_ok(w, &req, json!({ "promoted": true })).await;
                        send_update(
                            w,
                            "s-other",
                            json!({
                                "sessionUpdate": "steering_queue_update",
                                "pending": [{ "mode": "queue", "content": [{ "type": "text", "text": "wrong" }] }]
                            }),
                        )
                        .await;
                        send_update(
                            w,
                            "s-new",
                            json!({
                                "sessionUpdate": "steering_queue_update",
                                "pending": [{ "mode": "interrupt", "content": [{ "type": "text", "text": "kept" }] }]
                            }),
                        )
                        .await;
                    }
                    _ => send_ok(w, &req, json!({})).await,
                }
                return true;
            }
            standard_handler(req, w).await
        })
    })
}

#[tokio::test]
async fn pump_steering_queue_recall_promote_and_observer_guards() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let daemon = spawn_steering_pump_daemon(Arc::clone(&seen));
    let client = DaemonClient::connect(&daemon.socket_path)
        .await
        .expect("connect");
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("handshake");
    let mut daemon_rx =
        <DaemonRunnerHost as RunnerHost<TestBackend>>::take_daemon_event_rx(&mut res.host)
            .expect("daemon_rx");
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &res.host);

    let mut ctx = LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut res.host,
    };
    let submit = AppAction::Submit {
        content: vec![ContentBlock::Text {
            text: "go".to_owned(),
            citations: Vec::new(),
        }],
        context_tags: Vec::new(),
        display_content: None,
    };
    _ = handle_app_action(&mut ctx, submit).await.expect("submit");
    assert!(ctx.state.active_turn.steering.is_none());

    _ = handle_app_action(&mut ctx, AppAction::RecallPendingSteering)
        .await
        .expect("recall 1");
    let recalled = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
        .await
        .expect("recalled event")
        .expect("some");
    let DaemonHostEvent::SteeringRecalled { message } = recalled else {
        panic!("expected SteeringRecalled, got {recalled:?}");
    };
    assert_eq!(
        message.content(),
        vec![
            ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: None,
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".to_owned(),
                },
            },
            ContentBlock::Text {
                text: "recalled".to_owned(),
                citations: Vec::new(),
            },
        ]
    );

    _ = handle_app_action(&mut ctx, AppAction::RecallPendingSteering)
        .await
        .expect("recall 2");
    _ = handle_app_action(&mut ctx, AppAction::PromotePendingSteering)
        .await
        .expect("promote");
    let queued = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
        .await
        .expect("queue update")
        .expect("some");
    let DaemonHostEvent::SteeringQueueUpdated { pending } = queued else {
        panic!("expected SteeringQueueUpdated, got {queued:?}");
    };
    assert_eq!(pending, vec![SteeringMessage::text("kept")]);

    let obs_daemon = spawn_steering_pump_daemon(Arc::clone(&seen));
    let obs_client = obs_daemon.connect().await;
    let mut obs_res = DaemonRunnerHost::connect(
        obs_client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-new".to_owned(),
            mode: DaemonAttachMode::Observer,
        }),
        None,
        false,
    )
    .await
    .expect("observer handshake");
    let count_before = seen.lock().expect("lock").len();
    <DaemonRunnerHost as RunnerHost<TestBackend>>::recall_daemon_steering(&mut obs_res.host);
    <DaemonRunnerHost as RunnerHost<TestBackend>>::promote_daemon_steering(&mut obs_res.host);
    _ = obs_res.host.finish().await;
    assert_eq!(seen.lock().expect("lock").len(), count_before);

    _ = res.host.finish().await;
}

#[tokio::test]
async fn pump_emits_warn_notice_when_steering_promote_rpc_fails() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            if req.method == SESSION_STEERING_METHOD
                && req.params.as_ref().and_then(|p| p["action"].as_str()) == Some("promote")
            {
                send_err(w, &req, "no active turn").await;
                return true;
            }
            standard_handler(req, w).await
        })
    });
    let client = DaemonClient::connect(&daemon.socket_path)
        .await
        .expect("connect");
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("handshake");
    let mut daemon_rx =
        <DaemonRunnerHost as RunnerHost<TestBackend>>::take_daemon_event_rx(&mut res.host)
            .expect("daemon_rx");
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut state = LoopState::new::<TestBackend, _>((80, 24), &mut app, &res.host);

    let mut ctx = LoopContext {
        terminal: &mut terminal,
        app: &mut app,
        state: &mut state,
        host: &mut res.host,
    };
    _ = handle_app_action(&mut ctx, AppAction::PromotePendingSteering)
        .await
        .expect("promote action");

    let event = tokio::time::timeout(Duration::from_secs(2), daemon_rx.recv())
        .await
        .expect("notice event")
        .expect("some");
    assert!(matches!(
        &event,
        DaemonHostEvent::Notice {
            key: None,
            level,
            message: Some(msg),
            started_at_ms: None,
        } if level == "warn" && msg == "Could not send queued steering: no active turn"
    ));

    _ = apply_daemon_host_event(event, &mut app);
    let notice = app.notices().primary().expect("promote error toast");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        notice.message,
        "Could not send queued steering: no active turn"
    );
    assert!(
        app.prune_expired_notices(Instant::now() + DEFAULT_TOAST_DURATION + Duration::from_secs(1))
    );
    assert!(app.notices().primary().is_none());

    _ = res.host.finish().await;
}

#[tokio::test]
async fn pump_emits_turn_complete_for_out_of_band_primary_turn_and_clears_busy() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => send_ok(w, &req, default_session_payload("s-primary")).await,
                SESSION_CONTEXT_METADATA_METHOD => {
                    send_ok(w, &req, json!({})).await;
                    send_update(w, "s-other", json!({ "sessionUpdate": "turn_complete" })).await;
                    send_update(
                        w,
                        "s-primary",
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "daemon turn reply" }
                        }),
                    )
                    .await;
                    send_update(w, "s-primary", json!({ "sessionUpdate": "turn_complete" })).await;
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    });

    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);

    let mut saw_text = false;
    let mut saw_turn_complete = false;
    while !saw_turn_complete {
        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("daemon event timeout")
            .expect("daemon event");
        match &ev {
            DaemonHostEvent::OutOfBandAgentEvent {
                event: AgentEvent::TextDelta(text),
            } if text == "daemon turn reply" => {
                saw_text = true;
            }
            DaemonHostEvent::TurnComplete => {
                assert!(
                    saw_text,
                    "TurnComplete from non-primary session must be filtered before primary text"
                );
                assert!(
                    app.is_busy(),
                    "app must be busy from out-of-band chunks before TurnComplete is applied"
                );
                saw_turn_complete = true;
            }
            _ => {}
        }
        _ = apply_daemon_host_event(ev, &mut app);
    }

    assert!(
        !app.is_busy(),
        "TurnComplete must clear busy status to Idle"
    );
    _ = res.host.finish().await;
}

#[tokio::test]
async fn pump_suppresses_turn_complete_during_active_foreground_prompt() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => send_ok(w, &req, default_session_payload("s-primary")).await,
                SESSION_CONTEXT_METADATA_METHOD => send_ok(w, &req, json!({})).await,
                "session/prompt" => {
                    send_update(
                        w,
                        "s-primary",
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "fg reply" }
                        }),
                    )
                    .await;
                    send_update(w, "s-primary", json!({ "sessionUpdate": "turn_complete" })).await;
                    send_ok(w, &req, json!({ "stopReason": "end_turn" })).await;
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    });

    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");

    let (_stx, srx) = steering_channel();
    let mut stream = RunnerHost::<TestBackend>::start_turn(
        &mut res.host,
        vec![Message::user("foreground prompt")],
        srx,
        CancellationToken::new(),
        DetachHandle::new(),
        SteeringOrigin::User,
    );
    let mut saw_fg_reply = false;
    while let Some(ev) = stream.next().await {
        if matches!(ev, AgentEvent::TextDelta(ref t) if t == "fg reply") {
            saw_fg_reply = true;
        }
    }
    assert!(saw_fg_reply);

    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(ev, DaemonHostEvent::TurnComplete),
            "TurnComplete emitted during an active foreground prompt must be suppressed"
        );
    }

    _ = res.host.finish().await;
}

#[tokio::test]
async fn daemon_set_max_parallel_tool_calls_sends_config_option_and_updates_app() {
    let seen_values = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen_clone = Arc::clone(&seen_values);
    let daemon = MockDaemon::spawn(move |req, w| {
        let seen = Arc::clone(&seen_clone);
        Box::pin(async move {
            match req.method.as_str() {
                "initialize" => send_ok(w, &req, json!({ "protocolVersion": 1 })).await,
                "session/new" => send_ok(w, &req, default_session_payload("s-conc")).await,
                SESSION_CONTEXT_METADATA_METHOD => send_ok(w, &req, json!({})).await,
                "session/set_config_option" => {
                    let params = req.params.as_ref().expect("params");
                    let config_id = params["configId"].as_str().unwrap_or_default().to_owned();
                    let value = params["value"].as_str().unwrap_or_default().to_owned();
                    seen.lock()
                        .expect("lock seen")
                        .push((config_id.clone(), value.clone()));
                    send_ok(
                        w,
                        &req,
                        json!({
                            "configOptions": [
                                { "id": "max_parallel_tool_calls", "currentValue": value }
                            ]
                        }),
                    )
                    .await;
                }
                "shutdown" => {
                    send_ok(w, &req, json!({ "ok": true })).await;
                    return false;
                }
                _ => send_ok(w, &req, json!({ "ok": true })).await,
            }
            true
        })
    });

    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");
    let mut rx = RunnerHost::<TestBackend>::take_daemon_event_rx(&mut res.host).expect("rx");

    RunnerHost::<TestBackend>::set_max_parallel_tool_calls(&mut res.host, Some(4));
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for config update")
        .expect("daemon event");
    assert!(matches!(
        ev,
        DaemonHostEvent::ConfigOptionsUpdated(update)
            if update.max_parallel_tool_calls == super::super::ConcurrencyUpdate::Limit(4)
    ));

    RunnerHost::<TestBackend>::set_max_parallel_tool_calls(&mut res.host, None);
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for unlimited config update")
        .expect("daemon event");
    assert!(matches!(
        ev,
        DaemonHostEvent::ConfigOptionsUpdated(update)
            if update.max_parallel_tool_calls == super::super::ConcurrencyUpdate::Unlimited
    ));

    _ = res.host.finish().await;
    assert_eq!(
        *seen_values.lock().expect("lock seen"),
        vec![
            ("max_parallel_tool_calls".to_owned(), "4".to_owned()),
            ("max_parallel_tool_calls".to_owned(), "unlimited".to_owned()),
        ]
    );

    let ro_daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let ro_client = ro_daemon.connect().await;
    let mut ro_res = DaemonRunnerHost::connect(
        ro_client,
        default_daemon_opts(DaemonSessionStartup::Attach {
            session_id: "s-ro".to_owned(),
            mode: DaemonAttachMode::Observer,
        }),
        None,
        false,
    )
    .await
    .expect("connect observer");
    assert!(ro_res.initial_read_only);
    RunnerHost::<TestBackend>::set_max_parallel_tool_calls(&mut ro_res.host, Some(2));
    _ = ro_res.host.finish().await;
    assert!(
        !ro_daemon
            .methods()
            .iter()
            .any(|method| method == "session/set_config_option"),
        "read-only daemon host must not send session/set_config_option"
    );
}

#[tokio::test]
async fn fork_session_forwards_non_head_fork_point_and_omits_head() {
    let daemon = MockDaemon::spawn(|req, w| Box::pin(standard_handler(req, w)));
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let head_fork = RunnerHost::<TestBackend>::fork_session(
        &mut res.host,
        None,
        ForkPoint::Head,
        Some("head"),
        false,
    )
    .await
    .expect("head fork_session")
    .expect("head forked session");
    assert_eq!(head_fork.record.id, "s-forked");

    let turn_fork = RunnerHost::<TestBackend>::fork_session(
        &mut res.host,
        None,
        ForkPoint::ActiveUserTurn(2),
        Some("branched"),
        false,
    )
    .await
    .expect("turn fork_session")
    .expect("turn forked session");
    assert_eq!(turn_fork.record.id, "s-forked");

    _ = res.host.finish().await;

    let recorded = daemon.recorded.lock().expect("lock");
    let fork_calls: Vec<&Value> = recorded
        .iter()
        .filter(|(m, _)| m == SESSION_FORK_METHOD)
        .map(|(_, p)| p)
        .collect();
    assert_eq!(fork_calls.len(), 2);
    assert!(
        fork_calls[0].get("forkPoint").is_none(),
        "ForkPoint::Head must omit forkPoint on the wire: {}",
        fork_calls[0]
    );
    assert_eq!(
        fork_calls[1]["forkPoint"],
        json!({ "kind": "activeUserTurn", "turnIndex": 2 })
    );
}

#[tokio::test]
async fn successful_switch_detaches_previous_session_after_attach_or_load() {
    for fallback_to_load in [false, true] {
        let daemon = MockDaemon::spawn(move |req, w| {
            Box::pin(async move {
                if fallback_to_load && req.method == DAEMON_ATTACH_METHOD {
                    send_err(w, &req, "not live").await;
                    return true;
                }
                standard_handler(req, w).await
            })
        });
        let client = daemon.connect().await;
        let mut res = DaemonRunnerHost::connect(
            client,
            default_daemon_opts(DaemonSessionStartup::New),
            None,
            false,
        )
        .await
        .expect("connect");

        RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-target")
            .await
            .expect("switch_session");
        assert_eq!(res.host.current_session_id().as_deref(), Some("s-target"));

        _ = res.host.finish().await;

        let recorded = daemon.recorded.lock().expect("lock");
        let switch_method = if fallback_to_load {
            "session/load"
        } else {
            DAEMON_ATTACH_METHOD
        };
        let switch_pos = recorded
            .iter()
            .position(|(m, p)| m == switch_method && p["sessionId"] == "s-target")
            .expect("switch RPC recorded");
        let detach_pos = recorded
            .iter()
            .position(|(m, p)| m == DAEMON_DETACH_METHOD && p["sessionId"] == "s-new")
            .expect("detach RPC for previous session recorded");
        assert!(
            detach_pos > switch_pos,
            "fallback_to_load={fallback_to_load}: expected daemon/detach ({detach_pos}) after {switch_method} ({switch_pos}): {recorded:?}"
        );
    }
}

#[tokio::test]
async fn failed_switch_session_keeps_client_attached_to_previous_session() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                DAEMON_ATTACH_METHOD => {
                    send_err(w, &req, "unknown session").await;
                    true
                }
                "session/load" => {
                    send_err(w, &req, "session not found").await;
                    true
                }
                _ => standard_handler(req, w).await,
            }
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let err = RunnerHost::<TestBackend>::switch_session(&mut res.host, "s-missing")
        .await
        .expect_err("switch to missing session must fail");
    assert!(err.to_string().contains("session not found"));

    let recorded_before_finish: Vec<(String, Value)> =
        daemon.recorded.lock().expect("lock").clone();
    assert!(
        !recorded_before_finish
            .iter()
            .any(|(m, p)| m == DAEMON_DETACH_METHOD && p["sessionId"] == "s-new"),
        "failed switch must not detach previous session s-new: {recorded_before_finish:?}"
    );
    assert_eq!(res.host.current_session_id().as_deref(), Some("s-new"));

    _ = res.host.finish().await;
}

#[tokio::test]
async fn start_compact_preserves_daemon_error_and_cancels_in_flight_rpc() {
    let compact_started = Arc::new(tokio::sync::Notify::new());
    let compact_started_cb = Arc::clone(&compact_started);
    let cancel_seen = Arc::new(tokio::sync::Notify::new());
    let cancel_seen_cb = Arc::clone(&cancel_seen);
    let compact_rpc_id = Arc::new(Mutex::new(None::<Value>));
    let compact_rpc_id_cb = Arc::clone(&compact_rpc_id);
    let compact_attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let compact_attempt_cb = Arc::clone(&compact_attempt);

    let daemon = MockDaemon::spawn(move |req, w| {
        let compact_started = Arc::clone(&compact_started_cb);
        let cancel_seen = Arc::clone(&cancel_seen_cb);
        let compact_rpc_id = Arc::clone(&compact_rpc_id_cb);
        let compact_attempt = Arc::clone(&compact_attempt_cb);
        Box::pin(async move {
            match req.method.as_str() {
                SESSION_COMPACT_METHOD => {
                    let n = compact_attempt.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if n == 0 {
                        send_err(w, &req, "summarizer timed out").await;
                    } else {
                        *compact_rpc_id.lock().expect("lock") = req.id.clone();
                        compact_started.notify_one();
                    }
                    true
                }
                "$/cancel_request" => {
                    if req.params.as_ref().and_then(|p| p.get("requestId"))
                        == compact_rpc_id.lock().expect("lock").as_ref()
                    {
                        cancel_seen.notify_one();
                    }
                    true
                }
                _ => standard_handler(req, w).await,
            }
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let outcome = RunnerHost::<TestBackend>::start_compact(
        &mut res.host,
        Vec::new(),
        CompactionTrigger::Manual,
        None,
        CancellationToken::new(),
    )
    .expect("compact future")
    .await
    .expect("compact outcome");
    assert!(
        matches!(outcome, Err(CompactionError::Failed(ref msg)) if msg == "summarizer timed out"),
        "expected CompactionError::Failed preserving server message"
    );

    let cancel = CancellationToken::new();
    let fut = RunnerHost::<TestBackend>::start_compact(
        &mut res.host,
        Vec::new(),
        CompactionTrigger::Manual,
        None,
        cancel.clone(),
    )
    .expect("second compact future");
    let handle = tokio::spawn(fut);
    compact_started.notified().await;
    cancel.cancel();

    let outcome = handle.await.expect("join compact");
    assert!(outcome.is_none(), "cancelled compact must resolve to None");
    tokio::time::timeout(Duration::from_secs(2), cancel_seen.notified())
        .await
        .expect("$/cancel_request must be sent for in-flight compact RPC");

    _ = res.host.finish().await;
}

#[tokio::test]
async fn malformed_rpc_result_fails_decode_and_late_cancel_is_ignored() {
    let daemon = MockDaemon::spawn(|req, w| {
        Box::pin(async move {
            match req.method.as_str() {
                SESSION_REWIND_METHOD => {
                    send_ok(w, &req, json!({ "unexpected": true })).await;
                    true
                }
                _ => standard_handler(req, w).await,
            }
        })
    });
    let client = daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect");

    let decode_err = RunnerHost::<TestBackend>::on_rewind(&mut res.host, 0)
        .await
        .expect_err("malformed rewind result must fail decoding");
    assert!(
        decode_err.contains("failed to decode daemon response"),
        "got: {decode_err}"
    );

    let late_btw_cancel = CancellationToken::new();
    let mut btw_stream = RunnerHost::<TestBackend>::start_ephemeral_fork(
        &mut res.host,
        Vec::new(),
        "done before cancel".to_owned(),
        late_btw_cancel.clone(),
    )
    .expect("btw");
    while btw_stream.next().await.is_some() {}
    late_btw_cancel.cancel();
    // Round-trip another RPC so any queued CancelRpc has been processed by the pump.
    _ = RunnerHost::<TestBackend>::fork_session(&mut res.host, None, ForkPoint::Head, None, false)
        .await
        .expect("fork after late cancel");
    assert!(
        !daemon.methods().iter().any(|m| m == "$/cancel_request"),
        "late cancel after RPC completion must not emit $/cancel_request"
    );
    _ = res.host.finish().await;
}

#[tokio::test]
async fn disconnect_drains_in_flight_call_rpc_compact_and_plugin_command() {
    let seen_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_count_cb = Arc::clone(&seen_count);
    let all_in_flight = Arc::new(tokio::sync::Notify::new());
    let all_in_flight_cb = Arc::clone(&all_in_flight);
    let disconnect_daemon = MockDaemon::spawn(move |req, w| {
        let seen_count = Arc::clone(&seen_count_cb);
        let all_in_flight = Arc::clone(&all_in_flight_cb);
        Box::pin(async move {
            match req.method.as_str() {
                SESSION_COMPACT_METHOD
                | SESSION_INVOKE_PLUGIN_COMMAND_METHOD
                | SESSION_REWIND_METHOD => {
                    if seen_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 2 {
                        all_in_flight.notify_one();
                    }
                    true
                }
                _ => standard_handler(req, w).await,
            }
        })
    });
    let client = disconnect_daemon.connect().await;
    let mut res = DaemonRunnerHost::connect(
        client,
        default_daemon_opts(DaemonSessionStartup::New),
        None,
        false,
    )
    .await
    .expect("connect disconnect daemon");

    let compact_fut = RunnerHost::<TestBackend>::start_compact(
        &mut res.host,
        Vec::new(),
        CompactionTrigger::Manual,
        None,
        CancellationToken::new(),
    )
    .expect("compact fut");
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
    assert!(RunnerHost::<TestBackend>::invoke_daemon_plugin_command(
        &mut res.host,
        DaemonPluginCommandRequest {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
            args: String::new(),
            render: None,
            viewport: (80, 24),
            resize_generation: None,
            recursion_depth: 0,
        },
        &bg_tx,
    ));

    let rewind_and_drop = async {
        let rewind_fut = RunnerHost::<TestBackend>::on_rewind(&mut res.host, 0);
        let drop_fut = async {
            tokio::time::timeout(Duration::from_secs(2), all_in_flight.notified())
                .await
                .expect("all three RPCs should reach mock daemon");
            drop(disconnect_daemon);
        };
        let (rewind_res, ()) = tokio::join!(rewind_fut, drop_fut);
        rewind_res
    };
    let rewind_err = tokio::time::timeout(Duration::from_secs(2), rewind_and_drop)
        .await
        .expect("rewind resolves on disconnect")
        .expect_err("rewind must fail on disconnect");
    assert!(
        rewind_err.contains("daemon connection closed"),
        "got: {rewind_err}"
    );

    let compact_outcome = tokio::time::timeout(Duration::from_secs(2), compact_fut)
        .await
        .expect("compact resolves on disconnect");
    assert!(
        compact_outcome.is_none(),
        "in-flight compact must resolve to None on disconnect"
    );

    let BackgroundEvent::PluginCommand(plugin_outcome) =
        tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("plugin command resolves on disconnect")
            .expect("bg channel open")
    else {
        panic!("expected BackgroundEvent::PluginCommand");
    };
    let plugin_err = plugin_outcome
        .result
        .expect_err("plugin command must fail on disconnect");
    assert!(
        plugin_err.to_string().contains("daemon connection closed"),
        "got: {plugin_err}"
    );

    _ = res.host.finish().await;
}
