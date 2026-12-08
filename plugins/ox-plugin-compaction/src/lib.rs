//! Out-of-process conversation compaction plugin for `oxide-code`.
//!
//! Handles `compaction/compact` over NDJSON-RPC 2.0 by building the compaction system prompt and
//! transcript, delegating summarization back to the host via `host/complete`, and returning
//! `{ "summary": ... }`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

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
const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";
const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";
const MODIFIED_FILES_TAG: &str = "modified-files";
const READ_FILES_TAG: &str = "read-files";
const MAX_COMPACTION_TOOL_OUTPUTS_CHARS: usize = 64_000;
const TRUNCATION_MARKER: &str = "\n[truncated]";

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
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    prompt_file: Option<PathBuf>,
    #[serde(default)]
    prompt_override: Option<String>,
    #[serde(default)]
    active_skills: Option<String>,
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
    let system = resolve_compaction_prompt(
        compact.cwd.as_deref(),
        compact.model.as_deref(),
        compact.prompt_file.as_deref(),
        compact.prompt_override.as_deref(),
        is_incremental,
    )?;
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

    let trimmed = completed.content.trim();
    if trimmed.is_empty() {
        return Ok(json!({ "summary": "" }));
    }

    let files = extract_files(&compact.messages, compact.previous_summary.as_deref());
    let summary = wrap_summary(trimmed, &files, compact.active_skills.as_deref());

    Ok(json!({ "summary": summary }))
}

fn resolve_compaction_prompt(
    cwd: Option<&Path>,
    model: Option<&str>,
    prompt_file: Option<&Path>,
    prompt_override: Option<&str>,
    is_incremental: bool,
) -> std::result::Result<String, RpcError> {
    let default_prompt = default_compaction_prompt(is_incremental);
    let cwd_str = cwd.map(|path| path.to_string_lossy());
    let mut vars = vec![("default", default_prompt.as_str())];
    if let Some(cwd_str) = cwd_str.as_deref() {
        vars.push(("cwd", cwd_str));
    }
    if let Some(model) = model {
        vars.push(("model", model));
    }

    if let Some(cwd) = cwd {
        let project_prompt = cwd.join(".ox/prompts/compact.md");
        if project_prompt.is_file() {
            let template = std::fs::read_to_string(&project_prompt).map_err(|err| {
                RpcError::internal_error(format!(
                    "failed to read compaction prompt file {}: {err}",
                    project_prompt.display()
                ))
            })?;
            return Ok(render_template(&template, &vars));
        }
    }

    if let Some(prompt_file) = prompt_file {
        let resolved = if prompt_file.is_absolute() {
            prompt_file.to_path_buf()
        } else if let Some(cwd) = cwd {
            cwd.join(prompt_file)
        } else {
            prompt_file.to_path_buf()
        };
        let template = std::fs::read_to_string(&resolved).map_err(|err| {
            RpcError::internal_error(format!(
                "failed to read compaction prompt file {}: {err}",
                resolved.display()
            ))
        })?;
        return Ok(render_template(&template, &vars));
    }

    if let Some(prompt) = prompt_override.filter(|s| !s.trim().is_empty()) {
        return Ok(render_template(prompt, &vars));
    }

    Ok(default_prompt)
}

