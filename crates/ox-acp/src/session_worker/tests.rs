use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use ox_core::agent::{
    AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, DetachHandle,
    PermissionHandler as _, PermissionRequest, SteeringMessage, SteeringMode, SteeringOrigin,
    steering_channel,
};
use ox_core::client::{StopReason, Usage};
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::compaction::{CompactionError, CompactionTrigger};
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, Message};
use ox_core::plugin::{
    HOST_METHOD_ASK_PERMISSION, HostCallback, HostNoticeParams, NoopHostCallback, PluginClient,
    PluginCommand, PluginManager, PluginManifest, PluginNoticeEvent, PluginNoticeSeverity,
    RpcError as PluginRpcError,
};
use ox_core::prompt::PromptTokenBreakdown;
use ox_core::session::SessionStore;
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, TEST_MODEL, TEST_MODEL_ALT, TEST_PROVIDER,
};
use ox_core::tools::ToolRegistry;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc, oneshot};

use super::{
    ActiveTurnState, ClientSessionCapabilities, CompactReplyMode, CompletedPromptTurn,
    FinishPromptTurn, InFlightCommandRegistry, PromptOutcome, QueuedPrompt, QueuedWork,
    SessionCommand, SessionRuntimeMeta, SessionWorker, SteeringAction, WorkerControl,
    encode_user_attachment_content,
};
use crate::AcpSession;
use crate::client_router::{AttachMode, AttachedClientRouter, DetachedPermissionPolicy};
use crate::event_bus::SessionEventBus;
use crate::permissions::permission_channel;
use crate::server::protocol::AcpClientCapabilities;
use crate::writer::{OutboundWriter, WriteStatus};

fn drain_outbound(rx: &mut mpsc::Receiver<String>) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(line) = rx.try_recv() {
        out.push(serde_json::from_str(&line).expect("valid json-rpc line"));
    }
    out
}

type WorkerTestHarness = (
    SessionWorker,
    mpsc::UnboundedSender<SessionCommand>,
    mpsc::Receiver<String>,
    (OutboundWriter, Arc<AttachedClientRouter>),
    Arc<crate::permissions::AcpPermissionHandler>,
);

fn make_worker(
    workdir: &std::path::Path,
    session_id: &str,
    messages: Vec<Message>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    compaction_cap: bool,
) -> WorkerTestHarness {
    let (outbound, out_rx, _closed) = OutboundWriter::channel();
    let (perm_handler, permission_rx) = permission_channel(std::sync::Weak::new(), true);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let event_bus = Arc::new(SessionEventBus::new(false, true));
    event_bus.subscribe_live(1, outbound.clone(), false);
    let client_router = Arc::new(AttachedClientRouter::new(
        session_id.to_owned(),
        DetachedPermissionPolicy::Deny,
        Arc::new(AtomicU64::new(1)),
        Arc::new(AtomicU64::new(1)),
    ));
    let session_caps = ClientSessionCapabilities {
        compaction: compaction_cap,
        notices: false,
        team: false,
    };
    client_router.attach_initial(
        1,
        AttachMode::Interactive,
        outbound.clone(),
        AcpClientCapabilities {
            session: session_caps,
            ..AcpClientCapabilities::default()
        },
    );
    let agent = AgentTestBuilder::new(workdir).build();
    let session = AcpSession::new(agent);
    let runtime_meta = Arc::new(Mutex::new(SessionRuntimeMeta {
        workdir: workdir.to_path_buf(),
        tools: Arc::clone(session.agent().tools()),
        title: None,
        model: session.agent().config().model.clone(),
        mode: session.agent().session_mode(),
        is_running: false,
        created_at_ms: 0,
        updated_at_ms: 0,
        latest_context_tokens: 0,
        context_window: session.agent().config().context_window,
        cumulative_cost_micros: None,
        modes_json: serde_json::to_value(crate::config::build_mode_state(session.agent()))
            .expect("modes json"),
        config_options_json: serde_json::to_value(crate::config::build_config_options(&session))
            .expect("config options json"),
        available_commands_update: crate::commands::build_available_commands_update(&[]),
    }));
    let worker = SessionWorker {
        session_id: session_id.to_owned(),
        session,
        messages,
        permission_rx,
        team: None,
        team_event_rx: None,
        mailbox_notify: None,
        daemon_mode: false,
        cumulative_usage: Usage::default(),
        cumulative_cost_micros: None,
        latest_context_tokens: 0,
        needs_title_update: true,
        command_catalog: HeadlessCommandCatalog::default(),
        prompt_queue: VecDeque::new(),
        cmd_tx: cmd_tx.downgrade(),
        cmd_rx,
        session_cancel: CancellationToken::new(),
        in_flight_commands: Arc::new(InFlightCommandRegistry::default()),
        event_bus,
        client_router: Arc::clone(&client_router),
        output_closed: Some(outbound.closed_token()),
        runtime_meta,
        client_rpc: Some(Arc::new(crate::client_rpc::PendingClientRpcRegistry::new())),
        session_store,
        session_lease: None,
        client_session_caps: session_caps,
        auto_close: None,
        last_published_user_steering: Vec::new(),
        citation_buffer: super::CitationBuffer::default(),
        cleaned_up: false,
        on_exit: None,
    };
    (
        worker,
        cmd_tx,
        out_rx,
        (outbound, client_router),
        perm_handler,
    )
}

async fn allow_permission(router: &AttachedClientRouter, req_id: &str) {
    let resp = ox_jsonrpc::Response::ok(
        json!(req_id),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert!(
        router.resolve_permission_response(1, &resp).await,
        "permission `{req_id}` must be pending"
    );
}

#[tokio::test]
async fn finish_prompt_turn_and_persist_helpers_handle_store_errors() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-missing", Vec::new(), Some(store), false);

    let exit = worker
        .finish_prompt_turn(
            FinishPromptTurn {
                id: Some(json!(1)),
                reply_to: Some(&writer),
                pre_turn_len: 0,
                session_close_count_before: 0,
                user_message: Message::user("hello"),
                origin: SteeringOrigin::User,
            },
            CompletedPromptTurn {
                stop_reason: "end_turn",
                final_messages: Some(vec![Message::user("hello"), Message::assistant("hi")]),
                turn_usage: None,
                compacted: false,
                saw_steering_injected: false,
                peer_mail_injected: 0,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            },
        )
        .await;
    assert!(!exit);

    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], json!(1));
    assert_eq!(lines[0]["error"]["code"], json!(-32603));
    assert!(
        lines[0]["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("failed to persist turn messages")
    );

    let exit = worker
        .finish_prompt_turn(
            FinishPromptTurn {
                id: Some(json!(2)),
                reply_to: Some(&writer),
                pre_turn_len: 0,
                session_close_count_before: 0,
                user_message: Message::user("cancelled prompt"),
                origin: SteeringOrigin::User,
            },
            CompletedPromptTurn {
                stop_reason: "cancelled",
                final_messages: Some(vec![Message::user("cancelled prompt")]),
                turn_usage: None,
                compacted: false,
                saw_steering_injected: false,
                peer_mail_injected: 0,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            },
        )
        .await;
    assert!(!exit);
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["result"]["stopReason"], json!("cancelled"));

    worker
        .persist_submitted_user_message(Message::user("fallback user"), SteeringOrigin::User)
        .await;
    assert_eq!(
        worker.messages.last(),
        Some(&Message::user("fallback user"))
    );
}

#[tokio::test]
async fn finish_worker_control_close_fires_session_end_only_when_agent_did_not() {
    let dir = TempDir::new().expect("tempdir");
    let marker = dir.path().join("close_hook.log");
    let make_hooks = || {
        ox_core::hooks::HookRunner::new(vec![ox_core::hooks::HookConfig {
            event: ox_core::hooks::HookEvent::SessionEnd,
            matchers: Vec::new(),
            command: vec![
                "sh".to_owned(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_end.sh").to_owned(),
                marker.display().to_string(),
            ],
            timeout_ms: Some(5_000),
            on_error: ox_core::hooks::HookErrorPolicy::default(),
        }])
    };

    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-early-cancel", Vec::new(), None, false);
    worker.session = AcpSession::new(
        AgentTestBuilder::new(dir.path())
            .build()
            .with_hooks(make_hooks()),
    );
    let before = worker.session.agent().session_close_hook_count();

    let exit = worker
        .finish_worker_control(before, WorkerControl::Close(Some(json!(10)), writer))
        .await;
    assert!(exit);
    assert_eq!(
        std::fs::read_to_string(&marker).expect("read marker"),
        "ended\n",
        "WorkerControl::Close must fire SessionEnd when Agent::run exited before running close hooks"
    );
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines[0]["id"], json!(10));

    let (mut worker2, _cmd_tx2, _, (writer2, _), _) =
        make_worker(dir.path(), "s-already-fired", Vec::new(), None, false);
    worker2.session = AcpSession::new(
        AgentTestBuilder::new(dir.path())
            .build()
            .with_hooks(make_hooks()),
    );
    let before2 = worker2.session.agent().session_close_hook_count();
    worker2.session.agent().run_session_close_hooks().await;

    let exit2 = worker2
        .finish_worker_control(before2, WorkerControl::Close(Some(json!(11)), writer2))
        .await;
    assert!(exit2);
    assert_eq!(
        std::fs::read_to_string(&marker).expect("read marker"),
        "ended\nended\n",
        "WorkerControl::Close must not double-fire SessionEnd when Agent::run already ran close hooks"
    );
}

#[tokio::test]
async fn maybe_auto_close_idle_detached_defers_while_queued_and_fires_session_end_once() {
    let dir = TempDir::new().expect("tempdir");
    let marker = dir.path().join("auto_close_hook.log");
    let hooks = ox_core::hooks::HookRunner::new(vec![ox_core::hooks::HookConfig {
        event: ox_core::hooks::HookEvent::SessionEnd,
        matchers: Vec::new(),
        command: vec![
            "sh".to_owned(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_end.sh").to_owned(),
            marker.display().to_string(),
        ],
        timeout_ms: Some(5_000),
        on_error: ox_core::hooks::HookErrorPolicy::default(),
    }]);

    let (mut worker, _cmd_tx, _out_rx, (writer, client_router), _) =
        make_worker(dir.path(), "s-auto-close", Vec::new(), None, false);
    client_router.detach(1);
    worker.session = AcpSession::new(AgentTestBuilder::new(dir.path()).build().with_hooks(hooks));
    let completed = Arc::new(AtomicBool::new(false));
    let completed_for_claim = Arc::clone(&completed);
    worker.auto_close = Some(super::AutoCloseState {
        try_claim: Box::new(move || {
            let flag = Arc::clone(&completed_for_claim);
            Some(Box::new(move || {
                flag.store(true, Ordering::SeqCst);
            }))
        }),
        check_pending: false,
    });
    let before = worker.session.agent().session_close_hook_count();

    // Non-empty prompt queue defers auto-close without claiming or firing SessionEnd.
    worker
        .prompt_queue
        .push_back(QueuedWork::Prompt(QueuedPrompt {
            client_id: 0,
            id: None,
            reply_to: writer,
            user_message: Message::user("queued follow-up"),
        }));
    assert!(!worker.maybe_auto_close_idle_detached(before).await);
    assert!(!completed.load(Ordering::SeqCst));
    assert!(!marker.exists());

    // Once the queue drains and no clients are attached, auto-close claims, runs SessionEnd once,
    // and invokes the teardown completion callback.
    _ = worker.prompt_queue.pop_front();
    assert!(worker.maybe_auto_close_idle_detached(before).await);
    assert!(completed.load(Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(&marker).expect("read marker"),
        "ended\n",
        "auto-close must run SessionEnd close hooks once"
    );
}

#[tokio::test]
async fn maybe_auto_close_idle_detached_replies_to_racing_client_rpcs_and_drops_enqueue() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, client_router), _) =
        make_worker(dir.path(), "s-auto-close-race", Vec::new(), None, false);
    client_router.detach(1);

    let (delivery_tx, delivery_rx) = oneshot::channel();
    let delivery_slot = Arc::new(Mutex::new(Some(delivery_tx)));
    let writer_for_claim = writer.clone();
    worker.auto_close = Some(super::AutoCloseState {
        try_claim: Box::new(move || {
            // Simulate commands buffered after `drain_ready_commands` and before `cmd_rx.close()`.
            cmd_tx
                .send(SessionCommand::SetMode {
                    id: Some(json!(41)),
                    reply_to: writer_for_claim.clone(),
                    mode_id: "auto".to_owned(),
                })
                .expect("buffer SetMode");
            cmd_tx
                .send(SessionCommand::Steer {
                    id: Some(json!(42)),
                    reply_to: writer_for_claim.clone(),
                    action: SteeringAction::Enqueue {
                        message: SteeringMessage::text("late steer"),
                        mode: SteeringMode::Interrupt,
                    },
                })
                .expect("buffer Steer");
            let delivery_tx = delivery_slot.lock().expect("lock delivery slot").take();
            cmd_tx
                .send(SessionCommand::EnqueuePrompt {
                    queued: QueuedPrompt {
                        client_id: 0,
                        id: None,
                        reply_to: writer_for_claim.clone(),
                        user_message: Message::user("racing wake"),
                    },
                    cancel: CancellationToken::new(),
                    steer_if_busy: true,
                    wake_if_idle: true,
                    delivery_tx,
                })
                .expect("buffer EnqueuePrompt");
            Some(Box::new(|| {}))
        }),
        check_pending: false,
    });

    let before = worker.session.agent().session_close_hook_count();
    assert!(worker.maybe_auto_close_idle_detached(before).await);

    let frames = drain_outbound(&mut out_rx);
    assert_eq!(
        frames.len(),
        2,
        "expected error replies for SetMode and Steer: {frames:?}"
    );
    let set_mode_frame = &frames[0];
    assert_eq!(set_mode_frame["id"], json!(41));
    assert_eq!(
        set_mode_frame["error"]["code"],
        json!(ox_jsonrpc::INVALID_PARAMS)
    );
    assert!(
        set_mode_frame["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("unknown session `s-auto-close-race`")),
        "unexpected SetMode error frame: {set_mode_frame}"
    );
    let steer_frame = &frames[1];
    assert_eq!(steer_frame["id"], json!(42));
    assert_eq!(
        steer_frame["error"]["code"],
        json!(ox_jsonrpc::INVALID_REQUEST)
    );
    assert!(
        steer_frame["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("unknown session `s-auto-close-race`")),
        "unexpected Steer error frame: {steer_frame}"
    );
    assert!(
        delivery_rx.await.is_err(),
        "EnqueuePrompt delivery channel must close silently so SessionHost reloads from SQLite"
    );
}

#[test]
fn replay_attachment_percent_encodes_resource_uri() {
    let cases = [
        (
            Some("dir/my report 100% #1?v=2.pdf"),
            "file:///dir/my%20report%20100%25%20%231%3Fv%3D2.pdf",
        ),
        (Some(""), "file:///attachment"),
        (Some("///"), "file:///attachment"),
    ];

    for (filename, expected_uri) in cases {
        let content = encode_user_attachment_content(
            "application/pdf",
            filename,
            &AttachmentSource::Base64 {
                data: "AAAA".to_owned(),
            },
        )
        .expect("encoded attachment");
        assert_eq!(content["resource"]["uri"], json!(expected_uri));
    }
}

#[tokio::test]
async fn reload_session_messages_replaces_cached_messages_from_store() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("s-1", "Test", TEST_MODEL, "/tmp")
            .expect("create session");
        guard
            .append_message("s-1", &Message::user("persisted-1"))
            .expect("append msg 1");
        guard
            .append_message("s-1", &Message::assistant("persisted-2"))
            .expect("append msg 2");
    }

    let (mut worker, _cmd_tx, _, _, _) = make_worker(
        dir.path(),
        "s-1",
        vec![Message::user("stale")],
        Some(store),
        false,
    );

    worker
        .reload_session_messages(Message::user("fallback"), SteeringOrigin::User)
        .await;

    assert_eq!(
        worker.messages,
        vec![
            Message::user("persisted-1"),
            Message::assistant("persisted-2")
        ]
    );
}

