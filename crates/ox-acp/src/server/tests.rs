use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use ox_core::agent::{PermissionHandler as _, PermissionRequest};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::permissions::PermissionDecisionScope;
use ox_core::session::SessionStore;
use ox_core::test_support::{AgentTestBuilder, TEST_MODEL};
use ox_jsonrpc::{LineReader, Response as RpcResponse, RpcError};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::protocol::AcpClientCapabilities;
use super::{DispatchOutcome, Server, parse_permission_decision};
use crate::client_rpc::PendingClientRpcRegistry;
use crate::permissions::permission_channel;
use crate::session_worker::{PendingPermissionRegistry, permission_options_for};
use crate::writer::OutboundWriter;
use crate::{AcpSession, AcpSessionRequest};

#[tokio::test]
async fn handle_line_returns_jsonrpc_errors_for_malformed_frames() {
    let cases = [
        ("{not valid json", Value::Null, -32700),
        (
            r#"{"jsonrpc":"2.0","id":42,"method":123}"#,
            json!(42),
            -32600,
        ),
        (r#"{"jsonrpc":"2.0","id":42}"#, json!(42), -32600),
    ];

    for (line, expected_id, expected_code) in cases {
        let (mut server, mut out_rx) = test_server();

        let outcome = server
            .handle_line(line)
            .await
            .expect("handle_line should succeed");

        assert!(
            matches!(outcome, DispatchOutcome::Continue),
            "line {line:?}"
        );
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1, "line {line:?}");
        assert_eq!(lines[0]["id"], expected_id, "line {line:?}");
        assert_eq!(
            lines[0]["error"]["code"],
            json!(expected_code),
            "line {line:?}"
        );
    }
}

#[tokio::test]
async fn session_new_rejects_nonexistent_cwd_with_invalid_params() {
    let (mut server, mut out_rx) = test_server();
    let line = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/new",
        "params": { "cwd": "/nonexistent/ox-acp-cwd" },
    })
    .to_string();

    let outcome = server
        .handle_line(&line)
        .await
        .expect("handle_line should succeed");

    assert!(matches!(outcome, DispatchOutcome::Continue));
    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], json!(7));
    assert_eq!(lines[0]["error"]["code"], json!(-32602));
    let msg = lines[0]["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(msg.contains("working directory does not exist"), "{msg}");
}

#[tokio::test]
async fn session_new_preserves_factory_error_cause_chain() {
    let (outbound, mut out_rx, output_closed) = OutboundWriter::channel();
    let mut server = Server {
        reader: LineReader::new(tokio::io::empty()),
        writer: outbound,
        output_closed,
        attachment_max_bytes: 1024,
        proxy_client_capabilities: true,
        session_store: None,
        plugin_lifecycle_rx: None,
        factory: |_req: AcpSessionRequest| {
            std::future::ready(Err(anyhow!("root cause").context("outer context")))
        },
        sessions: HashMap::new(),
        closing_tasks: HashMap::new(),
        permissions: Arc::new(PendingPermissionRegistry::new()),
        client_rpc: Arc::new(PendingClientRpcRegistry::new()),
        client_caps: AcpClientCapabilities::default(),
    };
    let line = json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "session/new",
        "params": {},
    })
    .to_string();

    _ = server
        .handle_line(&line)
        .await
        .expect("handle_line should succeed");

    let lines = drain_outbound(&mut out_rx);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["error"]["code"], json!(-32603));
    let msg = lines[0]["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(
        msg.contains("outer context") && msg.contains("root cause"),
        "expected full cause chain, got: {msg}"
    );
}

#[test]
fn parse_permission_decision_fails_closed_on_error_malformed_and_cancelled() {
    let cases = [
        (
            "json-rpc error",
            RpcResponse::err(json!("perm-1"), RpcError::internal_error("client failed")),
        ),
        (
            "missing outcome object",
            RpcResponse::ok(json!("perm-2"), json!({})),
        ),
        (
            "non-object outcome",
            RpcResponse::ok(json!("perm-3"), json!({ "outcome": "selected" })),
        ),
        (
            "cancelled outcome",
            RpcResponse::ok(
                json!("perm-4"),
                json!({ "outcome": { "outcome": "cancelled" } }),
            ),
        ),
    ];

    for (label, response) in cases {
        assert_eq!(
            parse_permission_decision(&response, |_| true),
            (PermissionDecision::Deny, PermissionDecisionScope::Once),
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn handle_permission_response_rejects_unoffered_option_ids() {
    let (server, _out_rx) = test_server();
    let (handler, mut perm_rx) = permission_channel();

    let unoffered_task = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move {
            handler
                .check(&PermissionRequest::new("exit_plan_mode", &json!({})))
                .await
        }
    });
    let pending = perm_rx.recv().await.expect("pending exit_plan_mode");
    let offered = permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
    let req_id = server.permissions.register(pending, offered);

    let reply = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } },
    })
    .to_string();
    server.handle_client_response(&reply);

    assert_eq!(
        unoffered_task.await.expect("join unoffered task"),
        PermissionDecision::Deny,
        "unoffered allow_always must fail closed"
    );

    let allowed_once_task = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move {
            handler
                .check(&PermissionRequest::new("exit_plan_mode", &json!({})))
                .await
        }
    });
    let pending = perm_rx.recv().await.expect("pending exit_plan_mode once");
    let offered = permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
    let req_id = server.permissions.register(pending, offered);

    let reply = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } },
    })
    .to_string();
    server.handle_client_response(&reply);

    assert_eq!(
        allowed_once_task.await.expect("join allow_once task"),
        PermissionDecision::Allow,
        "offered allow_once must succeed"
    );

    let cacheable_task = tokio::spawn({
        let handler = Arc::clone(&handler);
        async move {
            handler
                .check(&PermissionRequest::new(
                    "bash",
                    &json!({ "command": "echo hi" }),
                ))
                .await
        }
    });
    let pending = perm_rx.recv().await.expect("pending bash");
    assert!(pending.cache_target.is_cacheable());
    let offered = permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
    let req_id = server.permissions.register(pending, offered);

    let reply = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } },
    })
    .to_string();
    server.handle_client_response(&reply);

    assert_eq!(
        cacheable_task.await.expect("join cacheable task"),
        PermissionDecision::Allow,
        "offered allow_always on cacheable request must succeed"
    );
}

