//! Shared ACP `_session/*`, `session/fork`, and `session/close` wire constants, DTOs, context
//! metadata types, and pure ACP prompt content-block encoding helpers.
//!
//! These types live outside [`crate::plugin`] so the frozen v1 plugin wire schema
//! (`wire-schema.json`) remains unchanged while `ox-core`, `ox-acp`, and `ox-daemon` (`client`
//! feature) share a single source of truth.

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::plugin::{PluginCommandOutputMode, SessionContextSnapshot};

/// Standard ACP JSON-RPC method forking a persisted session (extended with optional `readOnly`
/// and `untrusted`).
pub const SESSION_FORK_METHOD: &str = "session/fork";

/// Standard ACP JSON-RPC method closing a live session (extended with optional `ifLastClient`).
pub const SESSION_CLOSE_METHOD: &str = "session/close";

/// Private ACP JSON-RPC method rewinding a live session to a previous active user turn.
pub const SESSION_REWIND_METHOD: &str = "_session/rewind";

/// Private ACP JSON-RPC method triggering manual compaction on a live session.
pub const SESSION_COMPACT_METHOD: &str = "_session/compact";

/// Private ACP JSON-RPC method running an ephemeral read-only fork (`/btw`) on a live session.
pub const SESSION_BTW_METHOD: &str = "_session/btw";

/// Private ACP JSON-RPC method enqueuing a steering prompt into a live session.
pub const SESSION_STEERING_METHOD: &str = "_session/steering";

/// Private ACP JSON-RPC method or notification detaching an active foreground tool call.
pub const SESSION_DETACH_TASK_METHOD: &str = "_session/detach_task";

/// Private ACP JSON-RPC method querying static context metadata.
pub const SESSION_CONTEXT_METADATA_METHOD: &str = "_session/context_metadata";

/// Private ACP JSON-RPC method appending a user context message (such as `!cmd` shell output) to
/// an idle live session without starting a turn.
pub const SESSION_INJECT_CONTEXT_METHOD: &str = "_session/inject_context";

/// Private ACP JSON-RPC method invoking a plugin slash command with optional TUI render context.
pub const SESSION_INVOKE_PLUGIN_COMMAND_METHOD: &str = "_session/invoke_plugin_command";

/// Per-source estimated token breakdown of a rendered system prompt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTokenBreakdown {
    /// Estimated tokens from instructions (`AGENTS.md`, base prompt, and other sections).
    pub instructions_tokens: u64,
    /// Estimated tokens from the `skills` section.
    pub skills_tokens: u64,
    /// Estimated tokens from MCP and tool-index sections (`mcp`, `tools`, or `mcp_*`).
    pub mcp_index_tokens: u64,
    /// Sum of all section token estimates.
    pub total_tokens: u64,
}

/// Pre-turn static context metadata derived from an agent's prompt, tools, and compaction
/// configuration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentContextMetadata {
    /// System prompt section token breakdown.
    pub prompt_breakdown: PromptTokenBreakdown,
    /// Estimated tokens consumed by active tool schemas.
    pub tool_schema_tokens: u64,
    /// Number of active tool schemas.
    pub tool_count: u64,
    /// Number of deferred tool schemas currently loaded.
    pub deferred_tools_loaded: u64,
    /// Auto-compaction threshold percentage, if auto-compaction is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_pct: Option<u8>,
    /// Effective compaction threshold in tokens, if auto-compaction and context window are set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_threshold_tokens: Option<u64>,
}

impl From<AgentContextMetadata> for SessionContextSnapshot {
    fn from(meta: AgentContextMetadata) -> Self {
        Self {
            auto_compact_threshold_pct: meta.auto_compact_threshold_pct,
            compaction_threshold_tokens: meta.compaction_threshold_tokens,
            system_tokens: meta.prompt_breakdown.total_tokens,
            instructions_tokens: meta.prompt_breakdown.instructions_tokens,
            skills_tokens: meta.prompt_breakdown.skills_tokens,
            mcp_index_tokens: meta.prompt_breakdown.mcp_index_tokens,
            tool_schema_tokens: meta.tool_schema_tokens,
            tool_count: meta.tool_count,
            deferred_tools_loaded: meta.deferred_tools_loaded,
            ..Self::default()
        }
    }
}

