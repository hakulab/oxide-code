use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use ox_core::agent::{CancellationToken, PermissionHandler as _, PermissionRequest};
use ox_core::elicitation::{
    ElicitationError, ElicitationMode, ElicitationOutcome, ElicitationRequest,
};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_jsonrpc::{Response as RpcResponse, RpcError};
use serde_json::{Value, json};

use super::elicitation::parse_elicitation_outcome;
use super::permissions::parse_permission_decision;
use super::{AttachMode, AttachedClientRouter, DetachedPermissionPolicy, SessionActivityState};
use crate::ACP_CANCEL_REQUEST_METHOD;
use crate::permissions::permission_channel;
use crate::server::protocol::{AcpClientCapabilities, ClientElicitationCapabilities};
use crate::session_worker::ClientSessionCapabilities;
use crate::writer::OutboundWriter;

fn new_router(policy: DetachedPermissionPolicy) -> Arc<AttachedClientRouter> {
    Arc::new(AttachedClientRouter::new(
        "session-1".to_owned(),
        policy,
        Arc::new(AtomicU64::new(1)),
        Arc::new(AtomicU64::new(1)),
    ))
}

#[tokio::test]
async fn permission_broadcasts_to_interactive_skips_observer_and_cancels_loser() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    let (w_obs, mut rx_obs, _c_obs) = OutboundWriter::channel();

    router
        .attach(
            1,
            AttachMode::Interactive,
            w1,
            AcpClientCapabilities::default(),
        )
        .await;
    router
        .attach(
            2,
            AttachMode::Interactive,
            w2,
            AcpClientCapabilities::default(),
        )
        .await;
    router
        .attach(
            3,
            AttachMode::Observer,
            w_obs,
            AcpClientCapabilities::default(),
        )
        .await;

    let (handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        let args = json!({ "command": "echo hi" });
        handler.check(&PermissionRequest::new("bash", &args)).await
    });

    let pending = perm_rx.recv().await.expect("pending perm");
    let req_id = router
        .request_permission(pending, Path::new("/tmp"), false)
        .await
        .expect("ok")
        .expect("req_id");
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingPermission)
    );

    // Both interactive clients received the request and the observer received nothing.
    let f1: Value = serde_json::from_str(&rx1.recv().await.expect("c1 req")).expect("json");
    let f2: Value = serde_json::from_str(&rx2.recv().await.expect("c2 req")).expect("json");
    assert_eq!(f1["method"], "session/request_permission");
    assert_eq!(f2["method"], "session/request_permission");
    assert_eq!(f1["id"], req_id);
    assert!(
        rx_obs.try_recv().is_err(),
        "observer must not receive permission prompts"
    );

    // Client 1 responds first -> resolves Allow and cancels on Client 2.
    let resp = RpcResponse::ok(
        json!(req_id),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert!(router.resolve_permission_response(1, &resp).await);
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
    assert_eq!(router.waiting_state(), None);

    let cancel: Value = serde_json::from_str(&rx2.recv().await.expect("c2 cancel")).expect("json");
    assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
    assert_eq!(cancel["params"]["requestId"], req_id);
}

#[tokio::test(start_paused = true)]
async fn detached_permission_parks_and_delivers_on_attach_or_denies_on_timeout() {
    let router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
        Duration::from_secs(10),
    )));

    // Case 1: parked permission delivered when interactive client attaches.
    let (handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        let args = json!({ "command": "ls" });
        handler.check(&PermissionRequest::new("bash", &args)).await
    });
    let pending = perm_rx.recv().await.expect("pending");
    let req_id = router
        .request_permission(pending, Path::new("/tmp"), false)
        .await
        .expect("parked")
        .expect("req_id");
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingPermission)
    );

    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    router
        .attach(
            1,
            AttachMode::Interactive,
            w1,
            AcpClientCapabilities::default(),
        )
        .await;
    let delivered: Value =
        serde_json::from_str(&rx1.recv().await.expect("delivered")).expect("json");
    assert_eq!(delivered["id"], req_id);

    assert!(
        router
            .resolve_permission_response(
                1,
                &RpcResponse::ok(
                    json!(req_id),
                    json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
                ),
            )
            .await
    );
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);

    // Case 2: detach client, park another permission, let timeout expire -> fails closed Deny.
    router.detach(1);
    let (handler2, mut perm_rx2) = permission_channel();
    let check_task2 = tokio::spawn(async move {
        let args = json!({ "command": "rm -rf /" });
        handler2.check(&PermissionRequest::new("bash", &args)).await
    });
    let pending2 = perm_rx2.recv().await.expect("pending2");
    _ = router
        .request_permission(pending2, Path::new("/tmp"), false)
        .await
        .expect("parked2");
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingPermission)
    );

    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(check_task2.await.expect("join2"), PermissionDecision::Deny);
    assert_eq!(router.waiting_state(), None);
}