#[tokio::test]
async fn reload_session_messages_preserves_user_message_for_ephemeral_and_store_errors() {
    let dir = TempDir::new().expect("tempdir");

    let (mut ephemeral, _cmd_tx, _, _, _) = make_worker(
        dir.path(),
        "s-ephemeral",
        vec![Message::user("earlier")],
        None,
        false,
    );
    ephemeral
        .reload_session_messages(
            Message::user("prompt after compaction"),
            SteeringOrigin::User,
        )
        .await;
    assert_eq!(
        ephemeral.messages,
        vec![
            Message::user("earlier"),
            Message::user("prompt after compaction")
        ]
    );
    assert!(!ephemeral.needs_title_update);

    let store = Arc::new(Mutex::new(
        SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("s-corrupt", "Corrupt", TEST_MODEL, "/tmp")
            .expect("create session");
        let dangling = Message::new(
            ox_core::message::Role::User,
            vec![ox_core::message::ContentBlock::Attachment {
                media_type: "text/plain".to_owned(),
                filename: None,
                source: ox_core::message::AttachmentSource::BlobRef {
                    sha256: "missing-blob-hash".to_owned(),
                    size_bytes: 1,
                },
            }],
        );
        guard
            .append_message("s-corrupt", &dangling)
            .expect("append dangling attachment message");
    }
    let (mut backed, _cmd_tx2, _, _, _) =
        make_worker(dir.path(), "s-corrupt", Vec::new(), Some(store), false);
    backed
        .reload_session_messages(Message::user("preserved on error"), SteeringOrigin::User)
        .await;
    assert_eq!(backed.messages, vec![Message::user("preserved on error")]);
}

#[tokio::test]
async fn drive_prompt_stream_denies_only_own_pending_permissions_on_stream_termination() {
    let dir = TempDir::new().expect("tempdir");
    let cases: [(&str, Option<AgentEvent>); 3] = [
        (
            "done event",
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            }),
        ),
        ("error event", Some(AgentEvent::Error("boom".into()))),
        ("unexpected stream end", None),
    ];

    for (label, terminal_event) in cases {
        let (mut worker, _cmd_tx, mut out_rx, (_, router), perm_handler) =
            make_worker(dir.path(), "s-1", Vec::new(), None, false);

        let (other_handler, mut other_rx) = permission_channel(std::sync::Weak::new(), true);
        let other_check = tokio::spawn(async move {
            other_handler
                .check(&PermissionRequest {
                    tool_call_id: Some("other-call"),
                    tool_name: "bash",
                    arguments: &json!({ "command": "pwd" }),
                    summary: Some("pwd"),
                    read_only: Some(false),
                    reason: None,
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });
        let other_pending = other_rx.recv().await.expect("other pending");
        let other_req_id = router
            .request_permission(other_pending, dir.path(), true)
            .await
            .expect("other perm")
            .expect("other req id");
        _ = out_rx.recv().await.expect("other perm frame");

        let check_task = tokio::spawn(async move {
            perm_handler
                .check(&PermissionRequest {
                    tool_call_id: Some("call-1"),
                    tool_name: "bash",
                    arguments: &json!({ "command": "ls" }),
                    summary: Some("ls"),
                    read_only: Some(false),
                    reason: Some("needs approval"),
                    agent_id: None,
                    bypass_session_cache: false,
                })
                .await
        });

        let (tx, rx) = mpsc::unbounded_channel();
        let emitter = tokio::spawn(async move {
            let line = out_rx.recv().await.expect("permission request line");
            let msg: Value = serde_json::from_str(&line).expect("valid json-rpc line");
            assert_eq!(
                msg.get("method"),
                Some(&json!("session/request_permission"))
            );
            if let Some(ev) = terminal_event {
                _ = tx.send(ev);
            }
        });

        let agent_stream: AgentEventStream = Box::pin(stream::unfold(rx, |mut rx| async move {
            let item = rx.recv().await?;
            Some((item, rx))
        }));
        let (steering_tx, _steering_rx) = steering_channel();
        let outcome = worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &ToolRegistry::new(),
                agent_stream,
                CancellationToken::new(),
                steering_tx,
                DetachHandle::new(),
            )
            .await;

        emitter.await.expect("join emitter");
        let decision = check_task.await.expect("permission check should resolve");
        assert_eq!(decision, PermissionDecision::Deny, "case `{label}`");
        match label {
            "error event" => assert!(matches!(outcome, PromptOutcome::Error { .. })),
            _ => assert!(matches!(outcome, PromptOutcome::Done(_))),
        }

        allow_permission(&router, &other_req_id).await;
        assert_eq!(
            other_check.await.expect("other check"),
            PermissionDecision::Allow
        );
    }
}

#[tokio::test]
async fn handle_in_flight_command_steer_rejects_unavailable_prompt() {
    let dir = TempDir::new().expect("tempdir");
    let cases = [
        (
            "closed steering channel",
            true,
            "no longer accepting steering",
        ),
        ("no active prompt", false, "has no active prompt to steer"),
    ];

    for (index, (label, closed_sender, expected_fragment)) in cases.into_iter().enumerate() {
        let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
            make_worker(dir.path(), "s-steer", Vec::new(), None, false);
        let req_id = json!(index + 1);
        let cmd = SessionCommand::Steer {
            id: Some(req_id.clone()),
            reply_to: writer,
            action: SteeringAction::Enqueue {
                message: SteeringMessage::new("redirect", Vec::new()),
                mode: SteeringMode::Queue,
            },
        };

        let closed_tx = closed_sender.then(|| {
            let (tx, rx) = steering_channel();
            drop(rx);
            tx
        });
        let control = worker
            .handle_in_flight_command(cmd, None, closed_tx.as_ref(), None)
            .await;

        assert!(control.is_none(), "case `{label}`");
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1, "case `{label}`");
        assert_eq!(lines[0]["id"], req_id, "case `{label}`");
        assert_eq!(lines[0]["error"]["code"], json!(-32600), "case `{label}`");
        let message = lines[0]["error"]["message"]
            .as_str()
            .expect("error message");
        assert!(
            message.contains("s-steer") && message.contains(expected_fragment),
            "case `{label}`: unexpected error message `{message}`"
        );
    }
}

#[tokio::test]
async fn spawn_doctor_command_reports_unavailable_without_runner() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-doctor", Vec::new(), None, false);

    let status = worker.spawn_doctor_command(1, Some(json!(1)), writer).await;

    assert_eq!(status, WriteStatus::Written);
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0]["params"]["update"]["sessionUpdate"],
        json!("agent_message_chunk")
    );
    assert_eq!(
        lines[0]["params"]["update"]["content"]["text"],
        json!("Doctor diagnostics are unavailable in this session.")
    );
    assert_eq!(
        (&lines[1]["id"], &lines[1]["result"]["stopReason"]),
        (&json!(1), &json!("end_turn"))
    );
}

#[tokio::test]
async fn write_compaction_failed_respects_client_compaction_capability() {
    let dir = TempDir::new().expect("tempdir");

    let (mut cap_worker, _cmd_tx, mut cap_rx, _, _) =
        make_worker(dir.path(), "s-1", Vec::new(), None, true);
    let status = cap_worker
        .write_compaction_failed("upstream timeout", 3)
        .await;
    assert_eq!(status, WriteStatus::Written);
    let cap_lines = drain_outbound(&mut cap_rx);
    assert_eq!(cap_lines.len(), 1);
    assert_eq!(
        cap_lines[0]["params"]["update"],
        json!({
            "sessionUpdate": "compaction_update",
            "status": "failed",
            "error": "upstream timeout",
            "attempts": 3,
        })
    );

    let (mut fallback_worker, _cmd_tx2, mut fallback_rx, _, _) =
        make_worker(dir.path(), "s-1", Vec::new(), None, false);
    let status = fallback_worker
        .write_compaction_failed("upstream timeout", 3)
        .await;
    assert_eq!(status, WriteStatus::Written);
    let fallback_lines = drain_outbound(&mut fallback_rx);
    assert_eq!(fallback_lines.len(), 1);
    assert_eq!(
        fallback_lines[0]["params"]["update"]["sessionUpdate"],
        json!("agent_thought_chunk")
    );
    let text = fallback_lines[0]["params"]["update"]["content"]["text"]
        .as_str()
        .expect("thought text");
    assert!(text.contains("3 attempt(s)"));
    assert!(text.contains("upstream timeout"));
}

#[tokio::test]
async fn finish_compact_reports_retention_window_on_nothing_to_compact() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-1", Vec::new(), None, false);
    let keep_recent_tokens = worker
        .session
        .agent()
        .config()
        .compaction
        .keep_recent_tokens;

    let closed = worker
        .finish_compact(
            Some(json!(7)),
            &writer,
            Some(Err(CompactionError::NothingToCompact)),
            CompactReplyMode::Prompt,
        )
        .await;

    assert!(!closed);
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0]["params"]["update"]["content"]["text"],
        json!(format!(
            "Nothing to compact yet (conversation is within the {keep_recent_tokens}-token retention window)."
        ))
    );
    assert_eq!(
        (&lines[1]["id"], &lines[1]["result"]["stopReason"]),
        (&json!(7), &json!("end_turn"))
    );
}

#[tokio::test]
async fn handle_agent_event_compacted_refreshes_system_prompt_and_breakdown() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, _, _) =
        make_worker(dir.path(), "s-1", Vec::new(), None, true);
    let refreshed_breakdown = PromptTokenBreakdown {
        instructions_tokens: 90,
        skills_tokens: 30,
        mcp_index_tokens: 15,
        total_tokens: 135,
    };
    worker.session.agent_mut().set_system_prompt(
        Some("initial system".into()),
        Some(PromptTokenBreakdown {
            instructions_tokens: 50,
            skills_tokens: 10,
            mcp_index_tokens: 5,
            total_tokens: 65,
        }),
        Some(Arc::new(move |_| {
            (Some("refreshed system".into()), Some(refreshed_breakdown))
        })),
    );
    worker.latest_context_tokens = 12_000;

    let tools = ToolRegistry::new();
    let mut tool_calls = HashMap::new();
    let status = worker
        .write_agent_update(
            &tools,
            &mut tool_calls,
            AgentEvent::Compacted {
                before_messages: 8,
                after_messages: 2,
                summary_chars: 120,
                trigger: CompactionTrigger::Auto,
                messages: Vec::new(),
            },
        )
        .await;

    assert_eq!(status, WriteStatus::Written);
    assert_eq!(worker.latest_context_tokens, 0);
    assert_eq!(
        worker.session.agent().config().system.as_deref(),
        Some("refreshed system")
    );
    assert_eq!(
        worker.session.agent().config().system_breakdown,
        Some(refreshed_breakdown)
    );
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 1);
}