/// Point in a source session at which `session/fork` branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionForkPoint {
    /// Copy all messages from the source session.
    Head,
    /// Copy messages up to and including the given sequence number.
    Seq {
        /// Sequence number to fork at.
        seq: i64,
    },
    /// Copy messages up to and including the given sequence number, excluding any compaction
    /// boundary at that sequence number.
    BeforeCompaction {
        /// Compaction sequence number to fork before.
        seq: i64,
    },
    /// Copy messages up to and including the zero-based human user turn index.
    UserTurn {
        /// Zero-based human user turn index.
        turn_index: usize,
    },
    /// Copy messages up to and including the zero-based active human user turn index.
    ActiveUserTurn {
        /// Zero-based active human user turn index.
        turn_index: usize,
    },
}

/// Request parameters for `session/fork` including additive `readOnly`, `untrusted`, and
/// `forkPoint` options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkParams {
    /// Source persisted session identifier to fork from.
    pub session_id: String,
    /// Optional working directory override for the forked session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Optional session-scoped MCP server definitions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Value>,
    /// When `true`, restrict the forked session's tool registry to read-only tools.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// When `true`, force the forked session to treat its workspace as untrusted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
    /// Optional branch point within the source session (defaults to [`SessionForkPoint::Head`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_point: Option<SessionForkPoint>,
}

impl SessionForkParams {
    /// Creates a `session/fork` request targeting `session_id`.
    #[must_use]
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            cwd: None,
            mcp_servers: None,
            read_only: false,
            untrusted: false,
            fork_point: None,
        }
    }

    /// Marks the forked session as read-only (for `/side` forks).
    #[must_use]
    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Forces the forked session to treat its workspace as untrusted.
    #[must_use]
    pub const fn with_untrusted(mut self, untrusted: bool) -> Self {
        self.untrusted = untrusted;
        self
    }

    /// Sets the branch point within the source session.
    #[must_use]
    pub const fn with_fork_point(mut self, fork_point: SessionForkPoint) -> Self {
        self.fork_point = Some(fork_point);
        self
    }
}

/// Response payload for `session/fork`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionForkResult {
    /// Newly created forked session identifier.
    pub session_id: String,
    /// Current ACP `modes` object.
    pub modes: Value,
    /// Current ACP `configOptions` array.
    pub config_options: Value,
}

/// Request parameters for `session/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCloseParams {
    /// Live session identifier to close.
    pub session_id: String,
    /// When `true`, close the session only if no other clients are attached, and otherwise detach
    /// the calling client while keeping the session live.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub if_last_client: bool,
}

/// Response payload for `session/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCloseResult {
    /// Whether the session was closed.
    #[serde(default)]
    pub closed: bool,
    /// Whether the calling client was detached because other clients remained attached.
    #[serde(default)]
    pub detached: bool,
    /// Number of other clients still attached to the session.
    #[serde(default)]
    pub remaining_clients: usize,
}

/// Request parameters for `_session/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRewindParams {
    /// Live session identifier to rewind.
    pub session_id: String,
    /// Zero-based active user turn index to rewind before.
    pub turn_index: usize,
    /// Whether to restore pre-edit file snapshots (defaults to `true` on the server when omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_files: Option<bool>,
    /// When `true`, restore files without rewinding conversation history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_only: bool,
    /// When `true`, overwrite externally modified files instead of skipping conflicts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_overwrite: bool,
}

impl SessionRewindParams {
    /// Creates a standard `_session/rewind` request for `session_id` and `turn_index`.
    #[must_use]
    pub fn new(session_id: impl Into<String>, turn_index: usize) -> Self {
        Self {
            session_id: session_id.into(),
            turn_index,
            restore_files: None,
            files_only: false,
            force_overwrite: false,
        }
    }
}

