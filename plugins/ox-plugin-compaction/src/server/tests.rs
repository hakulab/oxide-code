use indoc::indoc;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PROTOCOL_VERSION, PluginManifest,
};
use ox_jsonrpc::{Request, Response, RpcError, read_line, write_message};
use serde_json::json;
use tokio::io::{BufReader, duplex};

use super::{request_host_complete, serve};
use crate::protocol::HostCompleteParams as WireHostCompleteParams;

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
                ..sample_compaction_params(vec![Message::user("Add tests")], "auto")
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
                <compaction-summary>
                ## Goal
                Updated summary.
                </compaction-summary>"
            },
        },
        CompactionServeCase {
            name: "incremental_echoed_wrapper",
            max_tokens: None,
            req_id: 4,
            params: CompactionRpcParams {
                previous_summary: Some(
                    indoc! {"
                        ## Goal
                        Implement stats plugin.

                        <modified-files>
                        src/lib.rs
                        </modified-files>"
                    }
                    .to_owned(),
                ),
                ..sample_compaction_params(vec![Message::user("Refine docs")], "auto")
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
                <compaction-summary>
                ## Goal
                Updated summary.

                <modified-files>
                src/lib.rs
                </modified-files>
                </compaction-summary>"
            },
        },
        CompactionServeCase {
            name: "empty_reply",
            max_tokens: None,
            req_id: 5,
            params: CompactionRpcParams {
                previous_summary: Some("   \n\t ".to_owned()),
                ..sample_compaction_params(vec![Message::user("Compact this")], "manual")
            },
            sys_needle: "compacting an ongoing coding agent conversation",
            prompt_needles: &["Compact this"],
            model_reply: "   \n  ",
            expected_summary: "",
        },
    ];

    for case in cases {
        run_compaction_serve_case(case).await;
    }
}