struct PermissionBridgingCallback {
    handler: Arc<crate::permissions::AcpPermissionHandler>,
}

#[async_trait::async_trait]
impl HostCallback for PermissionBridgingCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, PluginRpcError> {
        assert_eq!(method, HOST_METHOD_ASK_PERMISSION);
        let tool_name = params["tool_name"].as_str().unwrap_or("bash");
        let decision = self
            .handler
            .check(&PermissionRequest {
                tool_call_id: None,
                tool_name,
                arguments: &params["arguments"],
                summary: None,
                read_only: Some(false),
                reason: params["reason"].as_str(),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await;
        let decision_str = match decision {
            PermissionDecision::Allow => "allow",
            PermissionDecision::Deny => "deny",
            PermissionDecision::Ask => "ask",
        };
        Ok(json!({ "decision": decision_str }))
    }
}

struct GatedDoctorRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl DoctorRunner for GatedDoctorRunner {
    async fn run(&self) -> Result<DoctorReport, String> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(DoctorReport {
            checks: vec![DoctorCheck {
                name: "environment".to_owned(),
                status: DoctorCheckStatus::Pass,
                summary: "all good".to_owned(),
                details: Vec::new(),
            }],
        })
    }
}

async fn connect_permission_plugin(
    perm_handler: Arc<crate::permissions::AcpPermissionHandler>,
) -> (Arc<PluginClient>, PluginManifest) {
    let mut manifest = PluginManifest::new("perm", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "run".to_owned(),
        description: "Run guarded command".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let callback: Arc<dyn HostCallback> = Arc::new(PermissionBridgingCallback {
        handler: perm_handler,
    });
    let manifest_init = manifest.clone();
    let client = Arc::new(
        ScriptedPlugin::from_peer(Value::Null, None, callback, move |mut peer| async move {
            while let Some(msg) = peer.read_message().await {
                let Some(method) = msg.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match method {
                    "initialize" => {
                        peer.respond_ok(
                            &id,
                            serde_json::to_value(&manifest_init).expect("serialize manifest"),
                        )
                        .await;
                    }
                    "command/invoke" => {
                        let host_resp = peer
                            .call_host(
                                "perm-check-1",
                                HOST_METHOD_ASK_PERMISSION,
                                json!({
                                    "tool_name": "bash",
                                    "arguments": { "command": "echo hi" },
                                    "reason": "plugin needs approval",
                                }),
                            )
                            .await;
                        let decision = host_resp["result"]["decision"].as_str().unwrap_or("deny");
                        peer.respond_ok(
                            &id,
                            json!({
                                "mode": "markdown",
                                "content": format!("decision={decision}"),
                            }),
                        )
                        .await;
                    }
                    "shutdown" => {
                        peer.respond_ok(&id, json!({})).await;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("connect scripted plugin"),
    );
    (client, manifest)
}

fn unbounded_agent_stream() -> (mpsc::UnboundedSender<AgentEvent>, AgentEventStream) {
    let (stream_tx, stream_rx) = mpsc::unbounded_channel();
    let agent_stream: AgentEventStream = Box::pin(stream::unfold(stream_rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item, rx))
    }));
    (stream_tx, agent_stream)
}

async fn setup_gated_doctor_and_plugin(
    workdir: &std::path::Path,
    worker: &mut SessionWorker,
) -> (
    Arc<PluginClient>,
    Arc<Notify>,
    Arc<Notify>,
    Arc<Notify>,
    Arc<Notify>,
) {
    let doctor_started = Arc::new(Notify::new());
    let doctor_release = Arc::new(Notify::new());
    let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
        started: Arc::clone(&doctor_started),
        release: Arc::clone(&doctor_release),
    });
    let plugin_started = Arc::new(Notify::new());
    let plugin_release = Arc::new(Notify::new());
    let (client, manifest) = connect_gated_plugin(
        "markdown",
        "plugin-finished",
        Arc::clone(&plugin_started),
        Arc::clone(&plugin_release),
    )
    .await;
    let mut agent = AgentTestBuilder::new(workdir).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
    worker.command_catalog =
        HeadlessCommandCatalog::build(true, &[("slow".to_owned(), manifest.commands)]);
    (
        client,
        doctor_started,
        doctor_release,
        plugin_started,
        plugin_release,
    )
}

#[tokio::test]
async fn idle_plugin_command_services_permission_callbacks_without_deadlock() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, router), perm_handler) =
        make_worker(dir.path(), "s-perm-cmd", Vec::new(), None, false);

    let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent);
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("perm".to_owned(), manifest.commands)]);

    let worker_task = tokio::spawn(worker.run());
    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(1)),
            reply_to: writer,
            user_message: Message::user("/perm:run"),
        }))
        .expect("send plugin command");

    let perm_line = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
        .await
        .expect("must emit permission request without deadlocking")
        .expect("permission request frame");
    let perm_msg: Value = serde_json::from_str(&perm_line).expect("valid json");
    assert_eq!(perm_msg["method"], json!("session/request_permission"));
    let req_id = perm_msg["id"].as_str().expect("perm request id");
    allow_permission(&router, req_id).await;

    let mut saw_chunk = false;
    let mut saw_done = false;
    for _ in 0..2 {
        let line = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await
            .expect("command reply should arrive")
            .expect("reply frame");
        let msg: Value = serde_json::from_str(&line).expect("valid json");
        if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk") {
            assert_eq!(
                msg["params"]["update"]["content"]["text"],
                json!("decision=allow")
            );
            saw_chunk = true;
        } else if msg["id"] == json!(1) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_done = true;
        }
    }
    assert!(saw_chunk && saw_done);

    _ = cmd_tx.send(SessionCommand::Shutdown);
    worker_task.await.expect("join worker");
    _ = client.shutdown().await;
}

async fn recv_json(rx: &mut mpsc::Receiver<String>, context: &str) -> Value {
    let line = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect(context)
        .expect("outbound frame");
    serde_json::from_str(&line).expect("valid json")
}

#[tokio::test]
async fn in_flight_doctor_and_plugin_commands_do_not_block_active_prompt_stream() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-inflight", Vec::new(), None, false);

    let (client, doctor_started, doctor_release, plugin_started, plugin_release) =
        setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

    let (stream_tx, agent_stream) = unbounded_agent_stream();
    let (steering_tx, mut steering_rx) = steering_channel();
    let cancel = CancellationToken::new();
    let cancel_for_drive = cancel.clone();
    let drive_task = tokio::spawn(async move {
        let tools = ToolRegistry::new();
        worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &tools,
                agent_stream,
                cancel_for_drive,
                steering_tx,
                DetachHandle::new(),
            )
            .await
    });

    for (id, text) in [(10, "/doctor"), (11, "/slow:wait")] {
        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                client_id: 1,
                id: Some(json!(id)),
                reply_to: writer.clone(),
                user_message: Message::user(text),
            }))
            .expect("send in-flight command");
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        doctor_started.notified().await;
        plugin_started.notified().await;
    })
    .await
    .expect("both in-flight commands should start concurrently");

    stream_tx
        .send(AgentEvent::TextDelta("still streaming".to_owned()))
        .expect("send text delta");
    cmd_tx
        .send(SessionCommand::Steer {
            id: Some(json!(12)),
            reply_to: writer.clone(),
            action: SteeringAction::Enqueue {
                message: SteeringMessage::new("redirect", Vec::new()),
                mode: SteeringMode::Queue,
            },
        })
        .expect("send steering");

    let mut saw_stream_delta = false;
    let mut saw_steer_ok = false;
    while !(saw_stream_delta && saw_steer_ok) {
        let msg = recv_json(&mut out_rx, "prompt stream and steering must not stall").await;
        saw_stream_delta |= msg["params"]["update"]["content"]["text"] == json!("still streaming");
        if msg["id"] == json!(12) {
            assert_eq!(msg["result"], json!({}));
            saw_steer_ok = true;
        }
    }
    assert!(steering_rx.try_recv().is_some());

    tokio::spawn(async move {
        cancel.cancelled().await;
        drop(stream_tx);
    });
    cmd_tx
        .send(SessionCommand::CancelSession {
            id: Some(json!(13)),
            reply_to: writer,
        })
        .expect("send cancel");
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
        .await
        .expect("cancel must not wait for in-flight /doctor or plugin commands")
        .expect("join drive_task");
    assert!(matches!(
        outcome,
        PromptOutcome::Done(CompletedPromptTurn {
            stop_reason: "cancelled",
            ..
        })
    ));

    doctor_release.notify_one();
    plugin_release.notify_one();

    let mut seen_ids = std::collections::HashSet::new();
    while seen_ids.len() < 3 {
        let msg = recv_json(&mut out_rx, "released command replies should arrive").await;
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            seen_ids.insert(id);
        }
    }
    assert!(seen_ids.contains(&10), "missing /doctor reply");
    assert!(seen_ids.contains(&11), "missing /slow:wait reply");
    assert!(seen_ids.contains(&13), "missing cancel reply");

    _ = client.shutdown().await;
}

async fn connect_gated_plugin(
    mode: &'static str,
    content: &'static str,
    started: Arc<Notify>,
    release: Arc<Notify>,
) -> (Arc<PluginClient>, PluginManifest) {
    let mut manifest = PluginManifest::new("slow", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "wait".to_owned(),
        description: "Wait until released".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let manifest_init = manifest.clone();
    let client = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            None,
            Arc::new(NoopHostCallback),
            move |mut peer| async move {
                while let Some(msg) = peer.read_message().await {
                    let Some(method) = msg.get("method").and_then(Value::as_str) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match method {
                        "initialize" => {
                            peer.respond_ok(
                                &id,
                                serde_json::to_value(&manifest_init).expect("serialize manifest"),
                            )
                            .await;
                        }
                        "command/invoke" => {
                            started.notify_one();
                            release.notified().await;
                            peer.respond_ok(
                                &id,
                                json!({
                                    "mode": mode,
                                    "content": content,
                                }),
                            )
                            .await;
                        }
                        "shutdown" => {
                            peer.respond_ok(&id, json!({})).await;
                            break;
                        }
                        _ => {}
                    }
                }
            },
        )
        .await
        .expect("connect gated plugin"),
    );
    (client, manifest)
}

#[tokio::test]
async fn cancel_request_cancels_targeted_in_flight_doctor_and_plugin_tasks() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-cancel-req", Vec::new(), None, false);

    let (client, doctor_started, _doctor_release, plugin_started, plugin_release) =
        setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

    let (stream_tx, agent_stream) = unbounded_agent_stream();
    let (steering_tx, _steering_rx) = steering_channel();

    let drive_task = tokio::spawn(async move {
        worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &ToolRegistry::new(),
                agent_stream,
                CancellationToken::new(),
                steering_tx,
                DetachHandle::new(),
            )
            .await
    });

    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(10)),
            reply_to: writer.clone(),
            user_message: Message::user("/doctor"),
        }))
        .expect("send /doctor");
    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(11)),
            reply_to: writer,
            user_message: Message::user("/slow:wait"),
        }))
        .expect("send /slow:wait");

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        doctor_started.notified().await;
        plugin_started.notified().await;
    })
    .await
    .expect("both in-flight commands should start");

    cmd_tx
        .send(SessionCommand::CancelRequest {
            client_id: 1,
            target_id: json!(10),
        })
        .expect("cancel /doctor");
    let doctor_resp = recv_json(
        &mut out_rx,
        "cancelled /doctor must resolve without releasing runner",
    )
    .await;
    assert_eq!(doctor_resp["id"], json!(10));
    assert_eq!(doctor_resp["result"]["stopReason"], json!("cancelled"));

    plugin_release.notify_one();
    let mut saw_plugin_done = false;
    while !saw_plugin_done {
        let msg = recv_json(&mut out_rx, "non-cancelled plugin command must finish").await;
        if msg["id"] == json!(11) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_plugin_done = true;
        }
    }

    _ = stream_tx.send(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
        .await
        .expect("active prompt stream must finish cleanly")
        .expect("join drive_task");
    assert!(matches!(
        outcome,
        PromptOutcome::Done(CompletedPromptTurn {
            stop_reason: "end_turn",
            ..
        })
    ));

    _ = client.shutdown().await;
}