/// Single file restore outcome returned by `_session/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredFileEntry {
    /// Canonical path of the affected file.
    pub path: String,
    /// Restore outcome (`"restored"`, `"deleted"`, `"skipped_conflict"`, `"skipped_oversized"`,
    /// or `"failed"`).
    pub outcome: String,
    /// Optional detail describing a conflict or failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Response payload for `_session/rewind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRewindResult {
    /// Target active user turn index that was rewound.
    pub turn_index: usize,
    /// Number of active messages remaining in the session.
    pub message_count: usize,
    /// Remaining active conversation messages serialized as JSON values.
    #[serde(default)]
    pub messages: Vec<Value>,
    /// Per-file snapshot restoration outcomes.
    #[serde(default)]
    pub restored_files: Vec<RestoredFileEntry>,
    /// Bash commands executed in rewound turns that were not undone.
    #[serde(default)]
    pub bash_commands: Vec<String>,
}

/// Request parameters for `_session/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactParams {
    /// Live session identifier to compact.
    pub session_id: String,
    /// Optional focus instructions steering the compaction summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

/// Response payload for `_session/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactResult {
    /// Whether compaction produced and committed a new summary.
    pub compacted: bool,
    /// Active message count before compaction when `compacted` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_messages: Option<usize>,
    /// Active message count after compaction when `compacted` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_messages: Option<usize>,
    /// Character length of the compaction summary when `compacted` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_chars: Option<usize>,
    /// Optional non-compaction reason (for example `"nothing_to_compact"` or `"cancelled"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request parameters for `_session/btw`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBtwParams {
    /// Live session identifier whose current history seeds the ephemeral fork.
    pub session_id: String,
    /// One-shot side question prompt.
    pub prompt: String,
    /// Client-chosen correlation identifier echoed in `session/update` `params._meta.btwId`.
    pub btw_id: String,
}

/// Response payload for `_session/btw`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBtwResult {
    /// Whether the ephemeral fork completed without cancellation.
    pub ok: bool,
    /// Echoed correlation identifier from the request.
    pub btw_id: String,
    /// Optional stop reason (`"end_turn"`, `"max_tokens"`, `"cancelled"`, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Optional ACP usage object reported for the ephemeral turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// Request or notification parameters for `_session/detach_task`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetachTaskParams {
    /// Live session identifier whose active foreground tool call should detach to background.
    pub session_id: String,
}

/// Response payload for `_session/detach_task` when invoked as a JSON-RPC request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetachTaskResult {
    /// Whether an armed foreground tool call was signalled to detach.
    pub detached: bool,
}

/// Request parameters for `_session/context_metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextMetadataParams {
    /// Live session identifier to inspect.
    pub session_id: String,
}

/// Request parameters for `_session/inject_context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInjectContextParams {
    /// Live session identifier to append context to.
    pub session_id: String,
    /// User message text to append to the session history.
    pub content: String,
}

/// Response payload for `_session/inject_context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInjectContextResult {
    /// Number of active messages in the session after appending the injected message.
    pub message_count: usize,
}

/// Request parameters for `_session/invoke_plugin_command`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInvokePluginCommandParams {
    /// Live session identifier hosting the plugin.
    pub session_id: String,
    /// Target plugin name.
    pub plugin: String,
    /// Command name without the leading `/`.
    pub command: String,
    /// Raw argument string passed to the command.
    #[serde(default)]
    pub args: String,
    /// Optional frontend render context matching [`crate::tui::RenderContextInput`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render: Option<Value>,
}

/// Response payload for `_session/invoke_plugin_command`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInvokePluginCommandResult {
    /// How the caller should handle `content`.
    pub mode: PluginCommandOutputMode,
    /// Rendered Markdown, system message, or prompt text returned by the plugin.
    pub content: String,
    /// Optional human-readable description or modal title for the command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional structured interactive view payload (`PluginView`) rendered by the TUI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
    /// Whether the plugin refreshed its manifest during command execution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manifest_refreshed: bool,
    /// Context tags introduced into the session when [`Self::mode`] is
    /// [`PluginCommandOutputMode::Prompt`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tags: Vec<String>,
}

