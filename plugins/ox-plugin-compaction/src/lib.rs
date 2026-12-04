//! Reference conversation compaction plugin for `oxide-code`.
//!
//! Handles `compaction/compact` over NDJSON-RPC 2.0 by building the compaction
//! system prompt and transcript via `ox-core`, delegating summarization back to
//! the host via `host/complete`, and returning [`CompactionRpcResult`].

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader};

use ox_core::compaction::{default_compaction_prompt, format_transcript};
use ox_core::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PluginManifest,
};
use ox_jsonrpc::{Request, Response, RpcError, parse_request, read_line, write_message};

const PLUGIN_NAME: &str = "ox-plugin-compaction";

#[derive(Debug, Default, Deserialize)]
struct CompactionPluginConfig {
    max_tokens: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    #[serde(default)]
    config: CompactionPluginConfig,
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: true,
    }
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

        if let Some(err) = resp.error {
            return Err(err);
        }

        let result = resp.result.ok_or_else(|| {
            RpcError::internal_error("host/complete response missing result payload")
        })?;
        return serde_json::from_value(result).map_err(|err| {
            RpcError::internal_error(format!("invalid host/complete result: {err}"))
        });
    }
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
    let compact: CompactionRpcParams = serde_json::from_value(params).map_err(|err| {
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

    let result = CompactionRpcResult {
        summary: completed.content,
    };

    serde_json::to_value(result).map_err(|err| {
        RpcError::internal_error(format!("failed to serialize compaction result: {err}"))
    })
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, mut writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader);
    let mut max_tokens: Option<u32> = None;
    let mut next_callback_id: u64 = 1;

    while let Some(line) = read_line(&mut lines)
        .await
        .context("failed to read JSON-RPC line")?
    {
        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                write_message(&mut writer, &err_resp)
                    .await
                    .context("failed to write JSON-RPC error response")?;
                continue;
            }
        };

        let Some(id) = req.id else {
            continue;
        };

        let params = req.params.unwrap_or(Value::Null);
        let response = match req.method.as_str() {
            "initialize" => {
                let parsed: InitializeParams = serde_json::from_value(params).unwrap_or_default();
                max_tokens = parsed.config.max_tokens;
                match serde_json::to_value(plugin_manifest()) {
                    Ok(value) => Response::ok(id, value),
                    Err(err) => Response::err(
                        id,
                        RpcError::internal_error(format!("failed to serialize manifest: {err}")),
                    ),
                }
            }

            "compaction/compact" => {
                match handle_compaction(
                    params,
                    max_tokens,
                    &mut lines,
                    &mut writer,
                    &mut next_callback_id,
                )
                .await
                {
                    Ok(value) => Response::ok(id, value),
                    Err(err) => Response::err(id, err),
                }
            }

            "shutdown" => {
                write_message(&mut writer, &Response::ok(id, json!({})))
                    .await
                    .context("failed to write shutdown response")?;
                break;
            }

            other => Response::err(id, RpcError::method_not_found(other)),
        };

        write_message(&mut writer, &response)
            .await
            .context("failed to write JSON-RPC response")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{BufReader, duplex};

    use ox_core::message::Message;
    use ox_core::plugin::{
        CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
        HostCompleteResult, PluginManifest,
    };
    use ox_jsonrpc::{Request, Response, RpcError, read_line, write_message};

    use super::serve;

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
    async fn serve_handles_initial_compaction() {
        let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(Some(2048)).await;

        let initial_params = CompactionRpcParams {
            messages: vec![
                Message::user("Implement stats plugin"),
                Message::assistant("Created ox-plugin-stats."),
            ],
            previous_summary: None,
            focus: Some("Keep file paths".to_owned()),
            hook_guidance: None,
            trigger: "manual".to_owned(),
            model: "claude-sonnet".to_owned(),
        };
        write_message(
            &mut client_tx,
            &Request::new(
                2,
                "compaction/compact",
                serde_json::to_value(&initial_params).expect("params should serialize"),
            ),
        )
        .await
        .expect("write initial compaction should succeed");

        let host_req: Request = read_json(&mut client_rx).await;
        assert_eq!(host_req.method, HOST_METHOD_COMPLETE);
        let complete_params: HostCompleteParams =
            serde_json::from_value(host_req.params.expect("host/complete params should exist"))
                .expect("host/complete params should deserialize");
        assert_eq!(complete_params.max_tokens, Some(2048));
        assert!(
            complete_params
                .system
                .as_deref()
                .expect("system prompt should be set")
                .contains("compacting an ongoing coding agent conversation")
        );
        assert!(complete_params.prompt.contains("Implement stats plugin"));
        assert!(complete_params.prompt.contains("Keep file paths"));

        let host_resp = Response::ok(
            host_req.id.expect("host request should have id"),
            serde_json::to_value(HostCompleteResult {
                content: "## Goal\nImplement stats plugin.".to_owned(),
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
        assert_eq!(compact_result.summary, "## Goal\nImplement stats plugin.");

        shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
    }

    #[tokio::test]
    async fn serve_handles_incremental_compaction() {
        let (mut client_tx, mut client_rx, server) = spawn_initialized_plugin(None).await;

        let incremental_params = CompactionRpcParams {
            messages: vec![Message::user("Add tests")],
            previous_summary: Some("## Goal\nImplement stats plugin.".to_owned()),
            focus: None,
            hook_guidance: Some("Preserve test names".to_owned()),
            trigger: "auto".to_owned(),
            model: "claude-sonnet".to_owned(),
        };
        write_message(
            &mut client_tx,
            &Request::new(
                3,
                "compaction/compact",
                serde_json::to_value(&incremental_params).expect("params should serialize"),
            ),
        )
        .await
        .expect("write incremental compaction should succeed");

        let host_req: Request = read_json(&mut client_rx).await;
        assert_eq!(host_req.method, HOST_METHOD_COMPLETE);
        let complete_params: HostCompleteParams =
            serde_json::from_value(host_req.params.expect("host/complete params should exist"))
                .expect("host/complete params should deserialize");
        assert_eq!(complete_params.max_tokens, None);
        assert!(
            complete_params
                .system
                .as_deref()
                .expect("system prompt should be set")
                .contains("updating an existing compaction summary")
        );
        assert!(complete_params.prompt.contains("Preserve test names"));

        let host_resp = Response::ok(
            host_req.id.expect("host request should have id"),
            serde_json::to_value(HostCompleteResult {
                content: "## Goal\nUpdated summary.".to_owned(),
            })
            .expect("result should serialize"),
        );
        write_message(&mut client_tx, &host_resp)
            .await
            .expect("write host/complete response should succeed");

        let compact_resp: Response = read_json(&mut client_rx).await;
        let compact_result: CompactionRpcResult = serde_json::from_value(
            compact_resp
                .result
                .expect("incremental compaction should succeed"),
        )
        .expect("compaction result should deserialize");
        assert_eq!(compact_result.summary, "## Goal\nUpdated summary.");

        shutdown_plugin(&mut client_tx, &mut client_rx, server).await;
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
}
