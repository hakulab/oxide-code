use indoc::indoc;
use ox_jsonrpc::testing::DuplexRpcClient;
use ox_jsonrpc::{Notification, REQUEST_CANCELLED, Response, RpcError};
use ox_protocol::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PROTOCOL_VERSION, PluginManifest, WireContentBlock, WireMessage, WireRole,
};
use serde_json::{Value, json};

use super::serve;

#[tokio::test]
async fn serve_handles_initial_incremental_and_empty_compaction() {
    let cases = [
        initial_compaction_case(),
        CompactionServeCase {
            name: "incremental",
            max_tokens: None,
            req_id: 3,
            params: CompactionRpcParams {
                previous_summary: Some(
                    indoc! {"
                        ## Goal
                        Implement stats plugin."
                    }
                    .to_owned(),
                ),
                hook_guidance: Some("Preserve test names".to_owned()),
                ..sample_compaction_params(vec![user_text("Add tests")], "auto")
            },
            sys_needle: "updating an existing compaction summary",
            prompt_needles: &[
                "[PREVIOUS SUMMARY]",
                "Implement stats plugin.",
                "Preserve test names",
            ],
            model_reply: indoc! {"
                ## Goal
                Updated summary."
            },
            expected_summary: indoc! {"
                ## Goal
                Updated summary."
            },
            expected_modified_files: &[],
            expected_read_files: &[],
        },
        incremental_echoed_wrapper_case(),
        CompactionServeCase {
            name: "empty_reply",
            max_tokens: None,
            req_id: 5,
            params: CompactionRpcParams {
                previous_summary: Some("   \n\t ".to_owned()),
                previous_modified_files: vec!["src/prev_mod.rs".to_owned()],
                previous_read_files: vec!["src/prev_read.rs".to_owned()],
                ..sample_compaction_params(
                    vec![
                        user_text("Compact this"),
                        WireMessage {
                            role: WireRole::Assistant,
                            content: vec![
                                WireContentBlock::ToolCall {
                                    id: "w1".to_owned(),
                                    name: "write".to_owned(),
                                    arguments: json!({ "path": "src/new_mod.rs" }),
                                    thought_signature: None,
                                },
                                WireContentBlock::ToolCall {
                                    id: "r1".to_owned(),
                                    name: "read".to_owned(),
                                    arguments: json!({ "path": "src/new_read.rs" }),
                                    thought_signature: None,
                                },
                            ],
                        },
                    ],
                    "manual",
                )
            },
            sys_needle: "compacting an ongoing coding agent conversation",
            prompt_needles: &["Compact this"],
            model_reply: "   \n  ",
            expected_summary: "",
            expected_modified_files: &[],
            expected_read_files: &[],
        },
    ];

    for case in cases {
        run_compaction_serve_case(case).await;
    }
}

#[tokio::test]
async fn serve_propagates_host_complete_error() {
    let (mut rpc, server) = spawn_initialized_plugin(None).await;

    let params = sample_compaction_params(vec![user_text("Compact this")], "manual");
    rpc.send_request_with_id(
        json!(4),
        "compaction/compact",
        serde_json::to_value(&params).expect("params should serialize"),
    )
    .await
    .expect("write error-path compaction should succeed");

    let host_req = rpc.read_request().await.expect("read host request");
    let host_err = Response::err(
        host_req.id.expect("host request should have id"),
        RpcError::internal_error("provider rate limited"),
    );
    rpc.write_frame(&host_err)
        .await
        .expect("write host error should succeed");

    let err_resp = rpc.read_response().await.expect("read error response");
    let rpc_err = err_resp.error.expect("host error should propagate");
    assert!(rpc_err.message.contains("provider rate limited"));

    let shutdown_resp = rpc.shutdown(server).await.expect("shutdown should succeed");
    assert!(shutdown_resp.error.is_none());
}

