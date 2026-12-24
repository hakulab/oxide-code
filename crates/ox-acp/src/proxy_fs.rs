//! ACP client-proxied filesystem tools (`read`, `write`, `edit`) backed by `fs/read_text_file`
//! and `fs/write_text_file`.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::message::ToolSpec;
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput};
use ox_jsonrpc::RpcError;
use ox_protocol::display::{DisplayBlock, MAX_DIFF_TEXT_BYTES, ToolDisplay, lang_from_path};
use ox_sys::sync::lock_unpoisoned;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

use crate::attach_display;
use crate::capability_router::CapabilityRouter;
use crate::client_rpc::{ClientRpcError, ClientRpcHandle, DEFAULT_CLIENT_RPC_TIMEOUT};

const DEFAULT_MAX_LINES: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const TRUNCATION_NOTICE: &str = "\n[output truncated]";
const ACP_RESOURCE_NOT_FOUND_CODE: i64 = -32002;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentFingerprint {
    hash: u64,
    len: usize,
}

impl ContentFingerprint {
    fn of(text: &str) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        Self {
            hash,
            len: text.len(),
        }
    }
}

/// Per-session read/write stamp tracker and mutation lock for ACP-proxied filesystem tools.
#[derive(Default)]
pub(crate) struct ProxiedFileTracker {
    stamps: Mutex<HashMap<PathBuf, Option<ContentFingerprint>>>,
    mutation_lock: AsyncMutex<()>,
}