fn render_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut i = 0;

    while i < template.len() {
        let rest = &template[i..];

        if let Some(after_escape) = rest.strip_prefix(r"\{{")
            && let Some((_, consumed)) = parse_placeholder(after_escape)
        {
            out.push_str(&rest[1..3 + consumed]);
            i += 3 + consumed;
            continue;
        }

        if let Some(after_open) = rest.strip_prefix("{{")
            && let Some((name, consumed)) = parse_placeholder(after_open)
        {
            if let Some((_, value)) = vars.iter().find(|(key, _)| *key == name) {
                out.push_str(value);
            } else {
                out.push_str(&rest[..2 + consumed]);
            }
            i += 2 + consumed;
            continue;
        }

        let ch = rest
            .chars()
            .next()
            .expect("i is strictly less than template.len()");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_placeholder(rest: &str) -> Option<(&str, usize)> {
    let close = rest.find("}}")?;
    let inner = &rest[..close];
    let name = inner.trim_matches(' ');
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    Some((name, close + 2))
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
    let tool_result_lengths: Vec<usize> = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            WireContentBlock::ToolResult { content, .. } => Some(content.chars().count()),
            _ => None,
        })
        .collect();
    let tool_result_budgets =
        allocate_fair_budgets(&tool_result_lengths, MAX_COMPACTION_TOOL_OUTPUTS_CHARS);
    let mut tool_result_idx = 0usize;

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
                    let budget = tool_result_budgets[tool_result_idx];
                    tool_result_idx += 1;
                    let rendered = truncate_chars_with_marker(content, budget, TRUNCATION_MARKER);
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

fn allocate_fair_budgets(lengths: &[usize], total_budget: usize) -> Vec<usize> {
    if lengths.is_empty() {
        return Vec::new();
    }

    let mut allocations = vec![0usize; lengths.len()];
    let mut remaining: Vec<usize> = (0..lengths.len()).collect();
    let mut budget = total_budget;

    while !remaining.is_empty() && budget > 0 {
        let fair_share = budget / remaining.len();
        let mut next_remaining = Vec::with_capacity(remaining.len());
        let mut settled_any = false;

        for &idx in &remaining {
            if lengths[idx] <= fair_share {
                allocations[idx] = lengths[idx];
                budget -= lengths[idx];
                settled_any = true;
            } else {
                next_remaining.push(idx);
            }
        }

        if !settled_any {
            let remainder = budget % remaining.len();
            for (pos, &idx) in remaining.iter().enumerate() {
                allocations[idx] = fair_share + usize::from(pos < remainder);
            }
            break;
        }

        remaining = next_remaining;
    }

    allocations
}

fn truncate_chars_with_marker(text: &str, max_chars: usize, marker: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }

    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars {
        return marker.chars().take(max_chars).collect();
    }

    let keep = max_chars - marker_chars;
    let byte_end = text
        .char_indices()
        .nth(keep)
        .map_or(text.len(), |(idx, _)| idx);

    let mut out = String::with_capacity(byte_end + marker.len());
    out.push_str(&text[..byte_end]);
    out.push_str(marker);
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ExtractedFiles {
    modified: BTreeSet<String>,
    read: BTreeSet<String>,
}

fn extract_files(messages: &[WireMessage], prior_summary: Option<&str>) -> ExtractedFiles {
    let mut files = ExtractedFiles::default();

    if let Some(prior) = prior_summary {
        if let Some(section) = extract_xml_block(prior, MODIFIED_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.modified.insert(line.to_owned());
            }
        }
        if let Some(section) = extract_xml_block(prior, READ_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.read.insert(line.to_owned());
            }
        }
    }

    for msg in messages {
        for block in &msg.content {
            let WireContentBlock::ToolCall { name, arguments } = block else {
                continue;
            };
            let Some(path) = extract_path_arg(arguments) else {
                continue;
            };
            match name.as_str() {
                "write" | "edit" | "multi_edit" | "patch" | "apply_patch" => {
                    files.modified.insert(path.to_owned());
                }

                "read" | "view" | "read_file" => {
                    files.read.insert(path.to_owned());
                }

                _ => {}
            }
        }
    }

    for path in &files.modified {
        files.read.remove(path);
    }

    files
}