#[tokio::test]
async fn close_and_shutdown_cancel_in_flight_spawned_commands() {
    for is_close in [true, false] {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
            make_worker(dir.path(), "s-close-spawned", Vec::new(), None, false);

        let (client, doctor_started, _doctor_release, plugin_started, plugin_release) =
            setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

        assert_eq!(
            worker
                .spawn_doctor_command(1, Some(json!(10)), writer.clone())
                .await,
            WriteStatus::Written
        );
        assert_eq!(
            worker
                .spawn_plugin_command(
                    QueuedPrompt {
                        client_id: 1,
                        id: Some(json!(11)),
                        reply_to: writer.clone(),
                        user_message: Message::user("/slow:wait"),
                    },
                    "slow".to_owned(),
                    "wait".to_owned(),
                    String::new(),
                )
                .await,
            WriteStatus::Written
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            doctor_started.notified().await;
            plugin_started.notified().await;
        })
        .await
        .expect("both spawned tasks should start");

        let worker_task = tokio::spawn(worker.run());
        if is_close {
            cmd_tx
                .send(SessionCommand::Close {
                    id: Some(json!(20)),
                    reply_to: writer,
                })
                .expect("send close");
        } else {
            cmd_tx
                .send(SessionCommand::Shutdown)
                .expect("send shutdown");
        }

        tokio::time::timeout(std::time::Duration::from_secs(2), worker_task)
            .await
            .expect("worker must exit without waiting for gated tasks")
            .expect("join worker");

        let expected_count = if is_close { 3 } else { 2 };
        let mut results = std::collections::HashMap::new();
        while results.len() < expected_count {
            let msg = recv_json(&mut out_rx, "cancelled replies should arrive").await;
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                results.insert(id, msg["result"].clone());
            }
        }
        assert_eq!(
            results.get(&10),
            Some(&json!({ "stopReason": "cancelled" }))
        );
        assert_eq!(
            results.get(&11),
            Some(&json!({ "stopReason": "cancelled" }))
        );
        if is_close {
            assert_eq!(
                results.get(&20),
                Some(&json!({ "closed": true, "detached": false, "remainingClients": 0 }))
            );
        }

        plugin_release.notify_one();
        _ = client.shutdown().await;
    }
}

#[tokio::test]
async fn in_flight_prompt_mode_plugin_sends_cancelled_when_worker_channel_closes() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-prompt-fallback", Vec::new(), None, false);

    let plugin_started = Arc::new(Notify::new());
    let plugin_release = Arc::new(Notify::new());
    let (client, manifest) = connect_gated_plugin(
        "prompt",
        "expanded prompt",
        Arc::clone(&plugin_started),
        Arc::clone(&plugin_release),
    )
    .await;

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent);
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("slow".to_owned(), manifest.commands)]);

    assert_eq!(
        worker
            .spawn_plugin_command(
                QueuedPrompt {
                    client_id: 1,
                    id: Some(json!(30)),
                    reply_to: writer,
                    user_message: Message::user("/slow:wait"),
                },
                "slow".to_owned(),
                "wait".to_owned(),
                String::new(),
            )
            .await,
        WriteStatus::Written
    );

    tokio::time::timeout(std::time::Duration::from_secs(2), plugin_started.notified())
        .await
        .expect("plugin command should start");

    drop(cmd_tx);
    plugin_release.notify_one();

    let msg = recv_json(
        &mut out_rx,
        "prompt-mode fallback must emit cancelled response",
    )
    .await;
    assert_eq!(msg["id"], json!(30));
    assert_eq!(msg["result"]["stopReason"], json!("cancelled"));

    _ = client.shutdown().await;
}

#[tokio::test]
async fn session_cancel_cancels_spawned_commands_and_prevents_prompt_enqueue() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-cancel-all", Vec::new(), None, false);

    let plugin_started = Arc::new(Notify::new());
    let plugin_release = Arc::new(Notify::new());
    let (client, manifest) = connect_gated_plugin(
        "prompt",
        "must-not-enqueue",
        Arc::clone(&plugin_started),
        Arc::clone(&plugin_release),
    )
    .await;

    let doctor_started = Arc::new(Notify::new());
    let doctor_release = Arc::new(Notify::new());
    let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
        started: Arc::clone(&doctor_started),
        release: Arc::clone(&doctor_release),
    });

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
    worker.command_catalog =
        HeadlessCommandCatalog::build(true, &[("slow".to_owned(), manifest.commands)]);

    assert_eq!(
        worker
            .spawn_doctor_command(1, Some(json!(10)), writer.clone())
            .await,
        WriteStatus::Written
    );
    assert_eq!(
        worker
            .spawn_plugin_command(
                QueuedPrompt {
                    client_id: 1,
                    id: Some(json!(11)),
                    reply_to: writer.clone(),
                    user_message: Message::user("/slow:wait"),
                },
                "slow".to_owned(),
                "wait".to_owned(),
                String::new(),
            )
            .await,
        WriteStatus::Written
    );

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        doctor_started.notified().await;
        plugin_started.notified().await;
    })
    .await
    .expect("both spawned tasks should start");

    let worker_task = tokio::spawn(worker.run());
    cmd_tx
        .send(SessionCommand::CancelSession {
            id: Some(json!(12)),
            reply_to: writer.clone(),
        })
        .expect("send session cancel");

    let mut results = std::collections::HashMap::new();
    while results.len() < 3 {
        let msg = recv_json(&mut out_rx, "cancel replies should arrive").await;
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            results.insert(id, msg["result"].clone());
        }
    }
    assert_eq!(
        results.get(&10),
        Some(&json!({ "stopReason": "cancelled" }))
    );
    assert_eq!(
        results.get(&11),
        Some(&json!({ "stopReason": "cancelled" }))
    );
    assert_eq!(results.get(&12), Some(&json!({})));

    let raced_cancel = CancellationToken::new();
    raced_cancel.cancel();
    cmd_tx
        .send(SessionCommand::EnqueuePrompt {
            queued: QueuedPrompt {
                client_id: 1,
                id: Some(json!(13)),
                reply_to: writer,
                user_message: Message::user("must-not-run"),
            },
            cancel: raced_cancel,
            steer_if_busy: false,
            wake_if_idle: true,
            delivery_tx: None,
        })
        .expect("send raced EnqueuePrompt");
    let raced_resp = recv_json(&mut out_rx, "raced EnqueuePrompt must reply cancelled").await;
    assert_eq!(raced_resp["id"], json!(13));
    assert_eq!(raced_resp["result"]["stopReason"], json!("cancelled"));

    _ = cmd_tx.send(SessionCommand::Shutdown);
    worker_task.await.expect("join worker");
    plugin_release.notify_one();
    _ = client.shutdown().await;
}

#[tokio::test]
async fn prompt_completion_preserves_pending_permission_for_spawned_plugin_command() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, router), perm_handler) =
        make_worker(dir.path(), "s-perm-survive", Vec::new(), None, false);

    let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent);
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("perm".to_owned(), manifest.commands)]);

    let (stream_tx, agent_stream) = unbounded_agent_stream();
    let (steering_tx, _steering_rx) = steering_channel();

    let drive_task = tokio::spawn(async move {
        let outcome = worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &ToolRegistry::new(),
                agent_stream,
                CancellationToken::new(),
                steering_tx,
                DetachHandle::new(),
            )
            .await;
        (worker, outcome)
    });

    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(10)),
            reply_to: writer,
            user_message: Message::user("/perm:run"),
        }))
        .expect("send in-flight plugin command");

    let perm_msg = recv_json(&mut out_rx, "plugin permission request should arrive").await;
    assert_eq!(perm_msg["method"], json!("session/request_permission"));
    let req_id = perm_msg["id"].as_str().expect("perm req id").to_owned();

    stream_tx
        .send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        })
        .expect("finish active prompt stream");
    let (worker, outcome) = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
        .await
        .expect("drive_task should finish")
        .expect("join drive_task");
    assert!(matches!(
        outcome,
        PromptOutcome::Done(CompletedPromptTurn {
            stop_reason: "end_turn",
            ..
        })
    ));

    allow_permission(&router, &req_id).await;

    let mut saw_allow = false;
    let mut saw_done = false;
    for _ in 0..2 {
        let msg = recv_json(&mut out_rx, "plugin reply should arrive after approval").await;
        if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk") {
            assert_eq!(
                msg["params"]["update"]["content"]["text"],
                json!("decision=allow")
            );
            saw_allow = true;
        } else if msg["id"] == json!(10) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_done = true;
        }
    }
    assert!(saw_allow && saw_done);

    drop(worker);
    _ = client.shutdown().await;
}

#[tokio::test]
async fn idle_doctor_completion_preserves_pending_permission_for_spawned_plugin_command() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, router), perm_handler) =
        make_worker(dir.path(), "s-idle-perm-survive", Vec::new(), None, false);

    let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;
    let doctor_started = Arc::new(Notify::new());
    let doctor_release = Arc::new(Notify::new());
    let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
        started: Arc::clone(&doctor_started),
        release: Arc::clone(&doctor_release),
    });
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
    worker.command_catalog =
        HeadlessCommandCatalog::build(true, &[("perm".to_owned(), manifest.commands)]);

    let doctor_writer = writer.clone();
    let worker_task = tokio::spawn(worker.run());
    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(1)),
            reply_to: doctor_writer,
            user_message: Message::user("/doctor"),
        }))
        .expect("send /doctor");

    tokio::time::timeout(std::time::Duration::from_secs(2), doctor_started.notified())
        .await
        .expect("doctor should start");

    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(10)),
            reply_to: writer,
            user_message: Message::user("/perm:run"),
        }))
        .expect("send in-flight plugin command");

    let perm_msg = recv_json(&mut out_rx, "plugin permission request should arrive").await;
    assert_eq!(perm_msg["method"], json!("session/request_permission"));
    let req_id = perm_msg["id"].as_str().expect("perm req id").to_owned();

    doctor_release.notify_one();
    allow_permission(&router, &req_id).await;

    let mut saw_doctor_done = false;
    let mut saw_allow = false;
    let mut saw_plugin_done = false;
    while !(saw_doctor_done && saw_allow && saw_plugin_done) {
        let msg = recv_json(&mut out_rx, "doctor and plugin replies should arrive").await;
        if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk")
            && msg["params"]["update"]["content"]["text"] == json!("decision=allow")
        {
            saw_allow = true;
        } else if msg["id"] == json!(1) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_doctor_done = true;
        } else if msg["id"] == json!(10) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_plugin_done = true;
        }
    }

    _ = cmd_tx.send(SessionCommand::Shutdown);
    tokio::time::timeout(std::time::Duration::from_secs(2), worker_task)
        .await
        .expect("worker_task should finish")
        .expect("join worker_task");
    _ = client.shutdown().await;
}

#[tokio::test]
async fn idle_plugin_command_with_manifest_triggers_refresh_callback_and_command_update() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _perm_handler) =
        make_worker(dir.path(), "s-idle-manifest", Vec::new(), None, false);

    let (client, initial_manifest) = connect_manifest_refresh_plugin().await;
    let refreshed_events = Arc::new(Mutex::new(Vec::<(
        String,
        Option<Vec<ox_core::prompt::PromptSection>>,
    )>::new()));
    let refreshed_hook = Arc::clone(&refreshed_events);

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session =
        AcpSession::new(agent).with_on_plugin_manifest_refresh(move |_agent, plugin, sections| {
            refreshed_hook
                .lock()
                .expect("lock refreshed")
                .push((plugin.to_owned(), sections));
        });
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("mcp".to_owned(), initial_manifest.commands)]);

    let status = worker
        .handle_prompt_submission(QueuedPrompt {
            client_id: 1,
            id: Some(json!(20)),
            reply_to: writer,
            user_message: Message::user("/mcp reconnect"),
        })
        .await;
    assert_ne!(status, WriteStatus::Closed);

    let next_cmd = tokio::time::timeout(std::time::Duration::from_secs(2), worker.cmd_rx.recv())
        .await
        .expect("RefreshPluginManifest should be dispatched")
        .expect("channel open");
    assert!(!worker.handle_idle_command(next_cmd).await);

    let mut saw_commands_update = false;
    let mut saw_done = false;
    while !(saw_commands_update && saw_done) {
        let msg = recv_json(&mut out_rx, "idle manifest refresh frames").await;
        if msg["params"]["update"]["sessionUpdate"] == json!("available_commands_update") {
            let names: Vec<&str> = msg["params"]["update"]["availableCommands"]
                .as_array()
                .expect("availableCommands")
                .iter()
                .filter_map(|cmd| cmd["name"].as_str())
                .collect();
            assert!(names.contains(&"remote:review"), "names: {names:?}");
            saw_commands_update = true;
        } else if msg["id"] == json!(20) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_done = true;
        }
    }

    {
        let recorded = refreshed_events.lock().expect("lock refreshed");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "mcp");
        assert_eq!(
            recorded[0].1.as_ref().map(Vec::len),
            Some(1),
            "refreshed prompt sections should be forwarded"
        );
    }

    drop(worker);
    _ = client.shutdown().await;
}