impl ProxiedFileTracker {
    /// Creates an empty file tracker.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    async fn lock_mutations(&self) -> AsyncMutexGuard<'_, ()> {
        self.mutation_lock.lock().await
    }

    fn record_full(&self, path: PathBuf, content: &str) {
        lock_unpoisoned(&self.stamps).insert(path, Some(ContentFingerprint::of(content)));
    }

    fn record_partial(&self, path: PathBuf) {
        lock_unpoisoned(&self.stamps).entry(path).or_insert(None);
    }

    fn is_tracked(&self, path: &Path) -> bool {
        lock_unpoisoned(&self.stamps).contains_key(path)
    }

    fn ensure_tracked(&self, path: &Path, display_path: &str) -> Result<(), ToolError> {
        if !self.is_tracked(path) {
            return Err(ToolError::PreconditionFailed(format!(
                "'{display_path}' must be read before modifying it"
            )));
        }
        Ok(())
    }

    fn check_unchanged(
        &self,
        path: &Path,
        current_content: &str,
        display_path: &str,
    ) -> Result<(), ToolError> {
        let guard = lock_unpoisoned(&self.stamps);
        let Some(expected) = guard.get(path) else {
            return Err(ToolError::PreconditionFailed(format!(
                "'{display_path}' must be read before modifying it"
            )));
        };
        if let Some(expected_fp) = expected
            && *expected_fp != ContentFingerprint::of(current_content)
        {
            return Err(ToolError::PreconditionFailed(format!(
                "'{display_path}' changed since it was last read; read it again before modifying"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Proxied `read` tool forwarding file reads to the active ACP client via `fs/read_text_file`,
/// falling back to the underlying workspace tool when no capable client is attached.
pub(crate) struct AcpReadTool {
    router: Arc<CapabilityRouter>,
    tracker: Arc<ProxiedFileTracker>,
}

impl AcpReadTool {
    /// Creates a new proxied `read` tool.
    pub(crate) const fn new(
        router: Arc<CapabilityRouter>,
        tracker: Arc<ProxiedFileTracker>,
    ) -> Self {
        Self { router, tracker }
    }
}

#[async_trait]
impl Tool for AcpReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a file from disk with 1-indexed line numbers.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to read (relative to cwd or absolute)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-indexed starting line number."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of lines to return."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some((_client_id, rpc)) = self.router.rpc_for_read() else {
            return match self.router.fallback_tool("read") {
                Some(fallback) => fallback.execute(ctx, args).await,
                None => Err(ToolError::PreconditionFailed(
                    "no attached client advertises fs.readTextFile capability".to_owned(),
                )),
            };
        };

        let args: ReadArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let resolved = resolve_normalized_path(ctx, &args.path)?;

        if args.offset == Some(0) {
            return Err(ToolError::InvalidArgs(
                "offset must be a 1-indexed line number (>= 1)".to_owned(),
            ));
        }
        if args.limit == Some(0) {
            return Err(ToolError::InvalidArgs("limit must be >= 1".to_owned()));
        }

        let result = read_text_file(&rpc, &resolved, args.offset, args.limit, &ctx.cancel)
            .await
            .map_err(|err| map_fs_rpc_error(&args.path, err))?;

        let content = extract_read_content(&result)?;
        if args.offset.is_none() && args.limit.is_none() {
            self.tracker.record_full(resolved, content);
        } else {
            self.tracker.record_partial(resolved);
        }

        let start_line = args.offset.unwrap_or(1);
        let max_lines = args.limit.unwrap_or(DEFAULT_MAX_LINES);
        let formatted = format_numbered_lines(content, start_line, max_lines);
        Ok(ToolOutput::ok(formatted))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

/// Proxied `write` tool forwarding file writes to the active ACP client via
/// `fs/write_text_file`, falling back to the underlying workspace tool when no capable client is
/// attached.
pub(crate) struct AcpWriteTool {
    router: Arc<CapabilityRouter>,
    tracker: Arc<ProxiedFileTracker>,
}

impl AcpWriteTool {
    /// Creates a new proxied `write` tool.
    pub(crate) const fn new(
        router: Arc<CapabilityRouter>,
        tracker: Arc<ProxiedFileTracker>,
    ) -> Self {
        Self { router, tracker }
    }
}

#[async_trait]
impl Tool for AcpWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".to_owned(),
            description: "Write content to a file, creating parent directories if needed. Overwriting a file requires a prior read or write of its current version.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to write (relative to cwd or absolute)."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full text content to write to the file."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some((client_id, rpc)) = self.router.rpc_for_write() else {
            return match self.router.fallback_tool("write") {
                Some(fallback) => fallback.execute(ctx, args).await,
                None => Err(ToolError::PreconditionFailed(
                    "no attached client advertises fs.writeTextFile capability".to_owned(),
                )),
            };
        };

        let args: WriteArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let resolved = resolve_normalized_path(ctx, &args.path)?;

        let _mutation = self.tracker.lock_mutations().await;
        let can_read = self.router.write_client_can_read(client_id);
        let prior_text = if can_read {
            match read_text_file(&rpc, &resolved, None, None, &ctx.cancel).await {
                Ok(value) => {
                    let prior = extract_read_content(&value)?.to_owned();
                    self.tracker
                        .check_unchanged(&resolved, &prior, &args.path)?;
                    Some(prior)
                }
                Err(ClientRpcError::Rpc(ref rpc))
                    if !self.tracker.is_tracked(&resolved) && is_not_found_rpc_error(rpc) =>
                {
                    None
                }
                Err(err) => return Err(map_fs_rpc_error(&args.path, err)),
            }
        } else {
            None
        };

        write_text_file(&rpc, &resolved, &args.content, &ctx.cancel)
            .await
            .map_err(|err| map_fs_rpc_error(&args.path, err))?;

        self.tracker.record_full(resolved, &args.content);

        let content_len = args.content.len();
        let line_count = args.content.lines().count();
        let verb = if prior_text.is_some() {
            "updated"
        } else {
            "created"
        };
        let line_word = if line_count == 1 { "line" } else { "lines" };
        let display = ToolDisplay::default()
            .with_summary(args.path.clone())
            .with_preview(format!("{verb} {line_count} {line_word} ({content_len} B)"))
            .with_block(build_diff_block(
                &args.path,
                prior_text.as_deref(),
                &args.content,
            ));

        let output = ToolOutput::ok(format!("Wrote {content_len} bytes to {}", args.path));
        Ok(attach_display(output, &display))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    edits: Vec<EditOp>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditOp {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

struct ResolvedSpan {
    start: usize,
    end: usize,
    new_text: String,
}

/// Proxied `edit` tool applying atomic text replacements via `fs/read_text_file` and
/// `fs/write_text_file`, falling back to the underlying workspace tool when no capable client is
/// attached.
pub(crate) struct AcpEditTool {
    router: Arc<CapabilityRouter>,
    tracker: Arc<ProxiedFileTracker>,
}

impl AcpEditTool {
    /// Creates a new proxied `edit` tool.
    pub(crate) const fn new(
        router: Arc<CapabilityRouter>,
        tracker: Arc<ProxiedFileTracker>,
    ) -> Self {
        Self { router, tracker }
    }
}

#[async_trait]
impl Tool for AcpEditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".to_owned(),
            description: "Replace text in a file with an atomic batch of non-overlapping edits matched against the original file. Editing requires a prior read or write of the current version.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to edit (relative to cwd or absolute)."
                    },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {
                                    "type": "string",
                                    "description": "Substring to find and replace."
                                },
                                "new_text": {
                                    "type": "string",
                                    "description": "Replacement text."
                                },
                                "replace_all": {
                                    "type": "boolean",
                                    "description": "When true, replace every non-overlapping occurrence of old_text. Defaults to false, which requires a unique match."
                                }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        },
                        "description": "Non-empty atomic batch of non-overlapping edits matched against the original file."
                    }
                },
                "required": ["path", "edits"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some((_client_id, rpc)) = self.router.rpc_for_read_write() else {
            return match self.router.fallback_tool("edit") {
                Some(fallback) => fallback.execute(ctx, args).await,
                None => Err(ToolError::PreconditionFailed(
                    "no attached client advertises fs.readTextFile and fs.writeTextFile capabilities"
                        .to_owned(),
                )),
            };
        };

        let args: EditArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let resolved = resolve_normalized_path(ctx, &args.path)?;
        validate_edits(&args.edits)?;

        let _mutation = self.tracker.lock_mutations().await;
        self.tracker.ensure_tracked(&resolved, &args.path)?;

        let read_value = read_text_file(&rpc, &resolved, None, None, &ctx.cancel)
            .await
            .map_err(|err| map_fs_rpc_error(&args.path, err))?;

        let raw_content = extract_read_content(&read_value)?.to_owned();
        self.tracker
            .check_unchanged(&resolved, &raw_content, &args.path)?;

        let updated = apply_atomic_edits(&raw_content, &args.edits, &args.path)?;

        write_text_file(&rpc, &resolved, &updated, &ctx.cancel)
            .await
            .map_err(|err| map_fs_rpc_error(&args.path, err))?;

        self.tracker.record_full(resolved, &updated);

        let count = args.edits.len();
        let display = ToolDisplay::default()
            .with_summary(args.path.clone())
            .with_preview(format!("applied {count} edit(s)"))
            .with_block(build_diff_block(&args.path, Some(&raw_content), &updated));

        let output = ToolOutput::ok(format!("Applied {count} edit(s) in {}", args.path));
        Ok(attach_display(output, &display))
    }
}