#[tokio::test]
async fn elicitation_broadcasts_first_responder_wins_and_cancels_loser() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: true,
            url: false,
        },
        ..AcpClientCapabilities::default()
    };
    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    router.attach(1, AttachMode::Interactive, w1, caps).await;
    router.attach(2, AttachMode::Interactive, w2, caps).await;

    let router_clone = Arc::clone(&router);
    let task = tokio::spawn(async move {
        router_clone
            .request_elicitation(
                ElicitationRequest {
                    message: "Confirm?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "ok": { "type": "boolean" } },
                            "required": ["ok"]
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
    });

    let f1: Value = serde_json::from_str(&rx1.recv().await.expect("c1")).expect("json");
    let f2: Value = serde_json::from_str(&rx2.recv().await.expect("c2")).expect("json");
    assert_eq!(f1["method"], "elicitation/create");
    assert_eq!(f1["id"], f2["id"]);
    let req_id = f1["id"].as_str().expect("id").to_owned();

    assert!(
        router
            .resolve_elicitation_response(
                2,
                &RpcResponse::ok(json!(req_id), json!({ "action": "decline" })),
            )
            .await
    );
    assert_eq!(task.await.expect("join"), Ok(ElicitationOutcome::Decline));

    let cancel: Value = serde_json::from_str(&rx1.recv().await.expect("c1 cancel")).expect("json");
    assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
    assert_eq!(cancel["params"]["requestId"], req_id);

    // Detached with Deny policy fails closed with Cancelled.
    router.detach(1);
    router.detach(2);
    let err = router
        .request_elicitation(
            ElicitationRequest {
                message: "Detached?".to_owned(),
                mode: ElicitationMode::Form {
                    requested_schema: json!({
                        "type": "object",
                        "properties": { "ok": { "type": "boolean" } },
                    }),
                },
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("detached deny");
    assert_eq!(err, ElicitationError::Cancelled);
}

#[tokio::test]
async fn elicitation_parks_while_detached_delivers_on_attach_and_times_out() {
    tokio::time::pause();
    let router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
        Duration::from_secs(5),
    )));

    // Start a URL elicitation while detached -> parks in WaitingElicitation.
    let r1 = Arc::clone(&router);
    let t1 = tokio::spawn(async move {
        r1.request_elicitation(
            ElicitationRequest {
                message: "Authorize URL".to_owned(),
                mode: ElicitationMode::Url {
                    url: "https://example.com/auth".to_owned(),
                    elicitation_id: "elicit-1".to_owned(),
                },
            },
            CancellationToken::new(),
        )
        .await
    });
    tokio::task::yield_now().await;
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingElicitation)
    );

    // Newly attaching interactive client with URL capability immediately receives it.
    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    let url_caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: false,
            url: true,
        },
        ..AcpClientCapabilities::default()
    };
    router
        .attach(1, AttachMode::Interactive, w1, url_caps)
        .await;
    let frame: Value = serde_json::from_str(&rx1.recv().await.expect("url frame")).expect("json");
    assert_eq!(frame["method"], "elicitation/create");
    let req_id = frame["id"].as_str().expect("id").to_owned();
    assert!(
        router
            .resolve_elicitation_response(
                1,
                &RpcResponse::ok(json!(req_id), json!({ "action": "accept" })),
            )
            .await
    );
    assert_eq!(
        t1.await.expect("join"),
        Ok(ElicitationOutcome::Accept { content: None })
    );

    // Second parked elicitation with no client attaching times out and cancels.
    router.detach(1);
    let r2 = Arc::clone(&router);
    let t2 = tokio::spawn(async move {
        r2.request_elicitation(
            ElicitationRequest {
                message: "Will timeout".to_owned(),
                mode: ElicitationMode::Url {
                    url: "https://example.com/timeout".to_owned(),
                    elicitation_id: "elicit-2".to_owned(),
                },
            },
            CancellationToken::new(),
        )
        .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_eq!(t2.await.expect("join2"), Err(ElicitationError::Cancelled));
    assert_eq!(router.waiting_state(), None);
}

#[tokio::test]
async fn observer_and_unattached_clients_cannot_resolve_permissions_or_elicitations() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: true,
            url: false,
        },
        ..AcpClientCapabilities::default()
    };
    let (w_int, mut rx_int, _c1) = OutboundWriter::channel();
    let (w_obs, _rx_obs, _c2) = OutboundWriter::channel();
    router.attach(1, AttachMode::Interactive, w_int, caps).await;
    router.attach(2, AttachMode::Observer, w_obs, caps).await;

    let (perm_handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        perm_handler
            .check(&PermissionRequest {
                tool_name: "bash",
                arguments: &json!({}),
                tool_call_id: None,
                summary: Some("bash"),
                reason: Some("test"),
                read_only: Some(false),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await
    });
    let pending = perm_rx.recv().await.expect("pending perm");
    let req_id = router
        .request_permission(pending, Path::new("/work"), true)
        .await
        .expect("ok")
        .expect("req_id");
    _ = rx_int.recv().await.expect("delivered to interactive");

    // Observer client (2) and unattached client (99) must be rejected.
    let allow_resp = RpcResponse::ok(
        json!(req_id),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert!(!router.resolve_permission_response(2, &allow_resp).await);
    assert!(!router.resolve_permission_response(99, &allow_resp).await);
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingPermission)
    );

    // Authorized interactive client (1) resolves it cleanly.
    assert!(router.resolve_permission_response(1, &allow_resp).await);
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);

    // Same authorization check for elicitation.
    let r_clone = Arc::clone(&router);
    let elicit_task = tokio::spawn(async move {
        r_clone
            .request_elicitation(
                ElicitationRequest {
                    message: "Confirm?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "ok": { "type": "boolean" } },
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
    });
    let elicit_frame: Value =
        serde_json::from_str(&rx_int.recv().await.expect("elicit")).expect("json");
    let elicit_id = elicit_frame["id"].as_str().expect("id").to_owned();
    let accept = RpcResponse::ok(json!(elicit_id), json!({ "action": "accept" }));
    assert!(!router.resolve_elicitation_response(2, &accept).await);
    assert!(!router.resolve_elicitation_response(99, &accept).await);
    assert!(router.resolve_elicitation_response(1, &accept).await);
    assert_eq!(
        elicit_task.await.expect("join"),
        Ok(ElicitationOutcome::Accept { content: None })
    );
}

#[test]
fn permission_and_elicitation_parsers_validate_offered_options_and_outcomes() {
    let offered = |id: &str| matches!(id, "allow_once" | "reject_once");
    let allow_once = RpcResponse::ok(
        json!("ox-perm-1"),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert_eq!(
        parse_permission_decision(&allow_once, offered),
        (PermissionDecision::Allow, PermissionDecisionScope::Once)
    );

    // Unoffered `allow_always` must fail closed to Deny.
    let unoffered = RpcResponse::ok(
        json!("ox-perm-2"),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_always" } }),
    );
    assert_eq!(
        parse_permission_decision(&unoffered, offered),
        (PermissionDecision::Deny, PermissionDecisionScope::Once)
    );

    // RPC error fails closed to Deny.
    let rpc_err = RpcResponse::err(json!("ox-perm-3"), RpcError::internal_error("boom"));
    assert_eq!(
        parse_permission_decision(&rpc_err, offered),
        (PermissionDecision::Deny, PermissionDecisionScope::Once)
    );

    // Elicitation outcome parser handles accept (object content), decline, cancel, and invalid.
    let mut expected_content = BTreeMap::new();
    expected_content.insert("ok".to_owned(), json!(true));
    assert_eq!(
        parse_elicitation_outcome(&json!({ "action": "accept", "content": { "ok": true } })),
        Ok(ElicitationOutcome::Accept {
            content: Some(expected_content),
        })
    );
    assert_eq!(
        parse_elicitation_outcome(&json!({ "action": "decline" })),
        Ok(ElicitationOutcome::Decline)
    );
    assert_eq!(
        parse_elicitation_outcome(&json!({ "action": "cancel" })),
        Ok(ElicitationOutcome::Cancel)
    );
    assert!(matches!(
        parse_elicitation_outcome(&json!({ "action": "unknown" })),
        Err(ElicitationError::Transport(_))
    ));
}

#[tokio::test]
async fn broadcast_permission_does_not_deny_when_concurrent_client_attaches() {
    let router = Arc::new(
        AttachedClientRouter::new(
            "session-1".to_owned(),
            DetachedPermissionPolicy::Deny,
            Arc::new(AtomicU64::new(1)),
            Arc::new(AtomicU64::new(1)),
        )
        .with_drop_on_full(false),
    );
    let caps = AcpClientCapabilities::default();

    // Client 1 has a full capacity-1 outbound channel so send_raw_line blocks until dropped.
    let (w1, rx1, _c1) = OutboundWriter::channel_with_capacity(1);
    assert_eq!(
        w1.try_send_line(r#"{"filler":1}"#.to_owned()),
        crate::writer::TrySendStatus::Sent
    );
    router.attach(1, AttachMode::Interactive, w1, caps).await;

    let (perm_handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        perm_handler
            .check(&PermissionRequest {
                tool_name: "bash",
                arguments: &json!({}),
                tool_call_id: None,
                summary: Some("bash"),
                reason: Some("test"),
                read_only: Some(false),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await
    });
    let pending = perm_rx.recv().await.expect("pending perm");

    let r_clone = Arc::clone(&router);
    let req_task = tokio::spawn(async move {
        r_clone
            .request_permission(pending, Path::new("/work"), true)
            .await
    });
    tokio::task::yield_now().await;

    // Client 2 attaches concurrently and receives the pending permission while client 1 fails.
    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    router.attach(2, AttachMode::Interactive, w2, caps).await;
    let delivered_frame: Value =
        serde_json::from_str(&rx2.recv().await.expect("client 2 receives prompt")).expect("json");
    let req_id = delivered_frame["id"].as_str().expect("req id").to_owned();

    drop(rx1);
    let req_res = req_task.await.expect("join req_task");
    assert_eq!(req_res, Ok(Some(req_id.clone())));

    let allow_resp = RpcResponse::ok(
        json!(req_id),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert!(router.resolve_permission_response(2, &allow_resp).await);
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
}

#[tokio::test]
async fn broadcast_elicitation_does_not_cancel_when_concurrent_client_attaches() {
    let router = Arc::new(
        AttachedClientRouter::new(
            "session-1".to_owned(),
            DetachedPermissionPolicy::Deny,
            Arc::new(AtomicU64::new(1)),
            Arc::new(AtomicU64::new(1)),
        )
        .with_drop_on_full(false),
    );
    let caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: true,
            url: false,
        },
        ..AcpClientCapabilities::default()
    };

    let (w1, rx1, _c1) = OutboundWriter::channel_with_capacity(1);
    assert_eq!(
        w1.try_send_line(r#"{"filler":1}"#.to_owned()),
        crate::writer::TrySendStatus::Sent
    );
    router.attach(1, AttachMode::Interactive, w1, caps).await;

    let r_clone = Arc::clone(&router);
    let elicit_task = tokio::spawn(async move {
        r_clone
            .request_elicitation(
                ElicitationRequest {
                    message: "Confirm?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "ok": { "type": "boolean" } },
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
    });
    tokio::task::yield_now().await;

    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    router.attach(2, AttachMode::Interactive, w2, caps).await;
    let delivered_frame: Value =
        serde_json::from_str(&rx2.recv().await.expect("client 2 receives elicitation"))
            .expect("json");
    let req_id = delivered_frame["id"].as_str().expect("req id").to_owned();

    drop(rx1);
    tokio::task::yield_now().await;

    let accept_resp = RpcResponse::ok(json!(req_id), json!({ "action": "accept" }));
    assert!(router.resolve_elicitation_response(2, &accept_resp).await);
    assert_eq!(
        elicit_task.await.expect("join elicit_task"),
        Ok(ElicitationOutcome::Accept { content: None })
    );
}

#[tokio::test(start_paused = true)]
async fn interactive_to_observer_downgrade_cancels_prompts_and_runs_detached_policy() {
    // 1. Under Deny policy, downgrading the sole interactive client to Observer cancels the pending
    //    permission on that client and immediately resolves it to Deny.
    let deny_router = new_router(DetachedPermissionPolicy::Deny);
    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    let form_caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: true,
            url: false,
        },
        ..AcpClientCapabilities::default()
    };
    deny_router
        .attach(1, AttachMode::Interactive, w1.clone(), form_caps)
        .await;

    let (handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        let args = json!({ "command": "echo hi" });
        handler.check(&PermissionRequest::new("bash", &args)).await
    });
    let pending = perm_rx.recv().await.expect("pending perm");
    let perm_id = deny_router
        .request_permission(pending, Path::new("/tmp"), false)
        .await
        .expect("ok")
        .expect("perm_id");
    _ = rx1.recv().await.expect("initial perm request");

    deny_router
        .attach(1, AttachMode::Observer, w1, form_caps)
        .await;
    let cancel: Value =
        serde_json::from_str(&rx1.recv().await.expect("cancel on downgrade")).expect("json");
    assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
    assert_eq!(cancel["params"]["requestId"], perm_id);
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Deny);
    assert_eq!(deny_router.waiting_state(), None);

    // 2. Under ParkWithTimeout policy, downgrading to Observer cancels on the client and arms the
    //    park timeout timer instead of deadlocking forever.
    let park_router = new_router(DetachedPermissionPolicy::ParkWithTimeout(Some(
        Duration::from_secs(10),
    )));
    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    park_router
        .attach(1, AttachMode::Interactive, w2.clone(), form_caps)
        .await;

    let (handler2, mut perm_rx2) = permission_channel();
    let check_task2 = tokio::spawn(async move {
        let args = json!({ "command": "echo park" });
        handler2.check(&PermissionRequest::new("bash", &args)).await
    });
    let pending2 = perm_rx2.recv().await.expect("pending perm 2");
    let perm_id2 = park_router
        .request_permission(pending2, Path::new("/tmp"), false)
        .await
        .expect("ok")
        .expect("perm_id2");
    _ = rx2.recv().await.expect("initial perm 2");

    let elicit_router = Arc::clone(&park_router);
    let elicit_task = tokio::spawn(async move {
        elicit_router
            .request_elicitation(
                ElicitationRequest {
                    message: "Confirm?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "ok": { "type": "boolean" } },
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
    });
    let elicit_frame: Value =
        serde_json::from_str(&rx2.recv().await.expect("initial elicit")).expect("json");
    let elicit_id = elicit_frame["id"].as_str().expect("elicit id").to_owned();

    // Downgrade client 1 to Observer -> both pending prompts cancel on client 1 and arm timers.
    park_router
        .attach(1, AttachMode::Observer, w2, form_caps)
        .await;
    let mut cancelled_ids = std::collections::HashSet::new();
    for _ in 0..2 {
        let msg: Value =
            serde_json::from_str(&rx2.recv().await.expect("downgrade cancel")).expect("json");
        assert_eq!(msg["method"], ACP_CANCEL_REQUEST_METHOD);
        cancelled_ids.insert(msg["params"]["requestId"].as_str().expect("id").to_owned());
    }
    assert!(cancelled_ids.contains(&perm_id2));
    assert!(cancelled_ids.contains(&elicit_id));

    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(check_task2.await.expect("join2"), PermissionDecision::Deny);
    assert_eq!(
        elicit_task.await.expect("join elicit"),
        Err(ElicitationError::Cancelled)
    );
    assert_eq!(park_router.waiting_state(), None);
}

#[tokio::test]
async fn interactive_elicitation_capability_drop_cancels_elicitation_and_keeps_permission() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let (w1, mut rx1, _c1) = OutboundWriter::channel();
    let form_caps = AcpClientCapabilities {
        elicitation: ClientElicitationCapabilities {
            form: true,
            url: false,
        },
        ..AcpClientCapabilities::default()
    };
    router
        .attach(1, AttachMode::Interactive, w1.clone(), form_caps)
        .await;

    let (handler, mut perm_rx) = permission_channel();
    let perm_task = tokio::spawn(async move {
        let args = json!({ "command": "echo keep" });
        handler.check(&PermissionRequest::new("bash", &args)).await
    });
    let pending = perm_rx.recv().await.expect("pending perm");
    let perm_id = router
        .request_permission(pending, Path::new("/tmp"), false)
        .await
        .expect("ok")
        .expect("perm_id");
    _ = rx1.recv().await.expect("initial perm");

    let elicit_router = Arc::clone(&router);
    let elicit_task = tokio::spawn(async move {
        elicit_router
            .request_elicitation(
                ElicitationRequest {
                    message: "Provide token?".to_owned(),
                    mode: ElicitationMode::Form {
                        requested_schema: json!({
                            "type": "object",
                            "properties": { "token": { "type": "string" } },
                        }),
                    },
                },
                CancellationToken::new(),
            )
            .await
    });
    let elicit_frame: Value =
        serde_json::from_str(&rx1.recv().await.expect("initial elicit")).expect("json");
    let elicit_id = elicit_frame["id"].as_str().expect("elicit id").to_owned();

    // Re-attach client 1 as Interactive without form elicitation capability: elicitation cancels
    // and runs the detached Deny policy, while the pending permission remains active.
    router
        .attach(
            1,
            AttachMode::Interactive,
            w1,
            AcpClientCapabilities::default(),
        )
        .await;
    let cancel: Value =
        serde_json::from_str(&rx1.recv().await.expect("elicit cancel")).expect("json");
    assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);
    assert_eq!(cancel["params"]["requestId"], elicit_id);
    assert_eq!(
        elicit_task.await.expect("join elicit"),
        Err(ElicitationError::Cancelled)
    );
    assert!(!perm_task.is_finished(), "permission must remain pending");
    assert_eq!(
        router.waiting_state(),
        Some(SessionActivityState::WaitingPermission)
    );

    assert!(
        router
            .resolve_permission_response(
                1,
                &RpcResponse::ok(
                    json!(perm_id),
                    json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
                ),
            )
            .await
    );
    assert_eq!(
        perm_task.await.expect("join perm"),
        PermissionDecision::Allow
    );
}

#[tokio::test]
async fn stalled_full_client_does_not_block_healthy_client_in_multi_client_mode() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let caps = AcpClientCapabilities::default();

    // Client 1 has a full capacity-1 channel and never reads from `_rx1`.
    let (w1, _rx1, _c1) = OutboundWriter::channel_with_capacity(1);
    assert_eq!(
        w1.try_send_line(r#"{"filler":1}"#.to_owned()),
        crate::writer::TrySendStatus::Sent
    );
    router.attach(1, AttachMode::Interactive, w1, caps).await;

    let (w2, mut rx2, _c2) = OutboundWriter::channel();
    router.attach(2, AttachMode::Interactive, w2, caps).await;

    let (perm_handler, mut perm_rx) = permission_channel();
    let check_task = tokio::spawn(async move {
        perm_handler
            .check(&PermissionRequest {
                tool_name: "bash",
                arguments: &json!({}),
                tool_call_id: None,
                summary: Some("bash"),
                reason: Some("test"),
                read_only: Some(false),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await
    });
    let pending = perm_rx.recv().await.expect("pending perm");

    let req_id = tokio::time::timeout(
        Duration::from_secs(1),
        router.request_permission(pending, Path::new("/work"), true),
    )
    .await
    .expect("broadcast must not block on stalled client 1")
    .expect("permission delivered to healthy client 2")
    .expect("req id");

    assert_eq!(
        router.attached_client_count(),
        1,
        "stalled client 1 must be evicted on full channel"
    );

    let delivered: Value =
        serde_json::from_str(&rx2.recv().await.expect("client 2 receives prompt")).expect("json");
    assert_eq!(delivered["id"], req_id);

    let allow_resp = RpcResponse::ok(
        json!(req_id),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } }),
    );
    assert!(router.resolve_permission_response(2, &allow_resp).await);
    assert_eq!(check_task.await.expect("join"), PermissionDecision::Allow);
}

#[tokio::test]
async fn evicting_stalled_client_applies_detached_policy_to_earlier_pending_prompt() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    let caps = AcpClientCapabilities::default();

    // Client 1 has capacity 1: P1 fills its channel, then P2 hits Full and evicts client 1.
    let (w1, _rx1, _c1) = OutboundWriter::channel_with_capacity(1);
    router.attach(1, AttachMode::Interactive, w1, caps).await;

    let (perm_handler, mut perm_rx) = permission_channel();
    let h1 = perm_handler.clone();
    let p1_task = tokio::spawn(async move {
        h1.check(&PermissionRequest {
            tool_name: "bash",
            arguments: &json!({ "command": "echo p1" }),
            tool_call_id: None,
            summary: Some("p1"),
            reason: None,
            read_only: Some(false),
            agent_id: None,
            bypass_session_cache: false,
        })
        .await
    });
    let p1_pending = perm_rx.recv().await.expect("p1 pending");
    let p1_id = router
        .request_permission(p1_pending, Path::new("/work"), true)
        .await
        .expect("p1 delivered")
        .expect("p1 id");
    assert_ne!(p1_id, "");

    let p2_task = tokio::spawn(async move {
        perm_handler
            .check(&PermissionRequest {
                tool_name: "bash",
                arguments: &json!({ "command": "echo p2" }),
                tool_call_id: None,
                summary: Some("p2"),
                reason: None,
                read_only: Some(false),
                agent_id: None,
                bypass_session_cache: false,
            })
            .await
    });
    let p2_pending = perm_rx.recv().await.expect("p2 pending");
    let p2_res = router
        .request_permission(p2_pending, Path::new("/work"), true)
        .await;
    assert_eq!(
        p2_res,
        Err(()),
        "p2 must fail closed when sole client is evicted"
    );
    assert_eq!(router.attached_client_count(), 0);
    assert_eq!(
        p1_task.await.expect("join p1"),
        PermissionDecision::Deny,
        "evicting sole client during P2 must deny earlier pending P1 under Deny policy"
    );
    assert_eq!(p2_task.await.expect("join p2"), PermissionDecision::Deny);
}

