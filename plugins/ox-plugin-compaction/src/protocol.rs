//! NDJSON-RPC 2.0 wire protocol types for `ox-plugin-compaction`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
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

#[derive(Debug, Deserialize)]
pub(crate) struct CompactionParams {
    pub(crate) messages: Vec<WireMessage>,
    pub(crate) previous_summary: Option<String>,
    pub(crate) focus: Option<String>,
    pub(crate) hook_guidance: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) prompt_file: Option<PathBuf>,
    pub(crate) prompt_override: Option<String>,
    pub(crate) active_skills: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HostCompleteParams {
    pub(crate) prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HostCompleteResult {
    pub(crate) content: String,
}