#[tokio::test]
async fn in_flight_plugin_command_with_manifest_dispatches_refresh_on_worker_loop() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _perm_handler) =
        make_worker(dir.path(), "s-inflight-manifest", Vec::new(), None, false);

    let (client, initial_manifest) = connect_manifest_refresh_plugin().await;
    let refreshed_events = Arc::new(Mutex::new(Vec::<(
        String,
        Option<Vec<ox_core::prompt::PromptSection>>,
    )>::new()));
    let refreshed_hook = Arc::clone(&refreshed_events);

    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session =
        AcpSession::new(agent).with_on_plugin_manifest_refresh(move |_agent, plugin, sections| {
            refreshed_hook
                .lock()
                .expect("lock refreshed")
                .push((plugin.to_owned(), sections));
        });
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("mcp".to_owned(), initial_manifest.commands)]);

    let status = worker
        .handle_prompt_submission(QueuedPrompt {
            client_id: 1,
            id: Some(json!(21)),
            reply_to: writer,
            user_message: Message::user("/mcp reconnect"),
        })
        .await;
    assert_ne!(status, WriteStatus::Closed);

    let next_cmd = tokio::time::timeout(std::time::Duration::from_secs(2), worker.cmd_rx.recv())
        .await
        .expect("RefreshPluginManifest should be dispatched")
        .expect("channel open");
    assert!(
        matches!(next_cmd, SessionCommand::RefreshPluginManifest { ref plugin_name, .. } if plugin_name == "mcp")
    );
    assert!(
        worker
            .handle_in_flight_command(next_cmd, None, None, None)
            .await
            .is_none()
    );

    let mut saw_commands_update = false;
    let mut saw_done = false;
    while !(saw_commands_update && saw_done) {
        let msg = recv_json(&mut out_rx, "in-flight manifest refresh frames").await;
        if msg["params"]["update"]["sessionUpdate"] == json!("available_commands_update") {
            let names: Vec<&str> = msg["params"]["update"]["availableCommands"]
                .as_array()
                .expect("availableCommands")
                .iter()
                .filter_map(|cmd| cmd["name"].as_str())
                .collect();
            assert!(names.contains(&"remote:review"), "names: {names:?}");
            saw_commands_update = true;
        } else if msg["id"] == json!(21) {
            assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
            saw_done = true;
        }
    }

    {
        let recorded = refreshed_events.lock().expect("lock refreshed");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "mcp");
        assert_eq!(recorded[0].1.as_ref().map(Vec::len), Some(1));
    }

    drop(cmd_tx);
    drop(worker);
    _ = client.shutdown().await;
}

#[tokio::test]
async fn headless_acp_handles_command_action_and_none_output_modes_inline_and_in_flight() {
    let cases = [
        ("command", "/compact", Some("`command`")),
        ("action", "toggle-expand", Some("`action`")),
        ("none", "", None),
    ];

    for (mode, content, expected_err_substr) in cases {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, (writer, _), _perm_handler) =
            make_worker(dir.path(), "s-output-modes", Vec::new(), None, false);

        let mut manifest = PluginManifest::new("launcher", "0.1.0");
        manifest.commands = vec![PluginCommand {
            name: "pick".into(),
            description: "Test picker".into(),
            default_keybinding: None,
            arguments: Vec::new(),
            inline_trigger: None,
        }];
        let mode_str = mode.to_owned();
        let content_str = content.to_owned();
        let client = Arc::new(
            ScriptedPlugin::new(manifest.clone())
                .on_request("command/invoke", move |_| {
                    ox_core::test_support::ScriptedReply::Result(json!({
                        "content": content_str.clone(),
                        "mode": mode_str.clone(),
                    }))
                })
                .connect()
                .await
                .expect("connect scripted plugin"),
        );

        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent);
        worker.command_catalog =
            HeadlessCommandCatalog::build(false, &[("launcher".to_owned(), manifest.commands)]);

        let queued = QueuedPrompt {
            client_id: 1,
            id: Some(json!(99)),
            reply_to: writer,
            user_message: Message::user("/launcher:pick"),
        };

        assert_ne!(
            worker.handle_prompt_submission(queued).await,
            WriteStatus::Closed
        );

        let mut chunks = String::new();
        loop {
            let msg = recv_json(&mut out_rx, "output mode frames").await;
            if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk")
                && let Some(text) = msg["params"]["update"]["content"]["text"].as_str()
            {
                chunks.push_str(text);
            } else if msg["id"] == json!(99) {
                assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
                break;
            }
        }

        match expected_err_substr {
            Some(substr) => assert!(
                chunks.contains(substr)
                    && chunks.contains("`/launcher:pick`")
                    && chunks.contains("not supported in headless ACP"),
                "mode={mode}: got `{chunks}`"
            ),
            None => assert_eq!(chunks, "", "mode=none should emit empty text"),
        }

        drop(cmd_tx);
        drop(worker);
        _ = client.shutdown().await;
    }
}

#[tokio::test]
async fn idle_queued_manifest_refresh_updates_commands_and_invokes_callback() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, _permissions, _perm_handler) =
        make_worker(dir.path(), "s-idle-queued-refresh", Vec::new(), None, false);
    let (client, initial_manifest) = connect_manifest_refresh_plugin().await;
    let refreshed_events = Arc::new(Mutex::new(Vec::<(
        String,
        Option<Vec<ox_core::prompt::PromptSection>>,
    )>::new()));
    let refreshed_hook = Arc::clone(&refreshed_events);
    let mut agent = AgentTestBuilder::new(dir.path()).build();
    agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
        Arc::clone(&client),
    ]))));
    worker.session =
        AcpSession::new(agent).with_on_plugin_manifest_refresh(move |_agent, plugin, sections| {
            refreshed_hook
                .lock()
                .expect("lock refreshed")
                .push((plugin.to_owned(), sections));
        });
    worker.command_catalog =
        HeadlessCommandCatalog::build(false, &[("mcp".to_owned(), initial_manifest.commands)]);

    let should_exit = worker
        .handle_idle_command(SessionCommand::RefreshPluginManifest {
            plugin_name: "mcp".to_owned(),
            refreshed_prompt_sections: None,
        })
        .await;
    assert!(!should_exit);

    let update = recv_json(&mut out_rx, "idle queued refresh commands update").await;
    assert_eq!(
        update["params"]["update"]["sessionUpdate"],
        json!("available_commands_update")
    );
    {
        let recorded = refreshed_events.lock().expect("lock refreshed");
        assert_eq!(recorded.as_slice(), &[("mcp".to_owned(), None)]);
    }
    drop(worker);
    _ = client.shutdown().await;
}

#[tokio::test]
async fn manifest_refresh_forwards_none_when_dynamic_sections_unsupported_or_error() {
    let dir = TempDir::new().expect("tempdir");
    for (case_name, dynamic_cap) in [("static_capability", false), ("dynamic_query_error", true)] {
        let (mut worker, _cmd_tx, mut out_rx, (writer, _), _perm_handler) =
            make_worker(dir.path(), case_name, Vec::new(), None, false);

        let mut initial = ox_core::plugin::PluginManifest::new("mcp", "0.2.0");
        initial.capabilities.dynamic_prompt_sections = dynamic_cap;
        initial.commands.push(ox_core::plugin::PluginCommand {
            name: "mcp".into(),
            description: "Manage MCP servers".into(),
            default_keybinding: None,
            arguments: Vec::new(),
            inline_trigger: None,
        });
        let refreshed = initial.clone();
        let prompt_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompt_calls_handler = Arc::clone(&prompt_calls);
        let client = Arc::new(
            ox_core::test_support::ScriptedPlugin::new(initial.clone())
                .on_request("command/invoke", move |_params| {
                    ox_core::test_support::ScriptedReply::Result(json!({
                        "content": "Reconnected.",
                        "mode": "markdown",
                        "manifest": refreshed.clone(),
                    }))
                })
                .on_request("prompt/sections", move |_params| {
                    prompt_calls_handler.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ox_core::test_support::ScriptedReply::Error(
                        ox_jsonrpc::RpcError::internal_error("prompt sections unavailable"),
                    )
                })
                .connect()
                .await
                .expect("connect plugin"),
        );

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_hook = Arc::clone(&recorded);
        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent).with_on_plugin_manifest_refresh(
            move |_agent, plugin, sections| {
                recorded_hook
                    .lock()
                    .expect("lock recorded")
                    .push((plugin.to_owned(), sections));
            },
        );
        worker.command_catalog =
            HeadlessCommandCatalog::build(false, &[("mcp".to_owned(), initial.commands)]);

        let status = worker
            .handle_prompt_submission(QueuedPrompt {
                client_id: 1,
                id: Some(json!(30)),
                reply_to: writer,
                user_message: Message::user("/mcp reconnect"),
            })
            .await;
        assert_ne!(status, WriteStatus::Closed, "{case_name}");

        let next_cmd =
            tokio::time::timeout(std::time::Duration::from_secs(2), worker.cmd_rx.recv())
                .await
                .expect("RefreshPluginManifest should be dispatched")
                .expect("channel open");
        assert!(!worker.handle_idle_command(next_cmd).await, "{case_name}");

        loop {
            let msg = recv_json(&mut out_rx, case_name).await;
            if msg["id"] == json!(30) {
                assert_eq!(
                    msg["result"]["stopReason"],
                    json!("end_turn"),
                    "{case_name}"
                );
                break;
            }
        }

        assert_eq!(
            recorded.lock().expect("lock recorded").as_slice(),
            &[("mcp".to_owned(), None)],
            "{case_name}"
        );
        assert_eq!(
            prompt_calls.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(dynamic_cap),
            "{case_name}: prompt/sections should only be queried when dynamic capability is true"
        );

        drop(worker);
        _ = client.shutdown().await;
    }
}

async fn connect_manifest_refresh_plugin() -> (
    Arc<ox_core::plugin::PluginClient>,
    ox_core::plugin::PluginManifest,
) {
    let mut initial = ox_core::plugin::PluginManifest::new("mcp", "0.2.0");
    initial.capabilities.dynamic_prompt_sections = true;
    initial.commands.push(ox_core::plugin::PluginCommand {
        name: "mcp".into(),
        description: "Manage MCP servers".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });

    let mut refreshed = initial.clone();
    refreshed.commands.push(ox_core::plugin::PluginCommand {
        name: "remote:review".into(),
        description: "Review PR".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let dynamic_section = ox_core::prompt::PromptSection {
        name: "mcp_tools".into(),
        content: "## MCP Tools".into(),
    };
    refreshed.prompt_sections.push(dynamic_section.clone());

    let manifest_for_reply = refreshed.clone();
    let client = ox_core::test_support::ScriptedPlugin::new(initial.clone())
        .on_request("command/invoke", move |_params| {
            ox_core::test_support::ScriptedReply::Result(json!({
                "content": "Reconnected MCP servers.",
                "mode": "markdown",
                "manifest": manifest_for_reply.clone(),
            }))
        })
        .on_request("prompt/sections", move |_params| {
            ox_core::test_support::ScriptedReply::Result(json!({
                "sections": [dynamic_section.clone()],
            }))
        })
        .connect()
        .await
        .expect("connect scripted manifest plugin");
    (Arc::new(client), initial)
}

fn build_two_tier_pricing_resolver(
    wire: Arc<dyn ox_core::client::Wire>,
) -> (
    ox_core::subagent::ResolvedModelTarget,
    Arc<ox_core::subagent::ConfigModelResolver>,
) {
    let cheap_pricing = ox_core::catalog::ModelPricing {
        input: 1.0,
        output: 0.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    let expensive_pricing = ox_core::catalog::ModelPricing {
        input: 10.0,
        output: 0.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    let cheap_target = ox_core::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: Some(cheap_pricing),
        display_name: None,
        context_window: Some(100_000),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        TEST_PROVIDER.to_owned(),
        ox_core::config::ProviderConfig {
            wire: ox_core::config::ProviderWire::OpenAi,
            base_url: Some("http://127.0.0.1:9".to_owned()),
            api_key: Some("test-key".to_owned()),
            api_key_file: None,
            auth_plugin: None,
            auth_account: None,
            auth_command: None,
            extra_headers: std::collections::BTreeMap::new(),
            wire_hints: ox_core::config::ProviderWireHints::default(),
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            proxy_url: None,
            proxy_url_file: None,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        },
    );
    let mut models = std::collections::BTreeMap::new();
    models.insert(
        "cheap".to_owned(),
        ox_core::config::ModelConfig {
            provider: TEST_PROVIDER.to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            pricing: Some(cheap_pricing),
            context_window: Some(100_000),
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
        },
    );
    models.insert(
        "expensive".to_owned(),
        ox_core::config::ModelConfig {
            provider: TEST_PROVIDER.to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            pricing: Some(expensive_pricing),
            context_window: Some(200_000),
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
        },
    );
    let resolver = Arc::new(
        ox_core::subagent::ConfigModelResolver::new(
            wire,
            Some(TEST_PROVIDER.to_owned()),
            cheap_target.clone(),
            providers,
            models,
            std::collections::BTreeMap::new(),
            ox_core::catalog::ModelCatalog::default(),
        )
        .with_default_model_key(Some("cheap".to_owned())),
    );
    (cheap_target, resolver)
}

#[tokio::test]
async fn write_usage_update_accumulates_cost_per_turn_across_model_switch() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-cost-switch", Vec::new(), None, false);

    let (cheap_target, resolver) =
        build_two_tier_pricing_resolver(Arc::clone(worker.session.agent().wire()));
    worker.session.agent_mut().apply_model_target(&cheap_target);
    worker.session = worker
        .session
        .with_model_resolver(resolver)
        .with_active_model_key("cheap");

    let turn_usage = Usage {
        input_tokens: 1_000,
        ..Usage::default()
    };

    let (stream_tx_1, agent_stream_1) = unbounded_agent_stream();
    let (steering_tx_1, _steering_rx_1) = steering_channel();
    let drive_1 = tokio::spawn(async move {
        let outcome = worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &ToolRegistry::new(),
                agent_stream_1,
                CancellationToken::new(),
                steering_tx_1,
                DetachHandle::new(),
            )
            .await;
        (worker, outcome)
    });

    cmd_tx
        .send(SessionCommand::SetConfigOption {
            id: Some(json!(99)),
            reply_to: writer,
            config_id: "model".to_owned(),
            value: "expensive".to_owned(),
        })
        .expect("send mid-turn model switch");
    loop {
        let msg = recv_json(&mut out_rx, "mid-turn model switch reply").await;
        if msg.get("id") == Some(&json!(99)) {
            assert!(msg.get("error").is_none(), "switch must succeed: {msg}");
            break;
        }
    }

    stream_tx_1
        .send(AgentEvent::TurnUsage(turn_usage))
        .expect("send turn 1 usage");
    stream_tx_1
        .send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        })
        .expect("finish turn 1");
    let (mut worker, _) = drive_1.await.expect("join turn 1");

    let usage_1 = recv_json(&mut out_rx, "turn 1 usage_update").await;
    assert_eq!(usage_1["params"]["update"]["size"], json!(100_000));
    assert_eq!(usage_1["params"]["update"]["cost"]["amount"], json!(0.001));

    let (stream_tx_2, agent_stream_2) = unbounded_agent_stream();
    let (steering_tx_2, _steering_rx_2) = steering_channel();
    stream_tx_2
        .send(AgentEvent::TurnUsage(turn_usage))
        .expect("send turn 2 usage");
    stream_tx_2
        .send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        })
        .expect("finish turn 2");
    _ = worker
        .drive_prompt_stream(
            Some((1, &json!(2))),
            &ToolRegistry::new(),
            agent_stream_2,
            CancellationToken::new(),
            steering_tx_2,
            DetachHandle::new(),
        )
        .await;

    let usage_2 = recv_json(&mut out_rx, "turn 2 usage_update").await;
    assert_eq!(usage_2["params"]["update"]["size"], json!(200_000));
    assert_eq!(usage_2["params"]["update"]["cost"]["amount"], json!(0.011));
}