#[tokio::test]
async fn attached_session_capabilities_unions_live_clients_and_skips_closed() {
    let router = new_router(DetachedPermissionPolicy::Deny);
    assert_eq!(router.attached_session_capabilities(), None);

    let (w1, _rx1, _c1) = OutboundWriter::channel();
    let caps1 = AcpClientCapabilities {
        session: ClientSessionCapabilities {
            notices: true,
            compaction: false,
            team: false,
        },
        ..AcpClientCapabilities::default()
    };
    router.attach(1, AttachMode::Observer, w1, caps1).await;

    let (w2, rx2, _c2) = OutboundWriter::channel();
    let caps2 = AcpClientCapabilities {
        session: ClientSessionCapabilities {
            notices: false,
            compaction: true,
            team: true,
        },
        ..AcpClientCapabilities::default()
    };
    router.attach(2, AttachMode::Interactive, w2, caps2).await;

    assert_eq!(
        router.attached_session_capabilities(),
        Some(ClientSessionCapabilities {
            notices: true,
            compaction: true,
            team: true,
        })
    );

    // Dropping rx2 closes writer 2, so its capabilities are excluded from the union.
    drop(rx2);
    assert_eq!(
        router.attached_session_capabilities(),
        Some(ClientSessionCapabilities {
            notices: true,
            compaction: false,
            team: false,
        })
    );
}
