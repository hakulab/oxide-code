//! Conversion from `rmcp` tool / prompt results to `ox-protocol` values and display blocks.

use rmcp::model::{CallToolResult, ContentBlock, GetPromptResult, ResourceContents};
use serde_json::Value;

use crate::protocol::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, PluginCommandOutput,
    PluginCommandOutputMode, ToolCallResult, ToolDisplay, truncate_display_text,
};

pub(super) fn convert_call_tool_result(result: CallToolResult) -> ToolCallResult {
    let content = if result.content.is_empty() {
        result
            .structured_content
            .map(|value| value.to_string())
            .unwrap_or_default()
    } else {
        result
            .content
            .into_iter()
            .map(content_block_into_text)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let is_error = result.is_error.unwrap_or(false);
    let display = build_mcp_display(&content, is_error).and_then(|d| serde_json::to_value(d).ok());
    ToolCallResult {
        content,
        is_error,
        display,
        file_changes: Vec::new(),
        context_tags: Vec::new(),
    }
}

pub(super) fn convert_get_prompt_result(result: GetPromptResult) -> PluginCommandOutput {
    let parts: Vec<String> = result
        .messages
        .into_iter()
        .map(|msg| content_block_into_text(msg.content))
        .collect();
    PluginCommandOutput {
        content: parts.join("\n"),
        description: result.description,
        mode: PluginCommandOutputMode::Prompt,
        view: None,
        manifest: None,
        context_tags: Vec::new(),
    }
}

fn content_block_into_text(block: ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text,

        ContentBlock::Image(image) => format!("[image: {}]", image.mime_type),

        ContentBlock::Audio(audio) => format!("[audio: {}]", audio.mime_type),

        ContentBlock::Resource(embedded) => match embedded.resource {
            ResourceContents::TextResourceContents { text, .. } => text,
            ResourceContents::BlobResourceContents { uri, .. } => format!("[resource: {uri}]"),
            _ => "[unsupported content]".to_owned(),
        },

        ContentBlock::ResourceLink(link) => format!("[resource: {}]", link.uri),

        _ => "[unsupported content]".to_owned(),
    }
}

pub(super) fn build_mcp_display(content: &str, is_error: bool) -> Option<ToolDisplay> {
    if content.is_empty() {
        return None;
    }

    let pretty_json = try_pretty_json(content, is_error);
    let source = pretty_json.as_deref().unwrap_or(content);
    let preview = (!is_error).then(|| match source.lines().count() {
        1 => "1 line".to_owned(),
        n => format!("{n} lines"),
    });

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
        preview,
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