#[tokio::test]
async fn prompt_rejected_returns_error_and_skips_persistence_on_normal_and_cancel_paths() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session(
            "s-reject",
            "Reject test",
            TEST_MODEL,
            &dir.path().display().to_string(),
        )
        .expect("create session");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) = make_worker(
        dir.path(),
        "s-reject",
        Vec::new(),
        Some(Arc::clone(&store)),
        false,
    );

    let (stream_tx, agent_stream) = unbounded_agent_stream();
    let (steering_tx, _steering_rx) = steering_channel();
    stream_tx
        .send(AgentEvent::PromptRejected {
            reason: "blocked by policy".to_owned(),
        })
        .expect("send PromptRejected");
    drop(stream_tx);

    let outcome = worker
        .drive_prompt_stream(
            Some((1, &json!(1))),
            &ToolRegistry::new(),
            agent_stream,
            CancellationToken::new(),
            steering_tx,
            DetachHandle::new(),
        )
        .await;
    assert!(matches!(
        outcome,
        PromptOutcome::Error {
            ref message,
            compacted: false,
            saw_steering_injected: false,
            saw_assistant_output: false,
            peer_mail_injected: 0,
        } if message == "Blocked by hook: blocked by policy"
    ));

    // Cancel-drain observing PromptRejected must also skip fallback user persistence.
    let (cancel_tx, mut cancel_stream) = unbounded_agent_stream();
    cancel_tx
        .send(AgentEvent::PromptRejected {
            reason: "blocked during cancel".to_owned(),
        })
        .expect("send PromptRejected during cancel");
    drop(cancel_tx);

    let (cancel_steering_tx, _cancel_steering_rx) = steering_channel();
    let cancel_outcome = worker
        .cancel_and_drain(
            &CancellationToken::new(),
            &cancel_steering_tx,
            &mut std::collections::HashSet::new(),
            &mut cancel_stream,
            ActiveTurnState::default(),
            WorkerControl::Continue,
        )
        .await;
    let PromptOutcome::Done(done) = cancel_outcome else {
        panic!("expected Done outcome from cancel_and_drain");
    };
    assert!(done.prompt_rejected);
    assert!(
        !worker
            .finish_prompt_turn(
                FinishPromptTurn {
                    id: Some(json!(2)),
                    reply_to: Some(&writer),
                    pre_turn_len: 0,
                    session_close_count_before: 0,
                    user_message: Message::user("blocked prompt"),
                    origin: SteeringOrigin::User,
                },
                done,
            )
            .await
    );
    let reply = recv_json(&mut out_rx, "cancel reply").await;
    assert_eq!(reply["result"]["stopReason"], json!("cancelled"));
    assert_eq!(worker.messages, Vec::new());
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_messages("s-reject")
            .expect("load messages"),
        Vec::new()
    );
}

#[tokio::test]
async fn steering_rejected_emits_notice_or_thought_chunk_fallback() {
    let dir = TempDir::new().expect("tempdir");
    for notices_cap in [true, false] {
        let (mut worker, _cmd_tx, mut out_rx, (outbound, client_router), _) =
            make_worker(dir.path(), "s-steer-reject", Vec::new(), None, false);
        client_router.attach_initial(
            1,
            AttachMode::Interactive,
            outbound,
            AcpClientCapabilities {
                session: ClientSessionCapabilities {
                    notices: notices_cap,
                    ..ClientSessionCapabilities::default()
                },
                ..AcpClientCapabilities::default()
            },
        );

        let status = worker
            .write_agent_update(
                &ToolRegistry::new(),
                &mut HashMap::new(),
                AgentEvent::SteeringRejected {
                    reason: "blocked steer".to_owned(),
                },
            )
            .await;
        assert_eq!(status, WriteStatus::Written);

        let msg = recv_json(&mut out_rx, "steering rejected update").await;
        let update = &msg["params"]["update"];
        if notices_cap {
            assert_eq!(update["sessionUpdate"], json!("notice"));
            assert_eq!(update["level"], json!("warning"));
            assert_eq!(update["message"], json!("Blocked by hook: blocked steer"));
        } else {
            assert_eq!(update["sessionUpdate"], json!("agent_thought_chunk"));
            assert_eq!(
                update["content"]["text"],
                json!("Blocked by hook: blocked steer")
            );
        }
    }
}

#[tokio::test]
async fn acp_plugin_prompt_command_populates_user_message_context_tags() {
    let dir = TempDir::new().expect("tempdir");
    let mut manifest = PluginManifest::new("skills", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "review".to_owned(),
        description: "Review code".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: Some("$".to_owned()),
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/invoke", |params| {
                let args = params["args"].as_str().unwrap_or("");
                ox_core::test_support::ScriptedReply::Result(json!({
                    "content": format!("Check edge cases for {args}."),
                    "mode": "prompt",
                    "context_tags": ["skill:review"],
                }))
            })
            .connect()
            .await
            .expect("connect skills plugin"),
    );

    let (mut worker, _cmd_tx, _out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-acp-skill", Vec::new(), None, false);
    let agent = AgentTestBuilder::new(dir.path())
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![Arc::clone(
            &client,
        )])));
    worker.session = AcpSession::new(agent);
    let (catalog, _) = crate::commands::build_session_commands(&worker.session).await;
    worker.command_catalog = catalog;

    let queued = QueuedPrompt {
        client_id: 1,
        id: Some(json!(1)),
        reply_to: writer,
        user_message: Message::user("/skills:review src/lib.rs"),
    };
    assert_ne!(
        worker.handle_prompt_submission(queued).await,
        WriteStatus::Closed
    );

    let next_cmd = tokio::time::timeout(std::time::Duration::from_secs(2), worker.cmd_rx.recv())
        .await
        .expect("EnqueuePrompt should be dispatched")
        .expect("channel open");
    assert!(!worker.handle_idle_command(next_cmd).await);

    let Some(super::QueuedWork::Prompt(expanded)) = worker.prompt_queue.pop_front() else {
        panic!("expected queued plugin prompt");
    };
    assert_eq!(expanded.user_message.context_tags, vec!["skill:review"]);
    assert!(
        crate::commands::leading_prompt_text(&expanded.user_message)
            .expect("expanded prompt text")
            .contains("Check edge cases for src/lib.rs.")
    );
    _ = client.shutdown().await;
}

#[tokio::test]
async fn tool_progress_updates_in_flight_title_and_restores_base_title_on_result() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, _, _) =
        make_worker(dir.path(), "s-tool-progress", Vec::new(), None, false);
    let tools = ToolRegistry::new();
    let mut tool_calls = HashMap::new();

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolCallStart {
                    id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    arguments: json!({ "prompt": "audit crate" }),
                    summary: Some("audit crate".to_owned()),
                },
            )
            .await,
        WriteStatus::Written
    );
    let start_msg = recv_json(&mut out_rx, "tool_call start").await;
    assert_eq!(
        start_msg["params"]["update"]["title"],
        json!("invoke_subagent: audit crate")
    );

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolProgress {
                    call_id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    detail: "turn 1 · grep".to_owned(),
                },
            )
            .await,
        WriteStatus::Written
    );
    let progress_msg = recv_json(&mut out_rx, "tool_call_update progress").await;
    assert_eq!(
        progress_msg["params"]["update"],
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "title": "invoke_subagent: audit crate (turn 1 · grep)",
            "status": "in_progress",
        })
    );

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolResult {
                    call_id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    content: "done".to_owned(),
                    is_error: false,
                    display: None,
                },
            )
            .await,
        WriteStatus::Written
    );
    let result_msg = recv_json(&mut out_rx, "tool_call_update result").await;
    assert_eq!(
        result_msg["params"]["update"]["sessionUpdate"],
        json!("tool_call_update")
    );
    assert_eq!(
        result_msg["params"]["update"]["toolCallId"],
        json!("call_1")
    );
    assert_eq!(
        result_msg["params"]["update"]["title"],
        json!("invoke_subagent: audit crate")
    );
    assert_eq!(result_msg["params"]["update"]["status"], json!("completed"));
}

#[tokio::test]
async fn tool_progress_ignores_unknown_blank_and_post_result_updates() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, _, _) =
        make_worker(dir.path(), "s-tool-progress-drop", Vec::new(), None, false);
    let tools = ToolRegistry::new();
    let mut tool_calls = HashMap::new();

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolCallStart {
                    id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    arguments: json!({ "prompt": "audit crate" }),
                    summary: Some("audit crate".to_owned()),
                },
            )
            .await,
        WriteStatus::Written
    );
    _ = recv_json(&mut out_rx, "tool_call start").await;

    for (call_id, detail) in [("unknown", "turn 1 · thinking"), ("call_1", "   \n\t ")] {
        assert_eq!(
            worker
                .write_agent_update(
                    &tools,
                    &mut tool_calls,
                    AgentEvent::ToolProgress {
                        call_id: call_id.to_owned(),
                        name: "invoke_subagent".to_owned(),
                        detail: detail.to_owned(),
                    },
                )
                .await,
            WriteStatus::Written
        );
    }
    assert_eq!(drain_outbound(&mut out_rx), Vec::<Value>::new());

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolResult {
                    call_id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    content: "done".to_owned(),
                    is_error: false,
                    display: None,
                },
            )
            .await,
        WriteStatus::Written
    );
    _ = recv_json(&mut out_rx, "tool_call_update result").await;

    assert_eq!(
        worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::ToolProgress {
                    call_id: "call_1".to_owned(),
                    name: "invoke_subagent".to_owned(),
                    detail: "turn 2 · late".to_owned(),
                },
            )
            .await,
        WriteStatus::Written
    );
    assert_eq!(drain_outbound(&mut out_rx), Vec::<Value>::new());
}

#[tokio::test]
async fn rpc_compact_cancellation_and_failure_follow_compact_result_schema() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-compact", Vec::new(), None, true);

    worker.prompt_queue.push_back(QueuedWork::Compact {
        client_id: 1,
        id: Some(json!(10)),
        reply_to: writer.clone(),
        focus: None,
        mode: CompactReplyMode::Rpc,
    });
    assert_eq!(
        worker.cancel_queued_prompt_by_id(1, &json!(10)).await,
        WriteStatus::Written
    );
    let queued_cancel = drain_outbound(&mut out_rx);
    assert_eq!(queued_cancel.len(), 1);
    assert_eq!(queued_cancel[0]["id"], 10);
    assert_eq!(
        queued_cancel[0]["result"],
        json!({ "compacted": false, "reason": "cancelled" })
    );

    worker.prompt_queue.push_back(QueuedWork::Compact {
        client_id: 1,
        id: Some(json!(11)),
        reply_to: writer.clone(),
        focus: None,
        mode: CompactReplyMode::Rpc,
    });
    assert_eq!(worker.cancel_queued_prompts().await, WriteStatus::Written);
    let all_cancel = drain_outbound(&mut out_rx);
    assert_eq!(all_cancel.len(), 1);
    assert_eq!(all_cancel[0]["id"], 11);
    assert_eq!(
        all_cancel[0]["result"],
        json!({ "compacted": false, "reason": "cancelled" })
    );

    assert!(
        !worker
            .finish_compact(Some(json!(12)), &writer, None, CompactReplyMode::Rpc)
            .await
    );
    let active_cancel = drain_outbound(&mut out_rx);
    assert_eq!(active_cancel.len(), 1);
    assert_eq!(active_cancel[0]["id"], 12);
    assert_eq!(
        active_cancel[0]["result"],
        json!({ "compacted": false, "reason": "cancelled" })
    );

    assert!(
        !worker
            .finish_compact(
                Some(json!(13)),
                &writer,
                Some(Err(CompactionError::EmptySummary)),
                CompactReplyMode::Rpc,
            )
            .await
    );
    let failed_frames = drain_outbound(&mut out_rx);
    assert_eq!(failed_frames.len(), 2);
    assert_eq!(
        failed_frames[0]["params"]["update"]["sessionUpdate"],
        "compaction_update"
    );
    assert_eq!(failed_frames[0]["params"]["update"]["status"], "failed");
    assert_eq!(failed_frames[1]["id"], 13);
    assert_eq!(
        failed_frames[1]["error"]["code"],
        ox_jsonrpc::INTERNAL_ERROR
    );
}

