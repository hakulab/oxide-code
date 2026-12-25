//! Wire-neutral conversation message and content block DTOs for plugin RPCs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Participant role in a serialized conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum WireRole {
    /// End-user turn or tool result carrier.
    User,
    /// Model-generated turn.
    Assistant,
}

/// Storage representation for a [`WireContentBlock::Attachment`] payload on the plugin wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireAttachmentSource {
    /// Inline base64-encoded payload.
    Base64 {
        /// Standard base64-encoded bytes.
        data: String,
    },
    /// Content-addressed reference to a blob stored in the host session store.
    BlobRef {
        /// Lowercase hex SHA-256 digest of the raw bytes.
        sha256: String,
        /// Raw payload size in bytes.
        size_bytes: u64,
    },
    /// Metadata-only placeholder emitted when inline attachment bytes are omitted from a wire
    /// payload (for example during `compaction/compact`).
    Omitted {
        /// Optional raw payload size in bytes, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u64>,
    },
}

/// A single structured content block exchanged over the plugin wire (`compaction/compact` and
/// `attachment/convert`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireContentBlock {
    /// Plain text content.
    Text {
        /// Text body.
        text: String,
    },
    /// Binary or document attachment supplied in a message.
    Attachment {
        /// MIME media type (for example `image/png` or `application/pdf`).
        media_type: String,
        /// Optional original filename.
        #[serde(skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// Inline, content-addressed, or omitted payload source.
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<WireAttachmentSource>,
    },
    /// Model reasoning text with an optional provider-specific replay signature.
    Reasoning {
        /// Human-readable reasoning text.
        text: String,
        /// Optional opaque signature required to replay reasoning on subsequent turns.
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Opaque or redacted reasoning payload preserved verbatim for multi-turn replay.
    RedactedReasoning {
        /// Provider-specific opaque payload.
        data: String,
    },
    /// A tool invocation requested by the model.
    ToolCall {
        /// Unique identifier for correlating the matching [`WireContentBlock::ToolResult`].
        #[serde(default)]
        id: String,
        /// Name of the tool to invoke.
        name: String,
        /// JSON arguments passed to the tool.
        arguments: Value,
        /// Optional opaque signature required to replay the tool call on subsequent turns.
        #[serde(skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    /// The result of executing a [`WireContentBlock::ToolCall`].
    ToolResult {
        /// Identifier of the originating [`WireContentBlock::ToolCall`].
        call_id: String,
        /// Serialized textual output from the tool.
        content: String,
        /// Whether the tool execution failed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

/// A single serialized conversation turn exchanged over the plugin wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WireMessage {
    /// Speaker of this message.
    pub role: WireRole,
    /// Ordered content blocks comprising the message.
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_tolerant_vec"
    )]
    pub content: Vec<WireContentBlock>,
}
