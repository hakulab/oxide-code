//! Wire constants, DTOs, and pure ACP prompt block encoding helpers for `daemon/*` and private
//! `_session/*` JSON-RPC 2.0 methods.

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// JSON-RPC method returning daemon runtime metadata and liveness counters.
pub const DAEMON_STATUS_METHOD: &str = "daemon/status";

/// JSON-RPC method listing live sessions hosted by the daemon.
pub const DAEMON_LIST_SESSIONS_METHOD: &str = "daemon/list_sessions";

/// JSON-RPC method attaching the calling client to a live session with replay.
pub const DAEMON_ATTACH_METHOD: &str = "daemon/attach";

/// JSON-RPC method detaching the calling client from a live session without closing it.
pub const DAEMON_DETACH_METHOD: &str = "daemon/detach";

/// JSON-RPC method initiating a graceful (or forced) daemon shutdown.
pub const DAEMON_SHUTDOWN_METHOD: &str = "daemon/shutdown";

/// Private ACP JSON-RPC method rewinding a live session to a previous active user turn.
pub const SESSION_REWIND_METHOD: &str = "_session/rewind";

/// Private ACP JSON-RPC method triggering manual compaction on a live session.
pub const SESSION_COMPACT_METHOD: &str = "_session/compact";

/// Private ACP JSON-RPC method running an ephemeral read-only fork (`/btw`) on a live session.
pub const SESSION_BTW_METHOD: &str = "_session/btw";

/// Private ACP JSON-RPC method or notification detaching an active foreground tool call.
pub const SESSION_DETACH_TASK_METHOD: &str = "_session/detach_task";

/// Private ACP JSON-RPC method querying static context metadata (`AgentContextMetadata`).
pub const SESSION_CONTEXT_METADATA_METHOD: &str = "_session/context_metadata";

/// Standard ACP JSON-RPC method forking a persisted session (extended with optional `readOnly`).
pub const SESSION_FORK_METHOD: &str = "session/fork";

/// Client attachment mode sent in `daemon/attach`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonAttachMode {
    /// Interactive client receiving updates and permission or elicitation prompts.
    #[default]
    Interactive,
    /// Read-only observer receiving updates without permission or elicitation prompts.
    Observer,
}

/// Response payload for `daemon/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusResult {
    /// Operating system process ID of the daemon.
    pub pid: u32,
    /// `oxide-code` version string.
    pub version: String,
    /// Unix domain socket path bound by the daemon.
    pub socket_path: String,
    /// RFC 3339 startup timestamp.
    pub started_at: String,
    /// Daemon uptime in seconds.
    pub uptime_secs: u64,
    /// Whether this daemon was transparently auto-started.
    pub auto_started: bool,
    /// Number of currently connected client sockets.
    pub attached_clients: usize,
    /// Number of currently live hosted sessions.
    pub live_sessions: usize,
    /// Number of active standing hooks keeping the daemon alive.
    pub active_standing_hooks: usize,
}

/// Request parameters for `daemon/list_sessions`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonListSessionsParams {
    /// Optional working directory filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Summary of one live session returned in `daemon/list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionInfo {
    /// Session identifier.
    pub session_id: String,
    /// Canonical working directory path.
    pub cwd: String,
    /// Optional session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Active model identifier.
    pub model: String,
    /// Active session mode (`"manual"`, `"plan"`, `"auto"`, `"yolo"`).
    pub mode: String,
    /// Current session activity state (`"idle"`, `"running"`, `"waiting_permission"`,
    /// `"waiting_elicitation"`).
    pub state: String,
    /// Number of currently attached clients.
    pub attached_clients: usize,
    /// Most recent `session/update` sequence number emitted on this session.
    pub latest_seq: u64,
    /// Optional RFC 3339 creation timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Optional RFC 3339 last-update timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Response payload for `daemon/list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonListSessionsResult {
    /// Live sessions ordered by last update time descending.
    pub sessions: Vec<DaemonSessionInfo>,
}

/// Request parameters for `daemon/attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAttachParams {
    /// Live session identifier to attach to.
    pub session_id: String,
    /// Attachment mode.
    #[serde(default)]
    pub mode: DaemonAttachMode,
    /// Optional last sequence number observed by this client for ring-buffer delta replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
}