#[tokio::test]
async fn restrict_to_read_only_survives_plugin_manifest_refresh() {
    let dir = TempDir::new().expect("tempdir");
    let mut manifest = PluginManifest::new("helper", "0.1.0");
    manifest.commands = vec![PluginCommand {
        name: "ping".to_owned(),
        description: "ping".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    }];
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect helper plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![client]));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(
        ox_core::test_support::StubTool::new("read").read_only(),
    ));
    tools.register(Arc::new(ox_core::test_support::StubTool::new("write")));
    let agent = AgentTestBuilder::new(dir.path())
        .tools(tools)
        .build()
        .with_plugins(plugins);
    let mut session = AcpSession::new(agent).with_on_plugin_manifest_refresh(|agent, _, _| {
        let mut rebuilt = ToolRegistry::new();
        rebuilt.register(Arc::new(
            ox_core::test_support::StubTool::new("read").read_only(),
        ));
        rebuilt.register(Arc::new(ox_core::test_support::StubTool::new("write")));
        agent.set_tools(Arc::new(rebuilt));
    });
    session.restrict_to_read_only();
    assert!(session.agent().tools().get("read").is_some());
    assert!(session.agent().tools().get("write").is_none());

    let (mut worker, _cmd_tx, _out_rx, _, _) =
        make_worker(dir.path(), "s-ro", Vec::new(), None, false);
    worker.session = session;
    assert_eq!(
        worker.apply_plugin_manifest_refresh("helper", None).await,
        WriteStatus::Written
    );
    assert!(worker.session.agent().tools().get("read").is_some());
    assert!(worker.session.agent().tools().get("write").is_none());
}

#[tokio::test]
async fn publish_plugin_notice_emits_keyed_accent_and_clear_updates() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (outbound, client_router), _) =
        make_worker(dir.path(), "s-notice", Vec::new(), None, false);
    client_router.attach_initial(
        1,
        AttachMode::Interactive,
        outbound.clone(),
        AcpClientCapabilities {
            session: ClientSessionCapabilities {
                notices: true,
                ..ClientSessionCapabilities::default()
            },
            ..AcpClientCapabilities::default()
        },
    );

    let status = worker
        .handle_shared_command(SessionCommand::PublishPluginNotice(PluginNoticeEvent {
            plugin_name: "goal".to_owned(),
            params: HostNoticeParams {
                key: "active".to_owned(),
                message: Some("Goal loop active".to_owned()),
                started_at_ms: Some(1_700_000_000_000),
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            },
        }))
        .await;
    assert_eq!(status, WriteStatus::Written);

    let msg = recv_json(&mut out_rx, "accent plugin notice").await;
    let update = &msg["params"]["update"];
    assert_eq!(update["sessionUpdate"], json!("notice"));
    assert_eq!(update["key"], json!("plugin.notice.goal.active"));
    assert_eq!(update["level"], json!("accent"));
    assert_eq!(update["message"], json!("Goal loop active"));
    assert_eq!(update["startedAtMs"], json!(1_700_000_000_000_i64));

    let clear_status = worker
        .handle_shared_command(SessionCommand::PublishPluginNotice(PluginNoticeEvent {
            plugin_name: "goal".to_owned(),
            params: HostNoticeParams {
                key: "active".to_owned(),
                message: None,
                started_at_ms: None,
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            },
        }))
        .await;
    assert_eq!(clear_status, WriteStatus::Written);

    let clear_msg = recv_json(&mut out_rx, "clear plugin notice").await;
    let clear_update = &clear_msg["params"]["update"];
    assert_eq!(clear_update["sessionUpdate"], json!("notice"));
    assert_eq!(clear_update["key"], json!("plugin.notice.goal.active"));
    assert_eq!(clear_update["level"], json!("accent"));
    assert!(clear_update.get("message").is_none());

    // Without the `notices` capability, keyed plugin notices are omitted without fallback.
    client_router.attach_initial(
        1,
        AttachMode::Interactive,
        outbound,
        AcpClientCapabilities::default(),
    );
    let skipped = worker
        .handle_shared_command(SessionCommand::PublishPluginNotice(PluginNoticeEvent {
            plugin_name: "goal".to_owned(),
            params: HostNoticeParams {
                key: "active".to_owned(),
                message: Some("Hidden".to_owned()),
                started_at_ms: None,
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            },
        }))
        .await;
    assert_eq!(skipped, WriteStatus::Written);
    assert!(out_rx.try_recv().is_err());
}

#[tokio::test]
async fn steering_injected_preserves_peer_mail_display_and_user_attachments() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (_writer, _), _) =
        make_worker(dir.path(), "s-steer-wire", Vec::new(), None, false);
    let tools = ToolRegistry::new();
    let mut tool_calls = HashMap::new();

    let notification = ox_core::message::BackgroundNotification::Subagent(
        ox_core::message::SubagentNotification {
            agent_name: "researcher".to_owned(),
            description: "check docs".to_owned(),
            status: ox_core::message::SubagentNotificationStatus::Completed,
            summary: "done".to_owned(),
            detail: "detailed output".to_owned(),
        },
    );
    let peer_msg = Message::user("raw peer body").with_display(
        ox_core::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![notification.clone()],
        },
    );
    let status = worker
        .write_agent_update(
            &tools,
            &mut tool_calls,
            AgentEvent::SteeringInjected {
                message: peer_msg,
                mode: SteeringMode::Queue,
                origin: ox_core::agent::SteeringOrigin::PeerMail,
            },
        )
        .await;
    assert_eq!(status, WriteStatus::Written);

    let user_msg = Message::user_blocks(vec![
        ox_core::message::ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: None,
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".to_owned(),
            },
        },
        ox_core::message::ContentBlock::text("check this screenshot"),
    ]);
    let status = worker
        .write_agent_update(
            &tools,
            &mut tool_calls,
            AgentEvent::SteeringInjected {
                message: user_msg,
                mode: SteeringMode::Interrupt,
                origin: ox_core::agent::SteeringOrigin::User,
            },
        )
        .await;
    assert_eq!(status, WriteStatus::Written);

    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 2);

    let peer_update = &lines[0]["params"]["update"];
    assert_eq!(peer_update["sessionUpdate"], json!("steering_injected"));
    assert_eq!(peer_update["mode"], json!("queue"));
    assert_eq!(peer_update["origin"], json!("peer_mail"));
    assert_eq!(
        peer_update["display"],
        serde_json::to_value(ox_core::message::MessageDisplay::BackgroundNotifications {
            notifications: vec![notification],
        })
        .expect("serialize display")
    );

    let user_update = &lines[1]["params"]["update"];
    assert_eq!(user_update["sessionUpdate"], json!("steering_injected"));
    assert_eq!(user_update["mode"], json!("interrupt"));
    assert_eq!(user_update["origin"], json!("user"));
    assert!(user_update.get("display").is_none());
    assert_eq!(
        user_update["content"],
        json!([
            { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
            { "type": "text", "text": "check this screenshot" },
        ])
    );
}

#[tokio::test]
async fn steering_actions_enqueue_promote_and_pop_last_publish_queue_updates() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-steer-actions", Vec::new(), None, false);
    let (steering_tx, _steering_rx) = steering_channel();

    let img_msg = SteeringMessage::blocks(vec![
        ox_core::message::ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: None,
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".to_owned(),
            },
        },
        ox_core::message::ContentBlock::text("first steer"),
    ]);
    for (id, action) in [
        (
            1,
            SteeringAction::Enqueue {
                message: img_msg,
                mode: SteeringMode::Queue,
            },
        ),
        (
            2,
            SteeringAction::Enqueue {
                message: SteeringMessage::text("second steer"),
                mode: SteeringMode::Queue,
            },
        ),
        (3, SteeringAction::Promote),
        (4, SteeringAction::PopLast),
    ] {
        assert_eq!(
            worker
                .handle_in_flight_steer(Some(json!(id)), &writer, action, Some(&steering_tx))
                .await,
            WriteStatus::Written
        );
    }

    let frames = drain_outbound(&mut out_rx);
    let updates: Vec<&Value> = frames
        .iter()
        .filter(|f| f["params"]["update"]["sessionUpdate"] == json!("steering_queue_update"))
        .map(|f| &f["params"]["update"])
        .collect();
    assert_eq!(updates.len(), 4);
    assert_eq!(updates[0]["pending"][0]["mode"], json!("queue"));
    assert_eq!(updates[1]["pending"].as_array().unwrap().len(), 2);
    assert_eq!(updates[2]["pending"][0]["mode"], json!("interrupt"));
    assert_eq!(updates[2]["pending"][1]["mode"], json!("interrupt"));
    assert_eq!(
        updates[3]["pending"],
        json!([{
            "mode": "interrupt",
            "content": [
                { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
                { "type": "text", "text": "first steer" },
            ]
        }])
    );

    let promote_resp = frames
        .iter()
        .find(|f| f["id"] == json!(3))
        .expect("promote resp");
    assert_eq!(promote_resp["result"], json!({ "promoted": true }));
    let pop_resp = frames
        .iter()
        .find(|f| f["id"] == json!(4))
        .expect("pop resp");
    assert_eq!(
        pop_resp["result"],
        json!({ "message": { "content": [{ "type": "text", "text": "second steer" }] } })
    );

    _ = steering_tx.pop_last_user();
    for (id, action) in [(5, SteeringAction::PopLast), (6, SteeringAction::Promote)] {
        assert_eq!(
            worker
                .handle_in_flight_steer(Some(json!(id)), &writer, action, Some(&steering_tx))
                .await,
            WriteStatus::Written
        );
    }
    let empty_frames = drain_outbound(&mut out_rx);
    assert_eq!(empty_frames.len(), 2);
    assert_eq!(empty_frames[0]["result"], json!({ "message": null }));
    assert_eq!(empty_frames[1]["result"], json!({ "promoted": false }));
}