async fn read_text_file(
    rpc: &ClientRpcHandle,
    resolved: &Path,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ClientRpcError> {
    let mut params = json!({
        "sessionId": rpc.session_id(),
        "path": resolved.display().to_string(),
    });
    if let Some(offset) = offset {
        params["line"] = json!(offset);
    }
    if let Some(limit) = limit {
        params["limit"] = json!(limit);
    }
    rpc.call(
        "fs/read_text_file",
        params,
        cancel,
        Some(DEFAULT_CLIENT_RPC_TIMEOUT),
    )
    .await
}

async fn write_text_file(
    rpc: &ClientRpcHandle,
    resolved: &Path,
    content: &str,
    cancel: &CancellationToken,
) -> Result<(), ClientRpcError> {
    let params = json!({
        "sessionId": rpc.session_id(),
        "path": resolved.display().to_string(),
        "content": content,
    });
    _ = rpc
        .call(
            "fs/write_text_file",
            params,
            cancel,
            Some(DEFAULT_CLIENT_RPC_TIMEOUT),
        )
        .await?;
    Ok(())
}

fn is_not_found_rpc_error(err: &RpcError) -> bool {
    if err.code == ACP_RESOURCE_NOT_FOUND_CODE {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("not found")
        || lower.contains("no such file")
        || lower.contains("does not exist")
}

fn resolve_normalized_path(ctx: &ToolContext, raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArgs("path must not be empty".to_owned()));
    }
    let joined = ctx.resolve_path(trimmed);
    Ok(normalize_lexical_path(&joined))
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normalized.push(component.as_os_str()),
            },
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn extract_read_content(value: &Value) -> Result<&str, ToolError> {
    value.get("content").and_then(Value::as_str).ok_or_else(|| {
        ToolError::PreconditionFailed(
            "client fs/read_text_file response missing string `content`".to_owned(),
        )
    })
}