/// Response payload for `daemon/attach`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAttachResult {
    /// Attached session identifier.
    pub session_id: String,
    /// Effective attachment mode.
    pub mode: DaemonAttachMode,
    /// Current session activity state.
    pub state: String,
    /// Latest sequence number at attach time.
    pub latest_seq: u64,
    /// Replay source used (`"delta"` or `"snapshot"`).
    pub replayed_from: String,
    /// Current ACP `modes` object.
    pub modes: Value,
    /// Current ACP `configOptions` array.
    pub config_options: Value,
}

/// Request parameters for `daemon/detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonDetachParams {
    /// Live session identifier to detach from.
    pub session_id: String,
}

/// Request parameters for `daemon/shutdown`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonShutdownParams {
    /// When `true`, abort active turns immediately instead of waiting for graceful teardown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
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

/// Per-source estimated token breakdown matching `ox_core::prompt::PromptTokenBreakdown`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptTokenBreakdown {
    /// Estimated tokens from instructions (`AGENTS.md`, base system prompt, and general sections).
    pub instructions_tokens: u64,
    /// Estimated tokens from the `skills` section.
    pub skills_tokens: u64,
    /// Estimated tokens from MCP and tool-index sections.
    pub mcp_index_tokens: u64,
    /// Sum of all section token estimates.
    pub total_tokens: u64,
}

/// Static context metadata matching `ox_core::context::AgentContextMetadata`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextMetadataResult {
    /// System prompt section token breakdown.
    pub prompt_breakdown: SessionPromptTokenBreakdown,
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

/// Request parameters for `session/fork` including the additive `readOnly` option.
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
        }
    }

    /// Marks the forked session as read-only (for `/side` forks).
    #[must_use]
    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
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

/// Encodes a slice of [`AcpPromptBlock`]s into a JSON array suitable for `session/prompt` or
/// `_session/steering`.
#[must_use]
pub fn encode_prompt_blocks(blocks: &[AcpPromptBlock]) -> Vec<Value> {
    blocks.iter().map(encode_prompt_block).collect()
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
        AcpPromptBlock, SessionBtwParams, SessionCompactParams, SessionContextMetadataResult,
        SessionForkParams, SessionPromptTokenBreakdown, SessionRewindParams,
        encode_base64_attachment_block, encode_prompt_blocks,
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
    fn session_extension_params_omit_default_false_and_none_fields() {
        let rewind = serde_json::to_value(SessionRewindParams::new("s1", 2)).expect("serialize");
        assert_eq!(rewind, json!({ "sessionId": "s1", "turnIndex": 2 }));

        let compact = serde_json::to_value(SessionCompactParams {
            session_id: "s1".to_owned(),
            focus: None,
        })
        .expect("serialize");
        assert_eq!(compact, json!({ "sessionId": "s1" }));

        let btw = serde_json::to_value(SessionBtwParams {
            session_id: "s1".to_owned(),
            prompt: "quick check".to_owned(),
            btw_id: "btw-1".to_owned(),
        })
        .expect("serialize");
        assert_eq!(
            btw,
            json!({ "sessionId": "s1", "prompt": "quick check", "btwId": "btw-1" })
        );

        let fork_default = serde_json::to_value(SessionForkParams::new("s1")).expect("serialize");
        assert_eq!(fork_default, json!({ "sessionId": "s1" }));

        let fork_ro = serde_json::to_value(SessionForkParams::new("s1").with_read_only(true))
            .expect("serialize");
        assert_eq!(fork_ro, json!({ "sessionId": "s1", "readOnly": true }));

        let meta = SessionContextMetadataResult {
            prompt_breakdown: SessionPromptTokenBreakdown {
                instructions_tokens: 100,
                skills_tokens: 20,
                mcp_index_tokens: 10,
                total_tokens: 130,
            },
            tool_schema_tokens: 45,
            tool_count: 3,
            deferred_tools_loaded: 1,
            auto_compact_threshold_pct: Some(80),
            compaction_threshold_tokens: Some(160_000),
        };
        let encoded = serde_json::to_value(meta).expect("serialize");
        let decoded: SessionContextMetadataResult =
            serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, meta);
    }
}