#[tokio::test]
async fn serve_cancels_in_flight_compaction_forwards_cancel_to_host_and_stays_healthy() {
    let (mut rpc, server) = spawn_initialized_plugin(None).await;

    let params = sample_compaction_params(vec![user_text("Slow compaction")], "manual");
    rpc.send_request_with_id(
        json!(10),
        "compaction/compact",
        serde_json::to_value(&params).expect("params should serialize"),
    )
    .await
    .expect("write compaction request should succeed");

    let host_req = rpc.read_request().await.expect("read host request");
    assert_eq!(host_req.method, HOST_METHOD_COMPLETE);
    let host_req_id = host_req.id.expect("host request should have id");

    rpc.send_cancel(10)
        .await
        .expect("write $/cancelRequest should succeed");

    let mut saw_forwarded_cancel = false;
    let mut saw_cancelled_response = false;
    while !saw_forwarded_cancel || !saw_cancelled_response {
        let frame = rpc.read_frame().await.expect("read frame");
        if frame.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
            let note: Notification =
                serde_json::from_value(frame).expect("cancel notification should deserialize");
            let cancelled_id = note
                .params
                .as_ref()
                .and_then(|params| params.get("id"))
                .cloned();
            assert_eq!(cancelled_id, Some(host_req_id.clone()));
            saw_forwarded_cancel = true;
        } else {
            let resp: Response =
                serde_json::from_value(frame).expect("response should deserialize");
            assert_eq!(resp.id, json!(10));
            let err = resp.error.expect("cancelled compaction must return error");
            assert_eq!(err.code, REQUEST_CANCELLED);
            saw_cancelled_response = true;
        }
    }

    let follow_up_params = sample_compaction_params(vec![user_text("Follow-up turn")], "manual");
    rpc.send_request_with_id(
        json!(11),
        "compaction/compact",
        serde_json::to_value(&follow_up_params).expect("follow-up params should serialize"),
    )
    .await
    .expect("write follow-up compaction should succeed");

    let follow_up_host_req = rpc
        .read_request()
        .await
        .expect("read follow-up host request");
    assert_eq!(follow_up_host_req.method, HOST_METHOD_COMPLETE);
    rpc.write_frame(&Response::ok(
        follow_up_host_req.id.expect("follow-up host id"),
        serde_json::to_value(HostCompleteResult {
            content: "## Goal\nRecovered cleanly.".to_owned(),
            stop_reason: None,
        })
        .expect("follow-up result should serialize"),
    ))
    .await
    .expect("write follow-up host response should succeed");

    let follow_up_resp = rpc.read_response().await.expect("read follow-up response");
    assert_eq!(follow_up_resp.id, json!(11));
    let follow_up_result: CompactionRpcResult =
        serde_json::from_value(follow_up_resp.result.expect("follow-up should succeed"))
            .expect("follow-up result should deserialize");
    assert_eq!(follow_up_result.summary, "## Goal\nRecovered cleanly.");

    let shutdown_resp = rpc.shutdown(server).await.expect("shutdown should succeed");
    assert!(shutdown_resp.error.is_none());
}

