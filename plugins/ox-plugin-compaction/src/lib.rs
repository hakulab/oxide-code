//! Out-of-process conversation compaction plugin for `oxide-code`.
//!
//! Handles `compaction/compact` over NDJSON-RPC 2.0 by building the compaction system prompt and
//! transcript, delegating summarization back to the host via `host/complete`, and returning
//! `{ "summary": ... }`.

use std::fmt::Write as _;

use anyhow::{Context as _, Result};
use indoc::{formatdoc, indoc};
use ox_jsonrpc::{
    DispatchAction, Request, Response, RpcError, parse_optional_params, read_line, serve_ndjson,
    write_message,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite};

const PLUGIN_NAME: &str = "ox-plugin-compaction";
const HOST_METHOD_COMPLETE: &str = "host/complete";
const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;

const COMPACTION_SECTIONS: &str = indoc! {"
    ## Goal

    What the user is trying to accomplish.

    ## Progress

    Completed work, key decisions, and verified facts.

    ## Remaining

    Open tasks, blockers, and next steps.

    ## Constraints

    Explicit user requirements, conventions, or pitfalls to preserve."
};

#[derive(Debug, Default, Deserialize)]
struct CompactionPluginConfig {
    max_tokens: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    #[serde(default)]
    config: CompactionPluginConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireRole {
    User,
    Assistant,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentBlock {
    Text {
        text: String,
    },
    ToolCall {
        name: String,
        arguments: Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
    Attachment {
        media_type: String,
        filename: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    role: WireRole,
    #[serde(default)]
    content: Vec<WireContentBlock>,
}

#[derive(Debug, Deserialize)]
struct CompactionParams {
    messages: Vec<WireMessage>,
    previous_summary: Option<String>,
    focus: Option<String>,
    hook_guidance: Option<String>,
}

#[derive(Debug, Serialize)]
struct HostCompleteParams {
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct HostCompleteResult {
    content: String,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut max_tokens: Option<u32> = None;
    let mut next_callback_id: u64 = 1;

    serve_ndjson(reader, writer, async move |lines, writer, req| {
        let id = req.id.expect("serve_ndjson filters notifications");
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
                Ok(parsed) => {
                    max_tokens = parsed.config.max_tokens;
                    DispatchAction::Reply(Response::ok(id, plugin_manifest_json()))
                }
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "compaction/compact" => {
                match handle_compaction(params, max_tokens, lines, writer, &mut next_callback_id)
                    .await
                {
                    Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn plugin_manifest_json() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "tools": [],
        "commands": [],
        "compaction": true
    })
}

async fn handle_compaction<R, W>(
    params: Value,
    max_tokens: Option<u32>,
    lines: &mut R,
    writer: &mut W,
    next_callback_id: &mut u64,
) -> std::result::Result<Value, RpcError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let compact: CompactionParams = serde_json::from_value(params).map_err(|err| {
        RpcError::invalid_params(format!("invalid compaction/compact params: {err}"))
    })?;

    let is_incremental = compact.previous_summary.is_some();
    let system = default_compaction_prompt(is_incremental);
    let prompt = format_transcript(
        &compact.messages,
        compact.focus.as_deref(),
        compact.hook_guidance.as_deref(),
    );

    let callback_id = *next_callback_id;
    *next_callback_id = next_callback_id.saturating_add(1);

    let completed = request_host_complete(
        lines,
        writer,
        callback_id,
        HostCompleteParams {
            prompt,
            system: Some(system),
            max_tokens,
        },
    )
    .await?;

    Ok(json!({ "summary": completed.content }))
}

fn default_compaction_prompt(is_incremental: bool) -> String {
    if is_incremental {
        formatdoc! {"
            You are updating an existing compaction summary with newly completed conversation turns. Merge the previous summary and the new turns into a single up-to-date structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Drop obsolete details, preserve exact file paths, symbol names, commands, and error messages, and omit raw tool output dumps.
        "}
    } else {
        formatdoc! {"
            You are compacting an ongoing coding agent conversation so work can continue without losing critical state. Summarize the conversation into a concise, structured handoff with these sections:

            {COMPACTION_SECTIONS}

            Preserve exact file paths, symbol names, commands, and error messages. Omit raw tool output dumps and redundant chatter.
        "}
    }
}

fn format_transcript(
    messages: &[WireMessage],
    focus: Option<&str>,
    hook_guidance: Option<&str>,
) -> String {
    let mut out = String::new();
    for msg in messages {
        let role = match msg.role {
            WireRole::User => "USER",
            WireRole::Assistant => "ASSISTANT",
        };
        _ = writeln!(out, "[{role}]");
        for block in &msg.content {
            match block {
                WireContentBlock::Text { text } => {
                    _ = writeln!(out, "{text}");
                }

                WireContentBlock::ToolCall { name, arguments } => {
                    _ = writeln!(out, "ToolCall({name}): {arguments}");
                }

                WireContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let status = if *is_error { "error" } else { "ok" };
                    let rendered = truncate_chars(content, MAX_TOOL_OUTPUT_CHARS);
                    _ = writeln!(out, "ToolResult({call_id}, {status}): {rendered}");
                }

                WireContentBlock::Attachment {
                    media_type,
                    filename,
                } => {
                    let label = filename.as_deref().unwrap_or("unnamed");
                    _ = writeln!(out, "[Attachment: {label} ({media_type})]");
                }

                WireContentBlock::Other => {}
            }
        }
        out.push('\n');
    }

    if let Some(guidance) = hook_guidance.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "Additional compaction guidance:\n{guidance}\n");
    }
    if let Some(focus) = focus.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "User focus instructions:\n{focus}");
    }

    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}\n[truncated]")
}

async fn request_host_complete<R, W>(
    lines: &mut R,
    writer: &mut W,
    callback_id: u64,
    params: HostCompleteParams,
) -> std::result::Result<HostCompleteResult, RpcError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let req_id = Value::from(format!("compaction-{callback_id}"));
    let params_val = serde_json::to_value(params).map_err(|err| {
        RpcError::internal_error(format!("failed to serialize host/complete params: {err}"))
    })?;
    let host_req = Request::new(req_id.clone(), HOST_METHOD_COMPLETE, params_val);

    write_message(writer, &host_req)
        .await
        .map_err(|err| RpcError::internal_error(format!("failed to write host/complete: {err}")))?;

    loop {
        let Some(line) = read_line(lines).await.map_err(|err| {
            RpcError::internal_error(format!("failed to read host/complete response: {err}"))
        })?
        else {
            return Err(RpcError::internal_error(
                "host closed connection while awaiting host/complete response",
            ));
        };

        let Ok(resp) = serde_json::from_str::<Response>(&line) else {
            continue;
        };

        if resp.id != req_id {
            continue;
        }

        let result = resp.into_result()?;
        return serde_json::from_value(result).map_err(|err| {
            RpcError::internal_error(format!("invalid host/complete result: {err}"))
        });
    }
}

#[cfg(test)]
mod tests {
    use ox_core::message::Message;
    use ox_core::plugin::{
        CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
        HostCompleteResult, PluginManifest,
    };
    use ox_jsonrpc::{Request, Response, RpcError, read_line, write_message};
    use serde_json::json;
    use tokio::io::{BufReader, duplex};