fn format_numbered_lines(content: &str, start_line: usize, max_lines: usize) -> String {
    if content.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let mut truncated = false;

    for (idx, line) in content.lines().enumerate() {
        if idx >= max_lines {
            truncated = true;
            break;
        }
        let line_no = start_line + idx;
        let formatted = format!("{line_no:>6}\t{line}\n");
        if out.len() + formatted.len() > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        out.push_str(&formatted);
    }

    if truncated {
        out.push_str(TRUNCATION_NOTICE);
    }
    out
}

fn validate_edits(edits: &[EditOp]) -> Result<(), ToolError> {
    if edits.is_empty() {
        return Err(ToolError::InvalidArgs("edits must not be empty".to_owned()));
    }
    for (idx, op) in edits.iter().enumerate() {
        if op.old_text.is_empty() {
            return Err(ToolError::InvalidArgs(format!(
                "edits[{idx}].old_text must not be empty"
            )));
        }
        if op.old_text == op.new_text {
            return Err(ToolError::InvalidArgs(format!(
                "edits[{idx}].new_text must differ from old_text"
            )));
        }
    }
    Ok(())
}

fn apply_atomic_edits(
    raw_content: &str,
    edits: &[EditOp],
    display_path: &str,
) -> Result<String, ToolError> {
    let (has_bom, body) = match raw_content.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, raw_content),
    };
    let eol = detect_line_ending(body);
    let lf_body = body.replace("\r\n", "\n");

    let mut spans = Vec::with_capacity(edits.len());
    for (idx, op) in edits.iter().enumerate() {
        spans.extend(match_edit_op(&lf_body, op, display_path, idx)?);
    }

    spans.sort_unstable_by_key(|span| (span.start, span.end));
    for pair in spans.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(ToolError::PreconditionFailed(format!(
                "edits overlap in '{display_path}'"
            )));
        }
    }

    let mut updated_lf = lf_body;
    for span in spans.iter().rev() {
        updated_lf.replace_range(span.start..span.end, &span.new_text);
    }

    let mut updated = if eol == "\r\n" {
        updated_lf.replace('\n', "\r\n")
    } else {
        updated_lf
    };
    if has_bom {
        updated.insert(0, '\u{FEFF}');
    }
    Ok(updated)
}