#[tokio::test]
async fn serve_rejects_invalid_rpc_requests() {
    let (mut rpc, server_rx, server_tx) = DuplexRpcClient::pair();
    let server = tokio::spawn(async move { serve(server_rx, server_tx).await });

    let cases = [
        (
            "malformed_initialize",
            1,
            "initialize",
            json!({ "config": { "max_tokens": "bad" } }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "unknown_initialize_config_field",
            2,
            "initialize",
            json!({ "config": { "unknown_field": true } }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "zero_max_tokens_initialize",
            3,
            "initialize",
            json!({ "config": { "max_tokens": 0 } }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "invalid_compaction_params",
            4,
            "compaction/compact",
            json!({ "messages": "not-a-list" }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "empty_messages_without_previous_summary",
            5,
            "compaction/compact",
            json!({ "messages": [] }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "unknown_method",
            6,
            "unknown/method",
            json!({}),
            ox_jsonrpc::METHOD_NOT_FOUND,
        ),
    ];

    for (name, id, method, params, expected_code) in cases {
        rpc.send_request_with_id(json!(id), method, params)
            .await
            .expect("write request should succeed");
        let resp = rpc.read_response().await.expect("read response");
        let err = resp
            .error
            .unwrap_or_else(|| panic!("case `{name}` should return error"));
        assert_eq!(err.code, expected_code, "case `{name}`");
    }

    let shutdown_resp = rpc.shutdown(server).await.expect("shutdown should succeed");
    assert!(shutdown_resp.error.is_none());
}

struct CompactionServeCase {
    name: &'static str,
    max_tokens: Option<u32>,
    req_id: u64,
    params: CompactionRpcParams,
    sys_needle: &'static str,
    prompt_needles: &'static [&'static str],
    model_reply: &'static str,
    expected_summary: &'static str,
    expected_modified_files: &'static [&'static str],
    expected_read_files: &'static [&'static str],
}

fn initial_compaction_case() -> CompactionServeCase {
    CompactionServeCase {
        name: "initial",
        max_tokens: Some(2048),
        req_id: 2,
        params: CompactionRpcParams {
            focus: Some("Keep file paths".to_owned()),
            prompt_append: Some("Preserve subagent findings for {{model}}.".to_owned()),
            session_id: Some("session-42".to_owned()),
            ..sample_compaction_params(
                vec![
                    user_text("Implement stats plugin"),
                    WireMessage {
                        role: WireRole::Assistant,
                        content: vec![
                            WireContentBlock::Text {
                                text: "Created ox-plugin-stats.".to_owned(),
                            },
                            WireContentBlock::ToolCall {
                                id: "c1".to_owned(),
                                name: "write".to_owned(),
                                arguments: json!({
                                    "path": "plugins/ox-plugin-stats/src/lib.rs"
                                }),
                                thought_signature: None,
                            },
                        ],
                    },
                ],
                "manual",
            )
        },
        sys_needle: "Preserve subagent findings for test-model.",
        prompt_needles: &["Implement stats plugin", "Keep file paths"],
        model_reply: indoc! {"
            ## Goal
            Implement stats plugin."
        },
        expected_summary: indoc! {"
            ## Goal
            Implement stats plugin."
        },
        expected_modified_files: &["plugins/ox-plugin-stats/src/lib.rs"],
        expected_read_files: &[],
    }
}

fn incremental_echoed_wrapper_case() -> CompactionServeCase {
    CompactionServeCase {
        name: "incremental_echoed_wrapper",
        max_tokens: None,
        req_id: 4,
        params: CompactionRpcParams {
            previous_summary: Some(
                indoc! {"
                    ## Goal
                    Implement stats plugin."
                }
                .to_owned(),
            ),
            previous_modified_files: vec!["src/lib.rs".to_owned()],
            previous_read_files: vec!["Cargo.toml".to_owned()],
            ..sample_compaction_params(
                vec![
                    user_text("Refine docs"),
                    WireMessage {
                        role: WireRole::Assistant,
                        content: vec![WireContentBlock::ToolCall {
                            id: "r1".to_owned(),
                            name: "read".to_owned(),
                            arguments: json!({ "path": "README.md" }),
                            thought_signature: None,
                        }],
                    },
                ],
                "auto",
            )
        },
        sys_needle: "updating an existing compaction summary",
        prompt_needles: &["[PREVIOUS SUMMARY]", "Refine docs"],
        model_reply: indoc! {"
            <compaction-summary>
            ## Goal
            Updated summary.

            <modified-files>
            src/echoed.rs
            </modified-files>
            </compaction-summary>"
        },
        expected_summary: indoc! {"
            ## Goal
            Updated summary."
        },
        expected_modified_files: &["src/lib.rs"],
        expected_read_files: &["Cargo.toml", "README.md"],
    }
}

fn user_text(text: &str) -> WireMessage {
    WireMessage {
        role: WireRole::User,
        content: vec![WireContentBlock::Text {
            text: text.to_owned(),
        }],
    }
}

fn sample_compaction_params(messages: Vec<WireMessage>, trigger: &str) -> CompactionRpcParams {
    CompactionRpcParams {
        messages,
        previous_summary: None,
        previous_modified_files: Vec::new(),
        previous_read_files: Vec::new(),
        focus: None,
        hook_guidance: None,
        trigger: trigger.to_owned(),
        model: "test-model".to_owned(),
        cwd: None,
        trusted: None,
        prompt_file: None,
        prompt_override: None,
        prompt_append: None,
        session_id: None,
    }
}

async fn run_compaction_serve_case(case: CompactionServeCase) {
    let case_name = case.name;
    let sys_needle = case.sys_needle;
    let (mut rpc, server) = spawn_initialized_plugin(case.max_tokens).await;

    rpc.send_request_with_id(
        json!(case.req_id),
        "compaction/compact",
        serde_json::to_value(&case.params).expect("params should serialize"),
    )
    .await
    .expect("write compaction request should succeed");

    let host_req = rpc.read_request().await.expect("read host request");
    assert_eq!(host_req.method, HOST_METHOD_COMPLETE, "case `{case_name}`");
    let complete_params: HostCompleteParams =
        serde_json::from_value(host_req.params.expect("host/complete params should exist"))
            .expect("host/complete params should deserialize");
    assert_eq!(
        complete_params.session_id, case.params.session_id,
        "case `{case_name}`"
    );
    assert_eq!(
        complete_params.max_tokens, case.max_tokens,
        "case `{case_name}`"
    );
    assert!(
        complete_params
            .system
            .as_deref()
            .expect("system prompt should be set")
            .contains(sys_needle),
        "case `{case_name}` system prompt missing `{sys_needle}`"
    );
    for needle in case.prompt_needles {
        assert!(
            complete_params.prompt.contains(needle),
            "case `{case_name}` prompt missing `{needle}`"
        );
    }

    let host_resp = Response::ok(
        host_req.id.expect("host request should have id"),
        serde_json::to_value(HostCompleteResult {
            content: case.model_reply.to_owned(),
            stop_reason: None,
        })
        .expect("result should serialize"),
    );
    rpc.write_frame(&host_resp)
        .await
        .expect("write host/complete response should succeed");

    let compact_resp = rpc.read_response().await.expect("read compaction response");
    let compact_result: CompactionRpcResult =
        serde_json::from_value(compact_resp.result.expect("compaction should succeed"))
            .expect("compaction result should deserialize");
    assert_eq!(
        compact_result.summary, case.expected_summary,
        "case `{case_name}`"
    );
    assert_eq!(
        compact_result.modified_files, case.expected_modified_files,
        "case `{case_name}`"
    );
    assert_eq!(
        compact_result.read_files, case.expected_read_files,
        "case `{case_name}`"
    );

    let shutdown_resp = rpc.shutdown(server).await.expect("shutdown should succeed");
    assert!(shutdown_resp.error.is_none());
}

async fn spawn_initialized_plugin(
    max_tokens: Option<u32>,
) -> (DuplexRpcClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (mut rpc, server_rx, server_tx) = DuplexRpcClient::pair();
    let server = tokio::spawn(async move { serve(server_rx, server_tx).await });

    let init_resp = rpc
        .call(
            "initialize",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "config": { "max_tokens": max_tokens }
            }),
        )
        .await
        .expect("initialize should succeed");
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("initialize should succeed"))
            .expect("manifest should deserialize");
    assert_eq!(manifest.name, "ox-plugin-compaction");
    assert_eq!(manifest.protocol_version, Some(PROTOCOL_VERSION));
    assert!(manifest.compaction);
    assert!(manifest.capabilities.cancellation);

    (rpc, server)
}