/// Pure ACP `session/prompt` content block input for encoding without `ox-acp` or `ox-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpPromptBlock {
    /// Plain text block.
    Text {
        /// Text content.
        text: String,
    },
    /// Inline base64 attachment encoded as ACP `image`, `audio`, or embedded `resource` blob.
    Base64Attachment {
        /// MIME media type (for example `"image/png"`, `"audio/wav"`, `"application/pdf"`).
        media_type: String,
        /// Optional filename used in the embedded resource URI for non-image/audio attachments.
        filename: Option<String>,
        /// Base64-encoded payload bytes.
        data: String,
    },
    /// Local filesystem attachment encoded as an ACP `resource_link` with a `file://` URI.
    FileLink {
        /// Absolute filesystem path to the attachment.
        path: PathBuf,
        /// Optional MIME type override.
        media_type: Option<String>,
        /// Optional display filename override.
        name: Option<String>,
    },
}

/// Encodes a slice of [`AcpPromptBlock`]s into a JSON array suitable for `session/prompt` or
/// `_session/steering`.
#[must_use]
pub fn encode_prompt_blocks(blocks: &[AcpPromptBlock]) -> Vec<Value> {
    blocks.iter().map(encode_prompt_block).collect()
}

/// Encodes a single [`AcpPromptBlock`] into its ACP `session/prompt` JSON block representation.
#[must_use]
pub fn encode_prompt_block(block: &AcpPromptBlock) -> Value {
    match block {
        AcpPromptBlock::Text { text } => json!({
            "type": "text",
            "text": text,
        }),
        AcpPromptBlock::Base64Attachment {
            media_type,
            filename,
            data,
        } => encode_base64_attachment_block(media_type, filename.as_deref(), data),
        AcpPromptBlock::FileLink {
            path,
            media_type,
            name,
        } => {
            let encoded = percent_encode_uri_path(&path.to_string_lossy());
            let uri = if encoded.starts_with('/') {
                format!("file://{encoded}")
            } else {
                format!("file:///{encoded}")
            };
            let mut obj = json!({
                "type": "resource_link",
                "uri": uri,
            });
            if let Some(mime_type) = media_type {
                obj["mimeType"] = json!(mime_type);
            }
            if let Some(name) = name {
                obj["name"] = json!(name);
            }
            obj
        }
    }
}

/// Encodes an inline base64 attachment into its ACP `session/prompt` content block JSON.
#[must_use]
pub fn encode_base64_attachment_block(
    media_type: &str,
    filename: Option<&str>,
    data: &str,
) -> Value {
    if media_type.starts_with("image/") {
        json!({
            "type": "image",
            "data": data,
            "mimeType": media_type,
        })
    } else if media_type.starts_with("audio/") {
        json!({
            "type": "audio",
            "data": data,
            "mimeType": media_type,
        })
    } else {
        let name = filename
            .map(|name| name.trim_start_matches('/'))
            .filter(|name| !name.is_empty())
            .unwrap_or("attachment");
        let encoded = percent_encode_uri_path(name);
        json!({
            "type": "resource",
            "resource": {
                "uri": format!("file:///{encoded}"),
                "mimeType": media_type,
                "blob": data,
            },
        })
    }
}