#[tokio::test]
async fn serve_propagates_host_complete_error() {
    let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(None).await;

    let params = sample_compaction_params(vec![Message::user("Compact this")], "manual");
    write_message(
        &mut client_tx,
        &Request::new(
            4,
            "compaction/compact",
            serde_json::to_value(&params).expect("params should serialize"),
        ),
    )
    .await
    .expect("write error-path compaction should succeed");

    let host_req: Request = read_json(&mut client_rx).await;
    let host_err = Response::err(
        host_req.id.expect("host request should have id"),
        RpcError::internal_error("provider rate limited"),
    );
    write_message(&mut client_tx, &host_err)
        .await
        .expect("write host error should succeed");

    let err_resp: Response = read_json(&mut client_rx).await;
    let rpc_err = err_resp.error.expect("host error should propagate");
    assert!(rpc_err.message.contains("provider rate limited"));

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

#[tokio::test]
async fn serve_rejects_invalid_rpc_requests() {
    let (client_io, server_io) = duplex(4 * 1024);
    let (server_rx, server_tx) = tokio::io::split(server_io);
    let (client_rx, mut client_tx) = tokio::io::split(client_io);
    let mut client_rx = BufReader::new(client_rx);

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
            "invalid_compaction_params",
            2,
            "compaction/compact",
            json!({ "messages": "not-a-list" }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "empty_messages_without_previous_summary",
            3,
            "compaction/compact",
            json!({ "messages": [] }),
            ox_jsonrpc::INVALID_PARAMS,
        ),
        (
            "unknown_method",
            4,
            "unknown/method",
            json!({}),
            ox_jsonrpc::METHOD_NOT_FOUND,
        ),
    ];

    for (name, id, method, params, expected_code) in cases {
        write_message(&mut client_tx, &Request::new(id, method, params))
            .await
            .expect("write request should succeed");
        let resp: Response = read_json(&mut client_rx).await;
        let err = resp
            .error
            .unwrap_or_else(|| panic!("case `{name}` should return error"));
        assert_eq!(err.code, expected_code, "case `{name}`");
    }

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

#[tokio::test]
async fn request_host_complete_errors_on_eof_missing_and_malformed_result() {
    let sample_params = || WireHostCompleteParams {
        prompt: "summarize".to_owned(),
        system: None,
        profile: None,
        model: None,
        reasoning_effort: None,
        max_tokens: None,
    };

    let cases = [
        ("eof", 1, "", "host closed connection"),
        (
            "missing_result_after_noise",
            2,
            indoc! {r#"
                not valid json
                {"jsonrpc":"2.0","id":"other-id","result":{"content":"ignore"}}
                {"jsonrpc":"2.0","id":"compaction-2"}
            "#},
            "missing result payload",
        ),
        (
            "malformed_result",
            3,
            indoc! {r#"
                {"jsonrpc":"2.0","id":"compaction-3","result":{"wrong":1}}
            "#},
            "invalid host/complete result",
        ),
    ];

    for (name, callback_id, wire_input, expected_needle) in cases {
        let mut lines = BufReader::new(wire_input.as_bytes());
        let mut sink = Vec::new();

        let err = request_host_complete(&mut lines, &mut sink, callback_id, sample_params())
            .await
            .expect_err("case should return internal error");
        let message = &err.message;

        assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR, "case `{name}`");
        assert!(
            message.contains(expected_needle),
            "case `{name}` expected `{expected_needle}` in `{message}`"
        );
    }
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
}

fn initial_compaction_case() -> CompactionServeCase {
    CompactionServeCase {
        name: "initial",
        max_tokens: Some(2048),
        req_id: 2,
        params: CompactionRpcParams {
            focus: Some("Keep file paths".to_owned()),
            prompt_append: Some("Preserve subagent findings for {{model}}.".to_owned()),
            active_skills: Some(
                indoc! {r#"
                    <active-skills>
                    <skill name="rust">
                    Use indoc.
                    </skill>
                    </active-skills>"#
                }
                .to_owned(),
            ),
            subagent_outputs: Some(
                indoc! {r#"
                    <subagent-outputs>
                    <subagent profile="reviewer" task="Check stats">
                    Looks good.
                    </subagent>
                    </subagent-outputs>"#
                }
                .to_owned(),
            ),
            ..sample_compaction_params(
                vec![
                    Message::user("Implement stats plugin"),
                    Message {
                        role: Role::Assistant,
                        content: vec![
                            ContentBlock::Text {
                                text: "Created ox-plugin-stats.".to_owned(),
                            },
                            ContentBlock::ToolCall {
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
        expected_summary: indoc! {r#"
            <compaction-summary>
            ## Goal
            Implement stats plugin.

            <modified-files>
            plugins/ox-plugin-stats/src/lib.rs
            </modified-files>

            <active-skills>
            <skill name="rust">
            Use indoc.
            </skill>
            </active-skills>

            <subagent-outputs>
            <subagent profile="reviewer" task="Check stats">
            Looks good.
            </subagent>
            </subagent-outputs>
            </compaction-summary>"#
        },
    }
}

fn sample_compaction_params(messages: Vec<Message>, trigger: &str) -> CompactionRpcParams {
    CompactionRpcParams {
        messages,
        previous_summary: None,
        focus: None,
        hook_guidance: None,
        trigger: trigger.to_owned(),
        model: "test-model".to_owned(),
        cwd: None,
        trusted: None,
        prompt_file: None,
        prompt_override: None,
        prompt_append: None,
        active_skills: None,
        subagent_outputs: None,
    }
}

async fn run_compaction_serve_case(case: CompactionServeCase) {
    let case_name = case.name;
    let sys_needle = case.sys_needle;
    let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(case.max_tokens).await;

    write_message(
        &mut client_tx,
        &Request::new(
            case.req_id,
            "compaction/compact",
            serde_json::to_value(&case.params).expect("params should serialize"),
        ),
    )
    .await
    .expect("write compaction request should succeed");

    let host_req: Request = read_json(&mut client_rx).await;
    assert_eq!(host_req.method, HOST_METHOD_COMPLETE, "case `{case_name}`");
    let complete_params: HostCompleteParams =
        serde_json::from_value(host_req.params.expect("host/complete params should exist"))
            .expect("host/complete params should deserialize");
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
        })
        .expect("result should serialize"),
    );
    write_message(&mut client_tx, &host_resp)
        .await
        .expect("write host/complete response should succeed");

    let compact_resp: Response = read_json(&mut client_rx).await;
    let compact_result: CompactionRpcResult =
        serde_json::from_value(compact_resp.result.expect("compaction should succeed"))
            .expect("compaction result should deserialize");
    assert_eq!(
        compact_result.summary, case.expected_summary,
        "case `{case_name}`"
    );

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

async fn spawn_initialized_plugin(
    max_tokens: Option<u32>,
) -> (
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (client_io, server_io) = duplex(16 * 1024);
    let (server_rx, server_tx) = tokio::io::split(server_io);
    let (client_rx, mut client_tx) = tokio::io::split(client_io);
    let mut client_rx = BufReader::new(client_rx);

    let server = tokio::spawn(async move { serve(server_rx, server_tx).await });

    write_message(
        &mut client_tx,
        &Request::new(
            1,
            "initialize",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "config": { "max_tokens": max_tokens }
            }),
        ),
    )
    .await
    .expect("write initialize should succeed");
    let init_resp: Response = read_json(&mut client_rx).await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("initialize should succeed"))
            .expect("manifest should deserialize");
    assert_eq!(manifest.name, "ox-plugin-compaction");
    assert_eq!(manifest.protocol_version, Some(PROTOCOL_VERSION));
    assert!(manifest.compaction);

    (client_tx, client_rx, server)
}

async fn shutdown_plugin(
    client_tx: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    client_rx: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    write_message(client_tx, &Request::new(99, "shutdown", json!({})))
        .await
        .expect("write shutdown should succeed");
    let shutdown_resp: Response = read_json(client_rx).await;
    assert!(shutdown_resp.error.is_none());

    server
        .await
        .expect("server task should join")
        .expect("server should exit cleanly");
}

async fn read_json<T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
) -> T {
    let line = read_line(reader)
        .await
        .expect("read line should succeed")
        .expect("line should be present");
    serde_json::from_str(&line).expect("payload should deserialize")
}