#[tokio::test]
async fn run_prompt_clears_unconsumed_steering_after_prompt_response() {
    struct GatedWire {
        started: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl ox_core::client::Wire for GatedWire {
        async fn stream(
            &self,
            _req: ox_core::client::Request,
        ) -> Result<ox_core::client::EventStream, ox_core::client::ClientError> {
            self.started.notify_one();
            std::future::pending().await
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-steer-run", Vec::new(), None, false);
    let started = Arc::new(Notify::new());
    let wire = Arc::new(GatedWire {
        started: Arc::clone(&started),
    });
    worker.session = AcpSession::new(AgentTestBuilder::new(dir.path()).wire(wire).build());

    let worker_task = tokio::spawn(worker.run());
    cmd_tx
        .send(SessionCommand::Prompt(QueuedPrompt {
            client_id: 1,
            id: Some(json!(99)),
            reply_to: writer.clone(),
            user_message: Message::user("hi"),
        }))
        .expect("send prompt");
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");

    cmd_tx
        .send(SessionCommand::Steer {
            id: Some(json!(100)),
            reply_to: writer,
            action: SteeringAction::Enqueue {
                message: SteeringMessage::text("unconsumed"),
                mode: SteeringMode::Queue,
            },
        })
        .expect("send steering");

    let mut saw_enqueue_ok = false;
    let mut saw_queue_update = false;
    while !(saw_enqueue_ok && saw_queue_update) {
        let msg = recv_json(&mut out_rx, "enqueue reply and queue update").await;
        if msg["id"] == json!(100) {
            assert_eq!(msg["result"], json!({}));
            saw_enqueue_ok = true;
        } else if msg["params"]["update"]["sessionUpdate"] == json!("steering_queue_update") {
            assert_eq!(
                msg["params"]["update"]["pending"],
                json!([{ "mode": "queue", "content": [{ "type": "text", "text": "unconsumed" }] }])
            );
            saw_queue_update = true;
        }
    }

    cmd_tx
        .send(SessionCommand::CancelRequest {
            client_id: 1,
            target_id: json!(99),
        })
        .expect("cancel active prompt");

    let mut ordered_markers = Vec::new();
    while ordered_markers.len() < 2 {
        let msg = recv_json(&mut out_rx, "prompt response then queue clear").await;
        if msg["id"] == json!(99) {
            assert_eq!(msg["result"]["stopReason"], json!("cancelled"));
            ordered_markers.push("prompt_response");
        } else if msg["params"]["update"]["sessionUpdate"] == json!("steering_queue_update")
            && msg["params"]["update"]["pending"] == json!([])
        {
            ordered_markers.push("queue_cleared");
        }
    }
    assert_eq!(ordered_markers, vec!["prompt_response", "queue_cleared"]);

    cmd_tx.send(SessionCommand::Shutdown).expect("shutdown");
    tokio::time::timeout(std::time::Duration::from_secs(2), worker_task)
        .await
        .expect("worker exit")
        .expect("join worker");
}

#[tokio::test]
async fn stream_steering_injected_and_rejected_sync_published_queue() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-steer-stream", Vec::new(), None, false);
    let tools = ToolRegistry::new();
    let (steering_tx, _steering_rx) = steering_channel();
    let mut active_perms = std::collections::HashSet::new();
    let mut state = ActiveTurnState::default();

    for (id, text, event) in [
        (
            1,
            "will inject",
            AgentEvent::SteeringInjected {
                message: Message::user("will inject"),
                mode: SteeringMode::Queue,
                origin: ox_core::agent::SteeringOrigin::User,
            },
        ),
        (
            2,
            "will reject",
            AgentEvent::SteeringRejected {
                reason: "blocked".to_owned(),
            },
        ),
    ] {
        assert_eq!(
            worker
                .handle_in_flight_steer(
                    Some(json!(id)),
                    &writer,
                    SteeringAction::Enqueue {
                        message: SteeringMessage::text(text),
                        mode: SteeringMode::Queue,
                    },
                    Some(&steering_tx),
                )
                .await,
            WriteStatus::Written
        );
        _ = drain_outbound(&mut out_rx);
        _ = steering_tx.pop_last_user();

        let step = worker
            .handle_stream_event(
                Some(event),
                &tools,
                &steering_tx,
                &mut active_perms,
                &mut state,
            )
            .await;
        assert!(matches!(step, super::StreamStep::Continue));

        let frames = drain_outbound(&mut out_rx);
        assert!(
            frames.iter().any(|f| {
                f["params"]["update"]
                    == json!({ "sessionUpdate": "steering_queue_update", "pending": [] })
            }),
            "expected empty steering_queue_update after stream event for `{text}`"
        );
    }
}

#[tokio::test]
async fn out_of_band_error_and_persist_error_emit_warning_notice_and_turn_complete() {
    let dir = TempDir::new().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let (mut worker, _cmd_tx, mut out_rx, (writer, client_router), _) =
        make_worker(dir.path(), "s-missing-oob", Vec::new(), Some(store), false);
    worker.daemon_mode = true;
    client_router.attach_initial(
        1,
        AttachMode::Interactive,
        writer,
        AcpClientCapabilities {
            session: ClientSessionCapabilities {
                notices: true,
                ..ClientSessionCapabilities::default()
            },
            ..AcpClientCapabilities::default()
        },
    );

    let exit = worker
        .handle_prompt_outcome(
            PromptOutcome::Error {
                message: "upstream error".to_owned(),
                compacted: false,
                saw_steering_injected: false,
                saw_assistant_output: false,
                peer_mail_injected: 0,
            },
            FinishPromptTurn {
                id: None,
                reply_to: None,
                pre_turn_len: 0,
                session_close_count_before: 0,
                user_message: Message::user("mail prompt"),
                origin: SteeringOrigin::PeerMail,
            },
        )
        .await;
    assert!(!exit);

    let err_frames = drain_outbound(&mut out_rx);
    assert_warning_notice_then_turn_complete(&err_frames, "upstream error");

    let persist_exit = worker
        .finish_prompt_turn(
            FinishPromptTurn {
                id: None,
                reply_to: None,
                pre_turn_len: 0,
                session_close_count_before: 0,
                user_message: Message::user("mail prompt"),
                origin: SteeringOrigin::PeerMail,
            },
            CompletedPromptTurn {
                stop_reason: "end_turn",
                final_messages: Some(vec![Message::user("mail prompt"), Message::assistant("ok")]),
                turn_usage: None,
                compacted: false,
                saw_steering_injected: false,
                peer_mail_injected: 0,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            },
        )
        .await;
    assert!(!persist_exit);

    let persist_frames = drain_outbound(&mut out_rx);
    assert_warning_notice_then_turn_complete(&persist_frames, "failed to persist turn messages");
}

fn assert_warning_notice_then_turn_complete(frames: &[Value], expected_fragment: &str) {
    assert_eq!(
        frames.len(),
        2,
        "expected warning notice + turn_complete: {frames:?}"
    );
    assert_eq!(
        frames[0]["params"]["update"]["sessionUpdate"],
        json!("notice")
    );
    assert_eq!(frames[0]["params"]["update"]["level"], json!("warning"));
    let notice = &frames[0];
    assert!(
        notice["params"]["update"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains(expected_fragment)),
        "expected `{expected_fragment}` in notice frame: {notice}"
    );
    assert_eq!(
        frames[1]["params"]["update"]["sessionUpdate"],
        json!("turn_complete")
    );
}

#[tokio::test]
async fn maybe_auto_close_idle_detached_defers_and_enqueues_unread_mailbox_mail() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, _out_rx, (_, client_router), _) =
        make_worker(dir.path(), "s-auto-close-mail", Vec::new(), None, false);
    client_router.detach(1);

    let mailbox = Arc::new(ox_core::mailbox::AgentMailbox::new());
    let (initial_tx, _initial_rx) = steering_channel();
    let notify = mailbox.register(ox_core::mailbox::ROOT_PEER_ID, initial_tx);
    let wire: Arc<dyn ox_core::client::Wire> =
        Arc::new(ox_core::test_support::ScriptedWire::from_turns([]));
    let spawner =
        ox_core::subagent::AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = Arc::new(ox_core::subagent::TeamHandle::with_mailbox(
        spawner,
        Arc::clone(&mailbox),
    ));
    worker.team = Some(team);
    worker.mailbox_notify = Some(notify);
    worker.daemon_mode = true;

    let claimed = Arc::new(AtomicBool::new(false));
    let claimed_for_hook = Arc::clone(&claimed);
    worker.auto_close = Some(super::AutoCloseState {
        try_claim: Box::new(move || {
            claimed_for_hook.store(true, Ordering::SeqCst);
            Some(Box::new(|| {}))
        }),
        check_pending: false,
    });

    _ = mailbox
        .send(
            "worker-1",
            ox_core::mailbox::ROOT_PEER_ID,
            "late subagent result",
        )
        .expect("send unread mail");

    let before = worker.session.agent().session_close_hook_count();
    assert!(!worker.maybe_auto_close_idle_detached(before).await);
    assert!(
        !claimed.load(Ordering::SeqCst),
        "auto-close must not claim while unread ROOT_PEER_ID mail is pending"
    );
    assert!(matches!(
        worker.prompt_queue.front(),
        Some(QueuedWork::MailboxPrompt(_))
    ));
    assert_eq!(
        mailbox.drain_inbox(ox_core::mailbox::ROOT_PEER_ID),
        Vec::new()
    );
}

#[tokio::test]
async fn daemon_turn_complete_precedes_rpc_reply_and_is_suppressed_on_close() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (writer, _), _) =
        make_worker(dir.path(), "s-order", Vec::new(), None, false);
    worker.daemon_mode = true;
    let make_ctx = |id: u64, prompt: &str| FinishPromptTurn {
        id: Some(json!(id)),
        reply_to: Some(&writer),
        pre_turn_len: 0,
        session_close_count_before: 0,
        user_message: Message::user(prompt),
        origin: SteeringOrigin::User,
    };

    let exit = worker
        .finish_prompt_turn(
            make_ctx(1, "hello"),
            CompletedPromptTurn {
                stop_reason: "end_turn",
                final_messages: Some(vec![Message::user("hello"), Message::assistant("hi")]),
                turn_usage: None,
                compacted: false,
                saw_steering_injected: false,
                peer_mail_injected: 0,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            },
        )
        .await;
    assert!(!exit);
    let ok_frames = drain_outbound(&mut out_rx);
    assert_eq!(ok_frames.len(), 2);
    assert_eq!(
        ok_frames[0]["params"]["update"]["sessionUpdate"],
        json!("turn_complete")
    );
    assert_eq!(ok_frames[1]["id"], json!(1));
    assert_eq!(ok_frames[1]["result"]["stopReason"], json!("end_turn"));

    let err_exit = worker
        .handle_prompt_outcome(
            PromptOutcome::Error {
                message: "provider error".to_owned(),
                compacted: false,
                saw_steering_injected: false,
                saw_assistant_output: false,
                peer_mail_injected: 0,
            },
            make_ctx(2, "fail"),
        )
        .await;
    assert!(!err_exit);
    let err_frames = drain_outbound(&mut out_rx);
    assert_eq!(err_frames.len(), 2);
    assert_eq!(
        err_frames[0]["params"]["update"]["sessionUpdate"],
        json!("turn_complete")
    );
    assert_eq!(err_frames[1]["id"], json!(2));
    assert_eq!(err_frames[1]["error"]["message"], json!("provider error"));

    let close_exit = worker
        .finish_prompt_turn(
            make_ctx(3, "closing"),
            CompletedPromptTurn {
                stop_reason: "cancelled",
                final_messages: None,
                turn_usage: None,
                compacted: false,
                saw_steering_injected: false,
                peer_mail_injected: 0,
                prompt_rejected: false,
                control: WorkerControl::Close(Some(json!(4)), writer.clone()),
            },
        )
        .await;
    assert!(close_exit);
    let close_frames = drain_outbound(&mut out_rx);
    assert!(
        !close_frames
            .iter()
            .any(|f| f["params"]["update"]["sessionUpdate"] == json!("turn_complete")),
        "terminating close must not emit turn_complete: {close_frames:?}"
    );
    assert_eq!(close_frames[0]["id"], json!(3));
    assert_eq!(close_frames[1]["id"], json!(4));
    assert_eq!(close_frames[1]["result"]["closed"], json!(true));
}

#[tokio::test]
async fn live_stream_buffers_citations_until_turn_end_and_counts_server_tool_use_as_output() {
    assert!(super::is_assistant_output(&AgentEvent::ServerToolUse {
        id: "srv_1".into(),
        name: "web_search".into(),
        input: json!({ "query": "rust" }),
    }));

    let dir = TempDir::new().expect("tempdir");
    let (mut worker, _cmd_tx, mut out_rx, (_writer, _), _) =
        make_worker(dir.path(), "s-srv-live", Vec::new(), None, false);

    let (stream_tx, agent_stream) = unbounded_agent_stream();
    let (steering_tx, _steering_rx) = steering_channel();
    let drive = tokio::spawn(async move {
        let outcome = worker
            .drive_prompt_stream(
                Some((1, &json!(1))),
                &ToolRegistry::new(),
                agent_stream,
                CancellationToken::new(),
                steering_tx,
                DetachHandle::new(),
            )
            .await;
        (worker, outcome)
    });

    stream_tx
        .send(AgentEvent::ServerToolUse {
            id: "srv_1".into(),
            name: "web_search".into(),
            input: json!({ "query": "rust" }),
        })
        .expect("send server tool use");
    stream_tx
        .send(AgentEvent::ServerToolResult {
            tool_use_id: "srv_1".into(),
            content: json!([{ "url": "https://example.test/a", "title": "Doc A" }]),
            is_error: false,
        })
        .expect("send server tool result");
    stream_tx
        .send(AgentEvent::TextDelta("Hello ".into()))
        .expect("send text 1");
    stream_tx
        .send(AgentEvent::Citation(json!({
            "url": "https://example.test/a",
            "title": "Doc A",
        })))
        .expect("send citation 1");
    stream_tx
        .send(AgentEvent::TextDelta("world.".into()))
        .expect("send text 2");
    stream_tx
        .send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        })
        .expect("send done");

    let (_worker, _outcome) = drive.await.expect("join drive");
    let frames = drain_outbound(&mut out_rx);
    let text_chunks: Vec<&str> = frames
        .iter()
        .filter(|f| f["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk"))
        .filter_map(|f| f["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        text_chunks,
        vec![
            "Hello ",
            "world.",
            "\n\nSources:\n- [Doc A](https://example.test/a)",
        ]
    );
}

#[tokio::test]
async fn check_auto_close_drained_during_drain_ready_commands_still_closes_idle_worker() {
    let dir = TempDir::new().expect("tempdir");
    let (mut worker, cmd_tx, _out_rx, _, _) =
        make_worker(dir.path(), "s-drain-auto-close", Vec::new(), None, false);
    worker.client_router.detach(1);
    let claimed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let claimed_clone = Arc::clone(&claimed);
    worker.auto_close = Some(super::AutoCloseState {
        try_claim: Box::new(move || {
            claimed_clone.store(true, std::sync::atomic::Ordering::Release);
            Some(Box::new(|| {}))
        }),
        check_pending: false,
    });

    // Enqueue `CheckAutoClose` before `worker.run()` starts so `drain_ready_commands()` consumes
    // it before the worker ever reaches `cmd_rx.recv()`.
    cmd_tx
        .send(SessionCommand::CheckAutoClose)
        .expect("send CheckAutoClose");

    let run = tokio::spawn(worker.run());
    tokio::time::timeout(std::time::Duration::from_secs(2), run)
        .await
        .expect("worker must auto-close after CheckAutoClose is drained")
        .expect("worker join");
    assert!(claimed.load(std::sync::atomic::Ordering::Acquire));
}