#[tokio::test]
async fn pipelined_close_and_resume_awaits_previous_worker_teardown() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session(
            "s-race",
            "Race session",
            TEST_MODEL,
            &dir.path().display().to_string(),
        )
        .expect("create persisted session");

    let active = Arc::new(AtomicBool::new(false));
    let overlapped = Arc::new(AtomicBool::new(false));
    let creations = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let workdir = dir.path().to_path_buf();

    let (outbound, mut out_rx, output_closed) = OutboundWriter::channel();
    let mut server = Server {
        reader: LineReader::new(tokio::io::empty()),
        writer: outbound,
        output_closed,
        attachment_max_bytes: 1024,
        proxy_client_capabilities: true,
        session_store: Some(Arc::clone(&store)),
        plugin_lifecycle_rx: None,
        factory: {
            let active = Arc::clone(&active);
            let overlapped = Arc::clone(&overlapped);
            let creations = Arc::clone(&creations);
            let drops = Arc::clone(&drops);
            move |_req: AcpSessionRequest| {
                if active.swap(true, Ordering::SeqCst) {
                    overlapped.store(true, Ordering::SeqCst);
                }
                let mut agent = AgentTestBuilder::new(&workdir).build();
                if creations.fetch_add(1, Ordering::SeqCst) == 0 {
                    agent = agent.with_hooks(slow_session_end_hook());
                }
                let drop_active = Arc::clone(&active);
                let drop_count = Arc::clone(&drops);
                let session = AcpSession::new(agent).with_on_drop(move || {
                    drop_active.store(false, Ordering::SeqCst);
                    drop_count.fetch_add(1, Ordering::SeqCst);
                });
                std::future::ready(Ok(session))
            }
        },
        sessions: HashMap::new(),
        closing_tasks: HashMap::new(),
        permissions: Arc::new(PendingPermissionRegistry::new()),
        client_rpc: Arc::new(PendingClientRpcRegistry::new()),
        client_caps: AcpClientCapabilities::default(),
    };

    let request = |id: u64, method: &str| {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "sessionId": "s-race" } })
            .to_string()
    };

    _ = server
        .handle_line(&request(1, "session/resume"))
        .await
        .expect("resume 1");
    assert!(active.load(Ordering::SeqCst));
    _ = server
        .handle_line(&request(2, "session/close"))
        .await
        .expect("close 1");
    _ = server
        .handle_line(&request(3, "session/resume"))
        .await
        .expect("resume 2");

    assert!(
        !overlapped.load(Ordering::SeqCst),
        "reopened session must wait for previous worker teardown"
    );
    assert!(
        active.load(Ordering::SeqCst),
        "reopened session registration must remain active"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "with_on_drop must fire on session/close"
    );

    let lines = drain_outbound(&mut out_rx);
    assert!(lines.iter().any(|msg| msg["id"] == json!(2)));
    assert!(lines.iter().any(|msg| msg["id"] == json!(3)));

    server.shutdown_all(None).await.expect("shutdown server");
    assert!(
        !active.load(Ordering::SeqCst),
        "with_on_drop must clear active state on shutdown"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        2,
        "with_on_drop must fire on server shutdown"
    );
}

type DummyFactory = fn(AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>>;

fn dummy_factory(_req: AcpSessionRequest) -> std::future::Ready<anyhow::Result<AcpSession>> {
    std::future::ready(Err(anyhow!("unused in unit test")))
}

fn test_server() -> (
    Server<tokio::io::Empty, DummyFactory>,
    mpsc::Receiver<String>,
) {
    let (outbound, out_rx, output_closed) = OutboundWriter::channel();
    let server = Server {
        reader: LineReader::new(tokio::io::empty()),
        writer: outbound,
        output_closed,
        attachment_max_bytes: 1024,
        proxy_client_capabilities: true,
        session_store: None,
        plugin_lifecycle_rx: None,
        factory: dummy_factory as DummyFactory,
        sessions: HashMap::new(),
        closing_tasks: HashMap::new(),
        permissions: Arc::new(PendingPermissionRegistry::new()),
        client_rpc: Arc::new(PendingClientRpcRegistry::new()),
        client_caps: AcpClientCapabilities::default(),
    };
    (server, out_rx)
}

fn drain_outbound(rx: &mut mpsc::Receiver<String>) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(line) = rx.try_recv() {
        out.push(serde_json::from_str(&line).expect("valid json-rpc line"));
    }
    out
}

fn slow_session_end_hook() -> HookRunner {
    HookRunner::new(vec![HookConfig {
        event: HookEvent::SessionEnd,
        matchers: Vec::new(),
        command: vec!["sleep".into(), "0.1".into()],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }])
}
