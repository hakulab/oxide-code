use indoc::indoc;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PluginManifest,
};
use ox_jsonrpc::{Request, Response, RpcError, read_line, write_message};
use serde_json::json;
use tokio::io::{BufReader, duplex};

use super::{request_host_complete, serve};
use crate::protocol::HostCompleteParams as WireHostCompleteParams;

async fn read_json<T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
) -> T {
    let line = read_line(reader)
        .await
        .expect("read line should succeed")
        .expect("line should be present");
    serde_json::from_str(&line).expect("payload should deserialize")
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
                "protocol_version": 1,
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

async fn run_compaction_serve_case(case: CompactionServeCase) {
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
    assert_eq!(
        host_req.method, HOST_METHOD_COMPLETE,
        "case `{}`",
        case.name
    );
    let complete_params: HostCompleteParams =
        serde_json::from_value(host_req.params.expect("host/complete params should exist"))
            .expect("host/complete params should deserialize");
    assert_eq!(
        complete_params.max_tokens, case.max_tokens,
        "case `{}`",
        case.name
    );
    assert!(
        complete_params
            .system
            .as_deref()
            .expect("system prompt should be set")
            .contains(case.sys_needle),
        "case `{}` system prompt missing `{}`",
        case.name,
        case.sys_needle
    );
    for needle in case.prompt_needles {
        assert!(
            complete_params.prompt.contains(needle),
            "case `{}` prompt missing `{needle}`",
            case.name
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
        "case `{}`",
        case.name
    );

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

#[tokio::test]
async fn serve_handles_initial_and_incremental_compaction() {
    let cases = [
        CompactionServeCase {
            name: "initial",
            max_tokens: Some(2048),
            req_id: 2,
            params: CompactionRpcParams {
                messages: vec![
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
                previous_summary: None,
                focus: Some("Keep file paths".to_owned()),
                hook_guidance: None,
                trigger: "manual".to_owned(),
                model: "claude-sonnet".to_owned(),
                cwd: None,
                prompt_file: None,
                prompt_override: None,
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
            },
            sys_needle: "compacting an ongoing coding agent conversation",
            prompt_needles: &["Implement stats plugin", "Keep file paths"],
            model_reply: "## Goal\nImplement stats plugin.",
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
                </compaction-summary>"#
            },
        },
        CompactionServeCase {
            name: "incremental",
            max_tokens: None,
            req_id: 3,
            params: CompactionRpcParams {
                messages: vec![Message::user("Add tests")],
                previous_summary: Some("## Goal\nImplement stats plugin.".to_owned()),
                focus: None,
                hook_guidance: Some("Preserve test names".to_owned()),
                trigger: "auto".to_owned(),
                model: "claude-sonnet".to_owned(),
                cwd: None,
                prompt_file: None,
                prompt_override: None,
                active_skills: None,
            },
            sys_needle: "updating an existing compaction summary",
            prompt_needles: &["Preserve test names"],
            model_reply: "## Goal\nUpdated summary.",
            expected_summary: indoc! {"
                <compaction-summary>
                ## Goal
                Updated summary.
                </compaction-summary>"
            },
        },
    ];

    for case in cases {
        run_compaction_serve_case(case).await;
    }
}

#[tokio::test]
async fn serve_propagates_host_complete_error() {
    let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(None).await;

    let params = CompactionRpcParams {
        messages: vec![Message::user("Compact this")],
        previous_summary: None,
        focus: None,
        hook_guidance: None,
        trigger: "manual".to_owned(),
        model: "claude-sonnet".to_owned(),
        cwd: None,
        prompt_file: None,
        prompt_override: None,
        active_skills: None,
    };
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
async fn initialize_rejects_malformed_non_null_params() {
    let (client_io, server_io) = duplex(4 * 1024);
    let (server_rx, server_tx) = tokio::io::split(server_io);
    let (client_rx, mut client_tx) = tokio::io::split(client_io);
    let mut client_rx = BufReader::new(client_rx);

    let server = tokio::spawn(async move { serve(server_rx, server_tx).await });

    write_message(
        &mut client_tx,
        &Request::new(
            1,
            "initialize",
            json!({ "config": { "max_tokens": "bad" } }),
        ),
    )
    .await
    .expect("write initialize should succeed");
    let err_resp: Response = read_json(&mut client_rx).await;
    assert_eq!(
        err_resp
            .error
            .expect("malformed initialize should error")
            .code,
        ox_jsonrpc::INVALID_PARAMS
    );

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

#[tokio::test]
async fn serve_rejects_unknown_method_and_invalid_compaction_params() {
    let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(None).await;

    write_message(
        &mut client_tx,
        &Request::new(2, "unknown/method", json!({})),
    )
    .await
    .expect("write unknown method should succeed");
    let unknown_resp: Response = read_json(&mut client_rx).await;
    assert_eq!(
        unknown_resp
            .error
            .expect("unknown method should error")
            .code,
        ox_jsonrpc::METHOD_NOT_FOUND
    );

    write_message(
        &mut client_tx,
        &Request::new(3, "compaction/compact", json!({ "messages": "not-a-list" })),
    )
    .await
    .expect("write invalid compaction params should succeed");
    let invalid_resp: Response = read_json(&mut client_rx).await;
    assert_eq!(
        invalid_resp
            .error
            .expect("invalid compaction params should error")
            .code,
        ox_jsonrpc::INVALID_PARAMS
    );

    shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
}

#[tokio::test]
async fn request_host_complete_handles_eof_malformed_and_missing_result() {
    let sample_params = || WireHostCompleteParams {
        prompt: "summarize".to_owned(),
        system: None,
        max_tokens: None,
    };

    let mut eof_lines = BufReader::new(&b""[..]);
    let mut sink = Vec::new();
    let eof_err = request_host_complete(&mut eof_lines, &mut sink, 1, sample_params())
        .await
        .expect_err("EOF should return internal error");
    assert_eq!(eof_err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(eof_err.message.contains("host closed connection"));

    let missing_input = indoc! {r#"
        not valid json
        {"jsonrpc":"2.0","id":"other-id","result":{"content":"ignore"}}
        {"jsonrpc":"2.0","id":"compaction-2"}
    "#};
    let mut missing_lines = BufReader::new(missing_input.as_bytes());
    let mut sink = Vec::new();
    let missing_err = request_host_complete(&mut missing_lines, &mut sink, 2, sample_params())
        .await
        .expect_err("missing result payload should error");
    assert_eq!(missing_err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(missing_err.message.contains("missing result payload"));

    let malformed_input = indoc! {r#"
        {"jsonrpc":"2.0","id":"compaction-3","result":{"wrong":1}}
    "#};
    let mut malformed_lines = BufReader::new(malformed_input.as_bytes());
    let mut sink = Vec::new();
    let malformed_err = request_host_complete(&mut malformed_lines, &mut sink, 3, sample_params())
        .await
        .expect_err("malformed result should error");
    assert_eq!(malformed_err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(
        malformed_err
            .message
            .contains("invalid host/complete result")
    );
}
