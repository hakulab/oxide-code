//! MCP JSON-RPC wire types and payload decoding helpers.

use serde::Deserialize;
use serde_json::Value;

use super::McpError;
use crate::protocol::{CommandInvokeResult, ToolCallResult};

pub(super) fn extract_rpc_result(mut msg: Value) -> Result<Value, McpError> {
    if let Some(error) = msg.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(ox_jsonrpc::INTERNAL_ERROR);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error")
            .to_owned();
        return Err(McpError::Rpc { code, message });
    }
    msg.as_object_mut()
        .and_then(|obj| obj.remove("result"))
        .ok_or(McpError::MalformedResponse)
}

#[derive(Debug, Deserialize)]
pub(super) struct ToolsListResult {
    #[serde(default)]
    pub(super) tools: Vec<McpToolEntry>,
    #[serde(rename = "nextCursor")]
    pub(super) next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct McpToolEntry {
    pub(super) name: String,
    pub(super) description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub(super) input_schema: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct McpCallToolResult {
    #[serde(default)]
    content: Vec<McpContentBlock>,
    #[serde(default, rename = "isError")]
    is_error: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum McpContentBlock {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: McpResource,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct McpResource {
    #[serde(default)]
    uri: String,
    text: Option<String>,
}

impl McpContentBlock {
    fn into_text(self) -> String {
        match self {
            Self::Text { text } => text,

            Self::Image { mime_type } => format!("[image: {mime_type}]"),

            Self::Resource { resource } => {
                if let Some(text) = resource.text {
                    text
                } else {
                    format!("[resource: {}]", resource.uri)
                }
            }

            Self::Unknown => "[unsupported content]".to_owned(),
        }
    }
}

impl McpCallToolResult {
    pub(super) fn into_tool_call_result(self) -> ToolCallResult {
        let parts: Vec<String> = self
            .content
            .into_iter()
            .map(McpContentBlock::into_text)
            .collect();
        ToolCallResult {
            content: parts.join("\n"),
            is_error: self.is_error,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct PromptsListResult {
    #[serde(default)]
    pub(super) prompts: Vec<McpPromptEntry>,
    #[serde(rename = "nextCursor")]
    pub(super) next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct McpPromptEntry {
    pub(super) name: String,
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) arguments: Vec<McpPromptArg>,
}

#[derive(Debug, Deserialize)]
pub(super) struct McpPromptArg {
    pub(super) name: String,
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) required: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct McpGetPromptResult {
    description: Option<String>,
    #[serde(default)]
    messages: Vec<McpPromptMessage>,
}

#[derive(Debug, Deserialize)]
struct McpPromptMessage {
    content: McpContentBlock,
}

impl McpGetPromptResult {
    pub(super) fn into_command_invoke_result(self) -> CommandInvokeResult {
        let parts: Vec<String> = self
            .messages
            .into_iter()
            .map(|msg| msg.content.into_text())
            .collect();
        CommandInvokeResult {
            content: parts.join("\n"),
            description: self.description,
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::*;

    #[test]
    fn extract_rpc_result_maps_error_and_result() {
        let ok = extract_rpc_result(json!({"jsonrpc": "2.0", "id": 1, "result": {"a": 1}}))
            .expect("ok result");
        assert_eq!(ok["a"], json!(1));

        let err = extract_rpc_result(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32000, "message": "boom"}
        }))
        .expect_err("rpc error");
        assert!(err.to_string().contains("boom"));
    }

    #[test]
    fn mcp_call_tool_result_flattens_content_blocks() {
        let parsed: McpCallToolResult = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "mimeType": "image/png", "data": "abc"},
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}}
            ],
            "isError": true
        }))
        .expect("parse result");
        let mapped = parsed.into_tool_call_result();
        assert_eq!(
            mapped.content,
            indoc! {"
                hello
                [image: image/png]
                body"
            }
        );
        assert!(mapped.is_error);
    }
}
