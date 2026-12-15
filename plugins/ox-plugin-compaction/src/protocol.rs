//! NDJSON-RPC 2.0 wire protocol types for `ox-plugin-compaction`.

pub(crate) use ox_protocol::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CompactionPluginConfig {
    pub(crate) max_tokens: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct InitializeParams {
    #[serde(default)]
    pub(crate) config: CompactionPluginConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireRole {
    User,
    Assistant,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WireContentBlock {
    Text {
        text: String,
    },
    ToolCall {
        #[serde(default)]
        id: String,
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
pub(crate) struct WireMessage {
    pub(crate) role: WireRole,
    #[serde(default)]
    pub(crate) content: Vec<WireContentBlock>,
}

pub(crate) type CompactionParams = CompactionRpcParams<WireMessage>;