    use super::{
        HostCompleteParams as WireHostCompleteParams, MAX_TOOL_OUTPUT_CHARS, WireContentBlock,
        WireMessage, WireRole, format_transcript, request_host_complete, serve,
    };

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

    #[tokio::test]
    async fn serve_handles_initial_and_incremental_compaction() {
        let cases = [
            (
                "initial",
                Some(2048),
                2,
                CompactionRpcParams {
                    messages: vec![
                        Message::user("Implement stats plugin"),
                        Message::assistant("Created ox-plugin-stats."),
                    ],
                    previous_summary: None,
                    focus: Some("Keep file paths".to_owned()),
                    hook_guidance: None,
                    trigger: "manual".to_owned(),
                    model: "claude-sonnet".to_owned(),
                },
                "compacting an ongoing coding agent conversation",
                &["Implement stats plugin", "Keep file paths"][..],
                "## Goal\nImplement stats plugin.",
            ),
            (
                "incremental",
                None,
                3,
                CompactionRpcParams {
                    messages: vec![Message::user("Add tests")],
                    previous_summary: Some("## Goal\nImplement stats plugin.".to_owned()),
                    focus: None,
                    hook_guidance: Some("Preserve test names".to_owned()),
                    trigger: "auto".to_owned(),
                    model: "claude-sonnet".to_owned(),
                },
                "updating an existing compaction summary",
                &["Preserve test names"][..],
                "## Goal\nUpdated summary.",
            ),
        ];

        for (name, max_tokens, req_id, params, sys_needle, prompt_needles, summary) in cases {
            let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(max_tokens).await;

            write_message(
                &mut client_tx,
                &Request::new(
                    req_id,
                    "compaction/compact",
                    serde_json::to_value(&params).expect("params should serialize"),
                ),
            )
            .await
            .expect("write compaction request should succeed");

            let host_req: Request = read_json(&mut client_rx).await;
            assert_eq!(host_req.method, HOST_METHOD_COMPLETE, "case `{name}`");
            let complete_params: HostCompleteParams =
                serde_json::from_value(host_req.params.expect("host/complete params should exist"))
                    .expect("host/complete params should deserialize");
            assert_eq!(complete_params.max_tokens, max_tokens, "case `{name}`");
            assert!(
                complete_params
                    .system
                    .as_deref()
                    .expect("system prompt should be set")
                    .contains(sys_needle),
                "case `{name}` system prompt missing `{sys_needle}`"
            );
            for needle in prompt_needles {
                assert!(
                    complete_params.prompt.contains(needle),
                    "case `{name}` prompt missing `{needle}`"
                );
            }

            let host_resp = Response::ok(
                host_req.id.expect("host request should have id"),
                serde_json::to_value(HostCompleteResult {
                    content: summary.to_owned(),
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
            assert_eq!(compact_result.summary, summary, "case `{name}`");

            shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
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
            -32602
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

    #[test]
    fn format_transcript_renders_all_content_block_variants_and_truncates_tool_output() {
        let oversized = "x".repeat(MAX_TOOL_OUTPUT_CHARS + 25);
        let messages = vec![
            WireMessage {
                role: WireRole::Assistant,
                content: vec![
                    WireContentBlock::Text {
                        text: "Checking file".to_owned(),
                    },
                    WireContentBlock::ToolCall {
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/lib.rs" }),
                    },
                    WireContentBlock::Other,
                ],
            },
            WireMessage {
                role: WireRole::User,
                content: vec![
                    WireContentBlock::ToolResult {
                        call_id: "c1".to_owned(),
                        content: "ok output".to_owned(),
                        is_error: false,
                    },
                    WireContentBlock::ToolResult {
                        call_id: "c2".to_owned(),
                        content: oversized,
                        is_error: true,
                    },
                    WireContentBlock::Attachment {
                        media_type: "image/png".to_owned(),
                        filename: Some("shot.png".to_owned()),
                    },
                    WireContentBlock::Attachment {
                        media_type: "application/pdf".to_owned(),
                        filename: None,
                    },
                ],
            },
        ];

        let rendered = format_transcript(&messages, None, None);

        assert!(rendered.contains("[ASSISTANT]\nChecking file\n"));
        assert!(rendered.contains(r#"ToolCall(read): {"path":"src/lib.rs"}"#));
        assert!(rendered.contains("ToolResult(c1, ok): ok output"));
        assert!(rendered.contains("ToolResult(c2, error): "));
        assert!(rendered.contains("\n[truncated]\n"));
        assert!(rendered.contains("[Attachment: shot.png (image/png)]"));
        assert!(rendered.contains("[Attachment: unnamed (application/pdf)]"));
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

        let missing_input = concat!(
            "not valid json\n",
            r#"{"jsonrpc":"2.0","id":"other-id","result":{"content":"ignore"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":"compaction-2"}"#,
            "\n",
        );
        let mut missing_lines = BufReader::new(missing_input.as_bytes());
        let mut sink = Vec::new();
        let missing_err = request_host_complete(&mut missing_lines, &mut sink, 2, sample_params())
            .await
            .expect_err("missing result payload should error");
        assert_eq!(missing_err.code, ox_jsonrpc::INTERNAL_ERROR);
        assert!(missing_err.message.contains("missing result payload"));

        let malformed_input = concat!(
            r#"{"jsonrpc":"2.0","id":"compaction-3","result":{"wrong":1}}"#,
            "\n",
        );
        let mut malformed_lines = BufReader::new(malformed_input.as_bytes());
        let mut sink = Vec::new();
        let malformed_err =
            request_host_complete(&mut malformed_lines, &mut sink, 3, sample_params())
                .await
                .expect_err("malformed result should error");
        assert_eq!(malformed_err.code, ox_jsonrpc::INTERNAL_ERROR);
        assert!(
            malformed_err
                .message
                .contains("invalid host/complete result")
        );
    }
}
