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
    fn extract_rpc_result_maps_result_error_and_malformed() {
        let ok = extract_rpc_result(json!({"jsonrpc": "2.0", "id": 1, "result": {"a": 1}}))
            .expect("ok result");
        assert_eq!(ok["a"], json!(1));

        let err = extract_rpc_result(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32000, "message": "boom"}
        }))
        .expect_err("rpc error");
        assert!(matches!(
            err,
            McpError::Rpc {
                code: -32000,
                ref message
            } if message == "boom"
        ));

        let malformed = extract_rpc_result(json!({"jsonrpc": "2.0", "id": 1}))
            .expect_err("missing result and error");
        assert!(matches!(malformed, McpError::MalformedResponse));
    }

    #[test]
    fn mcp_call_tool_result_flattens_content_blocks() {
        let parsed: McpCallToolResult = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "mimeType": "image/png", "data": "abc"},
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///bin.dat"}},
                {"type": "audio", "data": "xyz"}
            ],
            "isError": true
        }))
        .expect("parse result");
        let mapped = parsed.into_tool_call_result();
        let expected = indoc! {"
            hello
            [image: image/png]
            body
            [resource: file:///bin.dat]
            [unsupported content]"
        };
        assert_eq!(mapped.content, expected);
        assert!(mapped.is_error);
        assert_eq!(
            mapped.display,
            Some(ToolDisplay {
                summary: None,
                preview: Some("error".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: expected.into(),
                    is_error: true,
                    truncated: false,
                    omitted_lines: None,
                }],
            })
        );
    }

    #[test]
    fn build_mcp_display_selects_code_text_or_none() {
        let cases = [
            (
                "valid_json",
                "{\"a\":1,\"b\":[2,3]}",
                false,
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
                }),
            ),
            (
                "plain_text",
                "pong",
                false,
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
                }),
            ),
            (
                "invalid_json_falls_back_to_text",
                "{not valid json",
                false,
                Some(ToolDisplay {
                    summary: None,
                    preview: Some("1 line".into()),
                    blocks: vec![DisplayBlock::Text {
                        title: None,
                        content: "{not valid json".into(),
                        is_error: false,
                        truncated: false,
                        omitted_lines: None,
                    }],
                }),
            ),
            ("empty_returns_none", "", false, None),
        ];

        for (name, content, is_error, expected) in cases {
            assert_eq!(
                build_mcp_display(content, is_error),
                expected,
                "case `{name}`"
            );
        }
    }

    #[test]
    fn build_mcp_display_truncates_over_max_display_lines() {
        let long_text = (0..MAX_DISPLAY_LINES + 15)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let display = build_mcp_display(&long_text, false).expect("truncated display");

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