fn detect_line_ending(body: &str) -> &'static str {
    match body.find('\n') {
        Some(idx) if idx > 0 && body.as_bytes()[idx - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

fn match_edit_op(
    lf_body: &str,
    op: &EditOp,
    display_path: &str,
    idx: usize,
) -> Result<Vec<ResolvedSpan>, ToolError> {
    let lf_old = op.old_text.replace("\r\n", "\n");
    let matches: Vec<(usize, usize)> = lf_body
        .match_indices(&lf_old)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect();

    let count = matches.len();
    let label = format!("edits[{idx}].old_text");

    if count == 0 {
        return Err(ToolError::PreconditionFailed(format!(
            "{label} not found in '{display_path}'"
        )));
    }
    if !op.replace_all {
        if count > 1 {
            return Err(ToolError::PreconditionFailed(format!(
                "{label} matched {count} times in '{display_path}'. Provide more context or set replace_all to true"
            )));
        }
        if lf_body.rfind(&lf_old) != Some(matches[0].0) {
            return Err(ToolError::PreconditionFailed(format!(
                "{label} matched multiple overlapping occurrences in '{display_path}'. Provide more context or set replace_all to true"
            )));
        }
    }

    let lf_new = op.new_text.replace("\r\n", "\n");
    Ok(matches
        .into_iter()
        .map(|(start, end)| ResolvedSpan {
            start,
            end,
            new_text: lf_new.clone(),
        })
        .collect())
}

fn build_diff_block(path: &str, old_text: Option<&str>, new_text: &str) -> DisplayBlock {
    let start_line = first_differing_line(old_text.unwrap_or_default(), new_text);
    let total_bytes = old_text.map_or(0, str::len).saturating_add(new_text.len());
    let (stored_old, stored_new) = if total_bytes > MAX_DIFF_TEXT_BYTES {
        (None, None)
    } else {
        (old_text.map(str::to_owned), Some(new_text.to_owned()))
    };

    DisplayBlock::Diff {
        path: Some(path.to_owned()),
        lang: lang_from_path(path),
        start_line,
        additions: None,
        deletions: None,
        old_text: stored_old,
        new_text: stored_new,
        content: String::new(),
        truncated: false,
        omitted_lines: None,
    }
}

fn first_differing_line(old_text: &str, new_text: &str) -> Option<usize> {
    let mut old_lines = old_text.lines();
    let mut new_lines = new_text.lines();
    let mut line_no = 1usize;
    loop {
        match (old_lines.next(), new_lines.next()) {
            (Some(a), Some(b)) if a == b => line_no += 1,
            (None, None) => return None,
            _ => return Some(line_no),
        }
    }
}

fn map_fs_rpc_error(display_path: &str, err: ClientRpcError) -> ToolError {
    match err {
        ClientRpcError::Rpc(rpc) => {
            ToolError::PreconditionFailed(format!("'{display_path}': {}", rpc.message))
        }
        ClientRpcError::Timeout(dur) => ToolError::Timeout(dur.as_secs().max(1)),
        ClientRpcError::Cancelled | ClientRpcError::Closed => {
            ToolError::PreconditionFailed(format!("'{display_path}': {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use ox_core::tools::{Tool as _, ToolContext, ToolError};
    use ox_jsonrpc::{Response as RpcResponse, RpcError};
    use serde_json::{Value, json};

    use super::{
        AcpEditTool, AcpReadTool, AcpWriteTool, EditOp, ProxiedFileTracker, apply_atomic_edits,
        normalize_lexical_path, validate_edits,
    };
    use crate::capability_router::CapabilityRouter;
    use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
    use crate::server::protocol::{AcpClientCapabilities, ClientFsCapabilities};
    use crate::writer::OutboundWriter;

    fn test_fs_router(
        rpc: ClientRpcHandle,
        can_read: bool,
        can_write: bool,
    ) -> Arc<CapabilityRouter> {
        let router = Arc::new(CapabilityRouter::new("session-fs".to_owned(), true));
        router.attach_client(
            1,
            AcpClientCapabilities {
                fs: ClientFsCapabilities {
                    read_text_file: can_read,
                    write_text_file: can_write,
                },
                ..AcpClientCapabilities::default()
            },
            rpc,
        );
        router
    }

    #[test]
    fn normalize_lexical_path_handles_root_clamping_and_relative_parents() {
        let cases = [
            ("/../etc/hosts", "/etc/hosts"),
            ("/a/b/../c/./d", "/a/c/d"),
            ("../../a.txt", "../../a.txt"),
            ("./x/../y/z.rs", "y/z.rs"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                normalize_lexical_path(Path::new(input)),
                PathBuf::from(expected),
                "input: {input}"
            );
        }
    }

    #[test]
    fn validate_and_apply_atomic_edits_cover_edge_cases() {
        assert!(matches!(
            validate_edits(&[]),
            Err(ToolError::InvalidArgs(_))
        ));
        assert!(matches!(
            validate_edits(&[EditOp {
                old_text: String::new(),
                new_text: "x".to_owned(),
                replace_all: false,
            }]),
            Err(ToolError::InvalidArgs(_))
        ));
        assert!(matches!(
            validate_edits(&[EditOp {
                old_text: "same".to_owned(),
                new_text: "same".to_owned(),
                replace_all: false,
            }]),
            Err(ToolError::InvalidArgs(_))
        ));

        let multi = apply_atomic_edits(
            "alpha\nbeta\ngamma\n",
            &[
                EditOp {
                    old_text: "alpha".to_owned(),
                    new_text: "ALPHA".to_owned(),
                    replace_all: false,
                },
                EditOp {
                    old_text: "gamma".to_owned(),
                    new_text: "GAMMA".to_owned(),
                    replace_all: false,
                },
            ],
            "f.txt",
        )
        .expect("multi edit");
        assert_eq!(multi, "ALPHA\nbeta\nGAMMA\n");

        let replaced_all = apply_atomic_edits(
            "foo bar foo",
            &[EditOp {
                old_text: "foo".to_owned(),
                new_text: "baz".to_owned(),
                replace_all: true,
            }],
            "f.txt",
        )
        .expect("replace_all");
        assert_eq!(replaced_all, "baz bar baz");

        let overlap = apply_atomic_edits(
            "alpha beta gamma",
            &[
                EditOp {
                    old_text: "alpha beta".to_owned(),
                    new_text: "X".to_owned(),
                    replace_all: false,
                },
                EditOp {
                    old_text: "beta gamma".to_owned(),
                    new_text: "Y".to_owned(),
                    replace_all: false,
                },
            ],
            "f.txt",
        );
        assert!(matches!(overlap, Err(ToolError::PreconditionFailed(_))));

        let ambiguous = apply_atomic_edits(
            "dup dup",
            &[EditOp {
                old_text: "dup".to_owned(),
                new_text: "x".to_owned(),
                replace_all: false,
            }],
            "f.txt",
        );
        assert!(matches!(ambiguous, Err(ToolError::PreconditionFailed(_))));

        let overlapping_single = apply_atomic_edits(
            "aaa",
            &[EditOp {
                old_text: "aa".to_owned(),
                new_text: "b".to_owned(),
                replace_all: false,
            }],
            "f.txt",
        );
        assert!(matches!(
            overlapping_single,
            Err(ToolError::PreconditionFailed(_))
        ));
    }

    #[tokio::test]
    async fn acp_read_write_edit_enforce_tracking_and_preserve_bom_crlf() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-fs".to_owned(), writer, Arc::clone(&registry));
        let tracker = Arc::new(ProxiedFileTracker::new());

        let router = test_fs_router(rpc, true, true);
        let read_tool = AcpReadTool::new(Arc::clone(&router), Arc::clone(&tracker));
        let write_tool = AcpWriteTool::new(Arc::clone(&router), Arc::clone(&tracker));
        let edit_tool = AcpEditTool::new(router, Arc::clone(&tracker));
        let ctx = ToolContext::new("/workspace");

        // Editing before reading fails immediately without an RPC.
        let pre_err = edit_tool
            .execute(
                &ctx,
                json!({
                    "path": "a.txt",
                    "edits": [{ "old_text": "hello", "new_text": "world" }]
                }),
            )
            .await
            .expect_err("edit before read must fail");
        assert!(matches!(pre_err, ToolError::PreconditionFailed(_)));

        // Read a BOM + CRLF file.
        let read_task = tokio::spawn({
            let ctx = ctx.clone();
            async move { read_tool.execute(&ctx, json!({ "path": "a.txt" })).await }
        });
        let req = serde_json::from_str::<Value>(&out_rx.recv().await.expect("req")).expect("json");
        assert_eq!(req["method"], "fs/read_text_file");
        assert_eq!(req["params"]["path"], "/workspace/a.txt");
        assert!(registry.resolve(RpcResponse::ok(
            req["id"].clone(),
            json!({ "content": "\u{FEFF}hello\r\nworld\r\n" }),
        )));
        let read_out = read_task.await.expect("join").expect("read ok");
        assert!(read_out.content.contains("1\t\u{FEFF}hello"));
        assert!(read_out.content.contains("2\tworld"));

        // Edit the tracked file, verifying BOM and CRLF are preserved and diff display is attached.
        let edit_task = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                edit_tool
                    .execute(
                        &ctx,
                        json!({
                            "path": "a.txt",
                            "edits": [{ "old_text": "world", "new_text": "oxide" }]
                        }),
                    )
                    .await
            }
        });
        let r1 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("r1")).expect("json");
        assert_eq!(r1["method"], "fs/read_text_file");
        assert!(registry.resolve(RpcResponse::ok(
            r1["id"].clone(),
            json!({ "content": "\u{FEFF}hello\r\nworld\r\n" }),
        )));
        let w1 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("w1")).expect("json");
        assert_eq!(w1["method"], "fs/write_text_file");
        assert_eq!(w1["params"]["content"], "\u{FEFF}hello\r\noxide\r\n");
        assert!(registry.resolve(RpcResponse::ok(w1["id"].clone(), json!({}))));
        let edit_out = edit_task.await.expect("join").expect("edit ok");
        assert!(edit_out.display.is_some());

        // Write a brand-new file (client returns not-found on prior read).
        let write_task = tokio::spawn(async move {
            write_tool
                .execute(&ctx, json!({ "path": "new.txt", "content": "fresh\n" }))
                .await
        });
        let r2 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("r2")).expect("json");
        assert_eq!(r2["method"], "fs/read_text_file");
        assert!(registry.resolve(RpcResponse::err(
            r2["id"].clone(),
            RpcError::invalid_params("file not found"),
        )));
        let w2 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("w2")).expect("json");
        assert_eq!(w2["method"], "fs/write_text_file");
        assert_eq!(w2["params"]["path"], "/workspace/new.txt");
        assert_eq!(w2["params"]["content"], "fresh\n");
        assert!(registry.resolve(RpcResponse::ok(w2["id"].clone(), json!({}))));
        let write_out = write_task.await.expect("join").expect("write ok");
        assert!(write_out.content.contains("Wrote 6 bytes to new.txt"));
        assert!(write_out.display.is_some());
    }

    #[tokio::test]
    async fn acp_write_enforces_stale_drift_read_errors_and_can_read_false() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-fs".to_owned(), writer, Arc::clone(&registry));
        let tracker = Arc::new(ProxiedFileTracker::new());

        let router_rw = test_fs_router(rpc.clone(), true, true);
        let router_wo = test_fs_router(rpc, false, true);
        let read_tool = AcpReadTool::new(Arc::clone(&router_rw), Arc::clone(&tracker));
        let write_with_read = AcpWriteTool::new(Arc::clone(&router_rw), Arc::clone(&tracker));
        let write_only = AcpWriteTool::new(router_wo, Arc::clone(&tracker));
        let ctx = ToolContext::new("/workspace");

        // Non-not-found read error (permission denied) must propagate instead of overwriting.
        let perm_task = tokio::spawn({
            let ctx = ctx.clone();
            let write_with_read = AcpWriteTool::new(Arc::clone(&router_rw), Arc::clone(&tracker));
            async move {
                write_with_read
                    .execute(&ctx, json!({ "path": "secret.txt", "content": "x" }))
                    .await
            }
        });
        let perm_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("perm req")).expect("json");
        assert!(registry.resolve(RpcResponse::err(
            perm_req["id"].clone(),
            RpcError::internal_error("permission denied"),
        )));
        let perm_err = perm_task
            .await
            .expect("join")
            .expect_err("permission denied must propagate");
        assert!(
            matches!(perm_err, ToolError::PreconditionFailed(msg) if msg.contains("permission denied"))
        );

        // Full read followed by external modification triggers drift rejection on overwrite.
        let read_task = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                read_tool
                    .execute(&ctx, json!({ "path": "drift.txt" }))
                    .await
            }
        });
        let r1 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("r1")).expect("json");
        assert!(registry.resolve(RpcResponse::ok(
            r1["id"].clone(),
            json!({ "content": "v1\n" }),
        )));
        _ = read_task.await.expect("join").expect("read ok");

        let drift_task = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                write_with_read
                    .execute(&ctx, json!({ "path": "drift.txt", "content": "v3\n" }))
                    .await
            }
        });
        let r2 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("r2")).expect("json");
        assert!(registry.resolve(RpcResponse::ok(
            r2["id"].clone(),
            json!({ "content": "v2-external\n" }),
        )));
        let drift_err = drift_task
            .await
            .expect("join")
            .expect_err("stale drift must fail");
        assert!(
            matches!(drift_err, ToolError::PreconditionFailed(msg) if msg.contains("changed since it was last read"))
        );

        // Partial read records a tracked entry without clobbering an existing full hash.
        tracker.record_partial(PathBuf::from("/workspace/drift.txt"));
        assert!(
            tracker
                .check_unchanged(Path::new("/workspace/drift.txt"), "v1\n", "drift.txt")
                .is_ok()
        );
        assert!(
            tracker
                .check_unchanged(Path::new("/workspace/drift.txt"), "v2\n", "drift.txt")
                .is_err()
        );

        // When can_read == false, write skips fs/read_text_file and writes directly.
        let direct_task = tokio::spawn(async move {
            write_only
                .execute(&ctx, json!({ "path": "direct.txt", "content": "ok\n" }))
                .await
        });
        let w_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("w_req")).expect("json");
        assert_eq!(w_req["method"], "fs/write_text_file");
        assert!(registry.resolve(RpcResponse::ok(w_req["id"].clone(), json!({}))));
        let direct_out = direct_task.await.expect("join").expect("direct write ok");
        assert!(direct_out.content.contains("Wrote 3 bytes to direct.txt"));
    }
}
