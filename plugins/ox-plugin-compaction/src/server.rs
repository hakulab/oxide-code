//! NDJSON-RPC 2.0 stdio server loop and `compaction/compact` dispatch.

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    DispatchAction, Request, Response, RpcError, parse_optional_params, read_line, serve_ndjson,
    write_message,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite};

use crate::prompt::resolve_compaction_prompt;
use crate::protocol::{
    CompactionParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, InitializeParams, PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
};
use crate::transcript::{extract_files, format_transcript, sanitize_model_summary, wrap_summary};

#[cfg(test)]
mod tests;

const PLUGIN_NAME: &str = "ox-plugin-compaction";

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
                    match serialize_rpc_value(&plugin_manifest(), "plugin manifest") {
                        Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                        Err(err) => DispatchAction::Reply(Response::err(id, err)),
                    }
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

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, Value::Object(Map::new()))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: Some(PROTOCOL_VERSION),
        supported_protocol_versions: Vec::new(),
        capabilities: PluginCapabilities::default(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: true,
        services: Vec::new(),
    }
}

fn serialize_rpc_value<T: serde::Serialize>(
    value: &T,
    label: &str,
) -> std::result::Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize {label}: {err}")))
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
    let system = resolve_compaction_prompt(
        compact.cwd.as_deref(),
        trusted,
        model,
        compact.prompt_file.as_deref(),
        compact.prompt_override.as_deref(),
        compact.prompt_append.as_deref(),
        is_incremental,
    )?;
    let prompt = format_transcript(
        &compact.messages,
        previous_summary,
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
            profile: None,
            model: None,
            reasoning_effort: None,
            max_tokens,
        },
    )
    .await?;

    let body = sanitize_model_summary(&completed.content);
    if body.is_empty() {
        return serialize_rpc_value(
            &CompactionRpcResult {
                summary: String::new(),
            },
            "compaction result",
        );
    }

    let files = extract_files(&compact.messages, previous_summary);
    let summary = wrap_summary(
        &body,
        &files,
        compact.active_skills.as_deref(),
        compact.subagent_outputs.as_deref(),
    );

    serialize_rpc_value(&CompactionRpcResult { summary }, "compaction result")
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
    let params_val = serialize_rpc_value(&params, "host/complete params")?;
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
