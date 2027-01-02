//! Bidirectional NDJSON-RPC 2.0 stdio server loop and `compaction/compact` dispatch.

use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, IncomingRequest, PeerHandle, Response, RpcError, parse_optional_params,
    parse_params, serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, InitializeParams, PluginCapabilities, PluginManifest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::prompt::{PromptInputs, resolve_compaction_prompt};
use crate::transcript::{extract_files, format_transcript, sanitize_model_summary};

const PLUGIN_NAME: &str = "ox-plugin-compaction";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionPluginConfig {
    max_tokens: Option<u32>,
}

/// Serves concurrent bidirectional NDJSON-RPC 2.0 plugin requests from `reader` and writes
/// responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut max_tokens: Option<u32> = None;

    serve_ndjson_bidirectional(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        "compaction",
        move |req, cancel, peer| {
            let IncomingRequest { id, method, params } = req;

            match method.as_str() {
                "initialize" => match handle_initialize(params, &mut max_tokens) {
                    Ok(manifest) => ConcurrentAction::Reply(Response::ok_serialize(id, &manifest)),
                    Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                },

                "compaction/compact" => {
                    let configured_max_tokens = max_tokens;
                    let peer = peer.clone();
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_compaction(params, configured_max_tokens, &peer, &cancel).await
                        {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),

                other => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other)))
                }
            }
        },
    )
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn handle_initialize(
    params: Value,
    max_tokens: &mut Option<u32>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<CompactionPluginConfig> =
        parse_optional_params("initialize", params)?;
    if parsed.config.max_tokens == Some(0) {
        return Err(RpcError::invalid_params(
            "invalid initialize params: max_tokens must be >= 1",
        ));
    }
    *max_tokens = parsed.config.max_tokens;
    Ok(plugin_manifest())
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        compaction: true,
        capabilities: PluginCapabilities {
            cancellation: true,
            ..PluginCapabilities::default()
        },
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

async fn handle_compaction(
    params: Value,
    max_tokens: Option<u32>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<CompactionRpcResult, RpcError> {
    let compact: CompactionRpcParams = parse_params("compaction/compact", params)?;

    let previous_summary = compact
        .previous_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if compact.messages.is_empty() && previous_summary.is_none() {
        return Err(RpcError::invalid_params(
            "compaction/compact requires at least one message or a non-empty previous_summary",
        ));
    }

    let is_incremental = previous_summary.is_some();
    let trusted = compact.trusted == Some(true);
    let model = (!compact.model.is_empty()).then_some(compact.model.as_str());
    let system = resolve_compaction_prompt(&PromptInputs {
        cwd: compact.cwd.as_deref(),
        trusted,
        model,
        prompt_file: compact.prompt_file.as_deref(),
        prompt_override: compact.prompt_override.as_deref(),
        prompt_append: compact.prompt_append.as_deref(),
        is_incremental,
    })?;
    let prompt = format_transcript(
        &compact.messages,
        previous_summary,
        compact.focus.as_deref(),
        compact.hook_guidance.as_deref(),
    );

    let completed: HostCompleteResult = peer
        .call(
            HOST_METHOD_COMPLETE,
            &HostCompleteParams {
                prompt,
                system: Some(system),
                profile: None,
                model: None,
                reasoning_effort: None,
                max_tokens,
                session_id: compact.session_id.clone(),
                timeout_ms: None,
            },
            Some(cancel),
        )
        .await?;

    let body = sanitize_model_summary(&completed.content);
    if body.is_empty() {
        return Ok(CompactionRpcResult {
            summary: String::new(),
            modified_files: Vec::new(),
            read_files: Vec::new(),
        });
    }

    let files = extract_files(
        &compact.messages,
        &compact.previous_modified_files,
        &compact.previous_read_files,
    );

    Ok(CompactionRpcResult {
        summary: body,
        modified_files: files.modified.into_iter().collect(),
        read_files: files.read.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests;