fn extract_path_arg(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn wrap_summary(body: &str, files: &ExtractedFiles, active_skills: Option<&str>) -> String {
    let mut sections = vec![body.to_owned()];

    if !files.modified.is_empty() {
        let list = files
            .modified
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format_xml_block(MODIFIED_FILES_TAG, &list));
    }

    if !files.read.is_empty() {
        let list = files.read.iter().cloned().collect::<Vec<_>>().join("\n");
        sections.push(format_xml_block(READ_FILES_TAG, &list));
    }

    if let Some(skills) = active_skills
        .map(str::trim)
        .filter(|skills| !skills.is_empty())
    {
        sections.push(skills.to_owned());
    }

    let joined = sections.join("\n\n");
    formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {joined}
        {SUMMARY_CLOSE_TAG}"
    }
}

fn format_xml_block(tag: &str, body: &str) -> String {
    formatdoc! {"
        <{tag}>
        {body}
        </{tag}>"
    }
}

fn extract_xml_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    extract_tag_inner(text, &open, &close)
}

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(text[start..end].trim())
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
    use std::collections::BTreeSet;

    use indoc::{formatdoc, indoc};
    use ox_core::message::{ContentBlock, Message, Role};
    use ox_core::plugin::{
        CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
        HostCompleteResult, PluginManifest,
    };
    use ox_jsonrpc::{Request, Response, RpcError, read_line, write_message};
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::io::{BufReader, duplex};

    use super::{
        ExtractedFiles, HostCompleteParams as WireHostCompleteParams,
        MAX_COMPACTION_TOOL_OUTPUTS_CHARS, SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG, WireContentBlock,
        WireMessage, WireRole, default_compaction_prompt, extract_files, format_transcript,
        render_template, request_host_complete, resolve_compaction_prompt, serve, wrap_summary,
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
        let (mut client_tx, mut client_rx, server) =
            spawn_initialized_plugin(case.max_tokens).await;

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
    fn resolve_compaction_prompt_follows_precedence_and_errors_on_missing_file() {
        let dir = tempdir().expect("create tempdir");
        let custom_file = dir.path().join("custom.md");
        std::fs::write(&custom_file, "from prompt_file").expect("write custom prompt file");

        assert_eq!(
            resolve_compaction_prompt(Some(dir.path()), None, None, None, false)
                .expect("default initial prompt"),
            default_compaction_prompt(false)
        );
        assert_eq!(
            resolve_compaction_prompt(Some(dir.path()), None, None, None, true)
                .expect("default incremental prompt"),
            default_compaction_prompt(true)
        );

        assert_eq!(
            resolve_compaction_prompt(Some(dir.path()), None, None, Some("inline prompt"), false)
                .expect("inline prompt override"),
            "inline prompt"
        );
        assert_eq!(
            resolve_compaction_prompt(Some(dir.path()), None, None, Some("   \n\t "), false)
                .expect("blank override falls back to default"),
            default_compaction_prompt(false)
        );

        assert_eq!(
            resolve_compaction_prompt(
                Some(dir.path()),
                None,
                Some(&custom_file),
                Some("inline prompt"),
                false,
            )
            .expect("prompt_file takes precedence over inline override"),
            "from prompt_file"
        );

        let project_prompt = dir.path().join(".ox/prompts/compact.md");
        std::fs::create_dir_all(project_prompt.parent().expect("project prompt parent"))
            .expect("create .ox/prompts");
        std::fs::write(&project_prompt, "from project").expect("write project prompt");
        assert_eq!(
            resolve_compaction_prompt(
                Some(dir.path()),
                None,
                Some(&custom_file),
                Some("inline prompt"),
                false,
            )
            .expect("project prompt takes highest precedence"),
            "from project"
        );

        let missing_dir = tempdir().expect("create tempdir for missing file");
        let err = resolve_compaction_prompt(
            Some(missing_dir.path()),
            None,
            Some(std::path::Path::new("missing.md")),
            None,
            false,
        )
        .expect_err("missing prompt_file should return RPC internal error");
        assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR);
        assert!(err.message.contains("missing.md"));
    }

    #[test]
    fn resolve_compaction_prompt_renders_placeholders_and_escapes() {
        let dir = tempdir().expect("create tempdir");
        let template = indoc! {r"
            {{default}}

            CWD={{cwd}} MODEL={{model}} ESC=\{{cwd}} UNKNOWN={{unknown}}"
        };

        let rendered = resolve_compaction_prompt(
            Some(dir.path()),
            Some("gpt-test"),
            None,
            Some(template),
            false,
        )
        .expect("render template");
        assert!(rendered.contains("compacting an ongoing coding agent conversation"));
        assert!(rendered.contains(&format!("CWD={}", dir.path().display())));
        assert!(rendered.contains("MODEL=gpt-test"));
        assert!(rendered.contains("ESC={{cwd}}"));
        assert!(rendered.contains("UNKNOWN={{unknown}}"));

        let nonrec = render_template(
            "{{default}}",
            &[("default", "keep {{cwd}} literal"), ("cwd", "/repo")],
        );
        assert_eq!(nonrec, "keep {{cwd}} literal");
    }

    #[test]
    fn format_transcript_renders_all_content_block_variants_and_fairly_budgets_tool_outputs() {
        let small_output = "small tool output";
        let oversized = "x".repeat(MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 1_000);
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
                        content: small_output.to_owned(),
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
        assert!(rendered.contains(&format!("ToolResult(c1, ok): {small_output}")));
        assert!(rendered.contains("ToolResult(c2, error): "));
        assert!(rendered.contains("\n[truncated]\n"));
        assert!(rendered.contains("[Attachment: shot.png (image/png)]"));
        assert!(rendered.contains("[Attachment: unnamed (application/pdf)]"));
        assert!(rendered.chars().count() < MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 512);
    }

    #[test]
    fn extract_files_tracks_modified_read_and_prior_summary() {
        let prior = indoc! {"
            ## Goal
            Ship compaction.

            <modified-files>
            src/old_mod.rs
            </modified-files>

            <read-files>
            src/old_read.rs
            src/promoted.rs
            </read-files>
        "};
        let messages = vec![WireMessage {
            role: WireRole::Assistant,
            content: vec![
                WireContentBlock::ToolCall {
                    name: "read".to_owned(),
                    arguments: json!({ "path": "src/fresh_read.rs" }),
                },
                WireContentBlock::ToolCall {
                    name: "edit".to_owned(),
                    arguments: json!({ "file_path": "src/promoted.rs" }),
                },
                WireContentBlock::ToolCall {
                    name: "bash".to_owned(),
                    arguments: json!({ "path": "ignored.rs" }),
                },
            ],
        }];

        let files = extract_files(&messages, Some(prior));
        assert_eq!(
            files.modified,
            BTreeSet::from(["src/old_mod.rs".into(), "src/promoted.rs".into()])
        );
        assert_eq!(
            files.read,
            BTreeSet::from(["src/fresh_read.rs".into(), "src/old_read.rs".into()])
        );
    }

    #[test]
    fn wrap_summary_formats_body_files_and_active_skills() {
        let files = ExtractedFiles {
            modified: BTreeSet::from(["src/lib.rs".into()]),
            read: BTreeSet::from(["Cargo.toml".into()]),
        };
        let skills = indoc! {r#"
            <active-skills>
            <skill name="rust">
            Keep it clean.
            </skill>
            </active-skills>"#
        };

        let wrapped = wrap_summary("## Goal\nShip it.", &files, Some(skills));
        assert_eq!(
            wrapped,
            formatdoc! {r#"
                {SUMMARY_OPEN_TAG}
                ## Goal
                Ship it.

                <modified-files>
                src/lib.rs
                </modified-files>

                <read-files>
                Cargo.toml
                </read-files>

                <active-skills>
                <skill name="rust">
                Keep it clean.
                </skill>
                </active-skills>
                {SUMMARY_CLOSE_TAG}"#
            }
        );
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
