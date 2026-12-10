//! MCP JSON-RPC wire types and payload decoding helpers.

use serde::Deserialize;
use serde_json::Value;

use super::McpError;
use crate::protocol::{
    CommandInvokeResult, DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolCallResult,
    ToolDisplay, truncate_display_text,
};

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
        let content = parts.join("\n");
        let display = build_mcp_display(&content, self.is_error);
        ToolCallResult {
            content,
            is_error: self.is_error,
            display,
        }
    }
}

fn build_mcp_display(content: &str, is_error: bool) -> Option<ToolDisplay> {
    if content.is_empty() {
        return None;
    }

    let pretty_json = try_pretty_json(content, is_error);
    let source = pretty_json.as_deref().unwrap_or(content);
    let preview = if is_error {
        "error".to_owned()
    } else {
        match source.lines().count() {
            1 => "1 line".to_owned(),
            n => format!("{n} lines"),
        }
    };

    let (snippet, truncated, omitted_lines) =
        truncate_display_text(source, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    let block = if pretty_json.is_some() {
        DisplayBlock::Code {
            lang: Some("json".to_owned()),
            title: None,
            start_line: None,
            content: snippet,
            truncated,
            omitted_lines,
        }
    } else {
        DisplayBlock::Text {
            title: None,
            content: snippet,
            is_error,
            truncated,
            omitted_lines,
        }
    };

    Some(ToolDisplay {
        summary: None,
        preview: Some(preview),
        blocks: vec![block],
    })
}

fn try_pretty_json(content: &str, is_error: bool) -> Option<String> {
    if is_error || content.len() > MAX_DISPLAY_BYTES {
        return None;
    }
    let trimmed = content.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    serde_json::to_string_pretty(&value).ok()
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
        assert_eq!(
            mapped.display,
            Some(ToolDisplay {
                summary: None,
                preview: Some("error".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: indoc! {"
                        hello
                        [image: image/png]
                        body"
                    }
                    .into(),
                    is_error: true,
                    truncated: false,
                    omitted_lines: None,
                }],
            })
        );
    }

    #[test]
    fn mcp_call_tool_result_formats_json_code_plain_text_empty_and_truncation() {
        let json_res: McpCallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": "{\"a\":1,\"b\":[2,3]}"}]
        }))
        .expect("parse json result");
        let mapped_json = json_res.into_tool_call_result();
        assert_eq!(
            mapped_json.display,
            Some(ToolDisplay {
                summary: None,
                preview: Some("7 lines".into()),
                blocks: vec![DisplayBlock::Code {
                    lang: Some("json".into()),
                    title: None,
                    start_line: None,
                    content: indoc! {"
                        {
                          \"a\": 1,
                          \"b\": [
                            2,
                            3
                          ]
                        }"
                    }
                    .into(),
                    truncated: false,
                    omitted_lines: None,
                }],
            })
        );

        let plain_res: McpCallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": "pong"}]
        }))
        .expect("parse plain result");
        let mapped_plain = plain_res.into_tool_call_result();
        assert_eq!(
            mapped_plain.display,
            Some(ToolDisplay {
                summary: None,
                preview: Some("1 line".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: "pong".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }],
            })
        );

        let invalid_json_res: McpCallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": "{not valid json"}]
        }))
        .expect("parse invalid json result");
        assert!(matches!(
            invalid_json_res.into_tool_call_result().display,
            Some(ToolDisplay { blocks, .. }) if matches!(blocks.as_slice(), [DisplayBlock::Text { .. }])
        ));

        let empty_res: McpCallToolResult = serde_json::from_value(json!({
            "content": []
        }))
        .expect("parse empty result");
        assert_eq!(empty_res.into_tool_call_result().display, None);

        let long_text = (0..MAX_DISPLAY_LINES + 15)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let truncated_res: McpCallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": long_text}]
        }))
        .expect("parse truncated result");
        let mapped_truncated = truncated_res.into_tool_call_result();
        let display = mapped_truncated.display.expect("truncated display");
        assert_eq!(
            display.preview.as_deref(),
            Some(format!("{} lines", MAX_DISPLAY_LINES + 15).as_str())
        );
        match display.blocks.as_slice() {
            [
                DisplayBlock::Text {
                    content,
                    is_error,
                    truncated,
                    omitted_lines,
                    ..
                },
            ] => {
                assert_eq!(content.lines().count(), MAX_DISPLAY_LINES);
                assert!(!is_error);
                assert!(*truncated);
                assert_eq!(*omitted_lines, Some(15));
            }
            other => panic!("expected truncated Text block, got {other:?}"),
        }
    }
}