/// Decodes a single ACP content block JSON value (`text`, `image`, `audio`, or embedded
/// `resource`) into an [`AcpPromptBlock`].
#[must_use]
pub fn decode_acp_content_block(value: &Value) -> Option<AcpPromptBlock> {
    match value.get("type").and_then(Value::as_str)? {
        "text" => {
            let text = value.get("text").and_then(Value::as_str)?;
            Some(AcpPromptBlock::Text {
                text: text.to_owned(),
            })
        }
        "image" | "audio" => {
            let data = value.get("data").and_then(Value::as_str)?;
            let media_type = value.get("mimeType").and_then(Value::as_str)?;
            Some(AcpPromptBlock::Base64Attachment {
                media_type: media_type.to_owned(),
                filename: None,
                data: data.to_owned(),
            })
        }
        "resource" => {
            let resource = value.get("resource")?;
            let text = resource.get("text").and_then(Value::as_str);
            let blob = resource.get("blob").and_then(Value::as_str);
            match (text, blob) {
                (Some(text), None) => Some(AcpPromptBlock::Text {
                    text: text.to_owned(),
                }),
                (None, Some(blob)) => {
                    let media_type = resource
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    let filename = resource
                        .get("uri")
                        .and_then(Value::as_str)
                        .and_then(filename_from_uri);
                    Some(AcpPromptBlock::Base64Attachment {
                        media_type,
                        filename,
                        data: blob.to_owned(),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Decodes a slice of ACP content block JSON values into [`AcpPromptBlock`]s, skipping
/// unrecognized or malformed entries.
#[must_use]
pub fn decode_acp_content_blocks(values: &[Value]) -> Vec<AcpPromptBlock> {
    values.iter().filter_map(decode_acp_content_block).collect()
}

/// Extracts and percent-decodes the final path segment of a URI, stripping any `?query` or
/// `#fragment` suffix and returning `None` when no non-empty filename segment is present.
#[must_use]
pub fn filename_from_uri(uri: &str) -> Option<String> {
    let without_query = uri.split(['?', '#']).next().unwrap_or(uri);
    let path = match without_query.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => without_query,
    };
    let trimmed = path.trim_end_matches('/');
    let segment = trimmed.split('/').next_back()?;
    if segment.is_empty() {
        return None;
    }
    percent_decode_uri(segment).or_else(|| Some(segment.to_owned()))
}

/// Percent-decodes a UTF-8 URI component, returning `None` on malformed `%XX` sequences or
/// invalid UTF-8.
#[must_use]
pub fn percent_decode_uri(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::{
        AcpPromptBlock, decode_acp_content_block, decode_acp_content_blocks,
        encode_base64_attachment_block, encode_prompt_block, encode_prompt_blocks,
        filename_from_uri,
    };

    #[test]
    fn encode_prompt_blocks_handles_text_image_audio_resource_and_file_link() {
        let blocks = [
            AcpPromptBlock::Text {
                text: "inspect this".to_owned(),
            },
            AcpPromptBlock::Base64Attachment {
                media_type: "image/png".to_owned(),
                filename: None,
                data: "aGVsbG8=".to_owned(),
            },
            AcpPromptBlock::Base64Attachment {
                media_type: "audio/wav".to_owned(),
                filename: None,
                data: "aGVsbG8=".to_owned(),
            },
            AcpPromptBlock::Base64Attachment {
                media_type: "application/pdf".to_owned(),
                filename: Some("/docs/my report.pdf".to_owned()),
                data: "aGVsbG8=".to_owned(),
            },
            AcpPromptBlock::FileLink {
                path: PathBuf::from("/tmp/my file.txt"),
                media_type: Some("text/plain".to_owned()),
                name: Some("my file.txt".to_owned()),
            },
        ];

        assert_eq!(
            encode_prompt_blocks(&blocks),
            vec![
                json!({ "type": "text", "text": "inspect this" }),
                json!({ "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }),
                json!({ "type": "audio", "data": "aGVsbG8=", "mimeType": "audio/wav" }),
                json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///docs/my%20report.pdf",
                        "mimeType": "application/pdf",
                        "blob": "aGVsbG8=",
                    }
                }),
                json!({
                    "type": "resource_link",
                    "uri": "file:///tmp/my%20file.txt",
                    "mimeType": "text/plain",
                    "name": "my file.txt",
                }),
            ]
        );

        assert_eq!(
            encode_base64_attachment_block("application/octet-stream", None, "aGVsbG8="),
            json!({
                "type": "resource",
                "resource": {
                    "uri": "file:///attachment",
                    "mimeType": "application/octet-stream",
                    "blob": "aGVsbG8=",
                }
            })
        );
    }

    #[test]
    fn decode_acp_content_block_round_trips_text_image_audio_and_resources() {
        let round_trip_cases = [
            (
                "text",
                AcpPromptBlock::Text {
                    text: "inspect this".to_owned(),
                },
                AcpPromptBlock::Text {
                    text: "inspect this".to_owned(),
                },
            ),
            (
                "image",
                AcpPromptBlock::Base64Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    data: "aGVsbG8=".to_owned(),
                },
                AcpPromptBlock::Base64Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    data: "aGVsbG8=".to_owned(),
                },
            ),
            (
                "audio",
                AcpPromptBlock::Base64Attachment {
                    media_type: "audio/wav".to_owned(),
                    filename: None,
                    data: "aGVsbG8=".to_owned(),
                },
                AcpPromptBlock::Base64Attachment {
                    media_type: "audio/wav".to_owned(),
                    filename: None,
                    data: "aGVsbG8=".to_owned(),
                },
            ),
            (
                "resource_blob_percent_encoded",
                AcpPromptBlock::Base64Attachment {
                    media_type: "application/pdf".to_owned(),
                    filename: Some("/docs/my report%2B1.pdf".to_owned()),
                    data: "aGVsbG8=".to_owned(),
                },
                AcpPromptBlock::Base64Attachment {
                    media_type: "application/pdf".to_owned(),
                    filename: Some("my report%2B1.pdf".to_owned()),
                    data: "aGVsbG8=".to_owned(),
                },
            ),
        ];
        for (label, input, expected) in round_trip_cases {
            let encoded = encode_prompt_block(&input);
            assert_eq!(
                decode_acp_content_block(&encoded),
                Some(expected),
                "{label}"
            );
        }

        let resource_text = json!({
            "type": "resource",
            "resource": { "uri": "file:///notes/readme.md", "text": "inline resource text" }
        });
        assert_eq!(
            decode_acp_content_block(&resource_text),
            Some(AcpPromptBlock::Text {
                text: "inline resource text".to_owned(),
            })
        );

        let resource_blob = json!({
            "type": "resource",
            "resource": { "uri": "file:///docs/my%20file.bin", "blob": "aGVsbG8=" }
        });
        assert_eq!(
            decode_acp_content_block(&resource_blob),
            Some(AcpPromptBlock::Base64Attachment {
                media_type: "application/octet-stream".to_owned(),
                filename: Some("my file.bin".to_owned()),
                data: "aGVsbG8=".to_owned(),
            })
        );

        let mixed = vec![
            json!({ "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }),
            json!({ "type": "unknown", "foo": "bar" }),
            json!({ "type": "text", "text": "after image" }),
        ];
        assert_eq!(
            decode_acp_content_blocks(&mixed),
            vec![
                AcpPromptBlock::Base64Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    data: "aGVsbG8=".to_owned(),
                },
                AcpPromptBlock::Text {
                    text: "after image".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn decode_acp_content_block_rejects_malformed_blocks_and_parses_uri_edge_cases() {
        let malformed_cases = [
            (
                "resource_both_text_and_blob",
                json!({
                    "type": "resource",
                    "resource": { "uri": "file:///a.txt", "text": "hi", "blob": "aGVsbG8=" }
                }),
            ),
            (
                "resource_neither_text_nor_blob",
                json!({ "type": "resource", "resource": { "uri": "file:///a.txt" } }),
            ),
            ("resource_missing_object", json!({ "type": "resource" })),
            (
                "image_missing_mime",
                json!({ "type": "image", "data": "aGVsbG8=" }),
            ),
            ("text_missing_body", json!({ "type": "text" })),
        ];
        for (label, input) in malformed_cases {
            assert_eq!(decode_acp_content_block(&input), None, "{label}");
        }

        let uri_cases = [
            ("root_file_uri", "file:///", None),
            ("bare_scheme", "file://", None),
            ("authority_only", "file://localhost/", None),
            (
                "query_and_fragment",
                "file:///docs/report.pdf?download=1#page=2",
                Some("report.pdf"),
            ),
            (
                "lowercase_hex_nibbles",
                "file:///docs/my%20file%2b1.txt",
                Some("my file+1.txt"),
            ),
            (
                "invalid_percent_fallback",
                "file:///docs/100%ZZ.txt",
                Some("100%ZZ.txt"),
            ),
        ];
        for (label, uri, expected) in uri_cases {
            assert_eq!(
                filename_from_uri(uri).as_deref(),
                expected,
                "{label}: {uri}"
            );
        }
    }
}
