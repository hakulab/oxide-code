//! Standalone `oxide-code` stdio JSON-RPC 2.0 plugin protocol types.

use std::collections::BTreeMap;

pub use ox_jsonrpc::{Request as RpcRequest, Response as RpcResponse, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Separator placed between the MCP server name and the MCP tool name.
pub const TOOL_NAME_SEPARATOR: &str = "__";

/// Separator placed between the MCP server name and the MCP prompt name.
pub const COMMAND_NAME_SEPARATOR: &str = ":";

/// Maximum number of lines retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_LINES: usize = 200;

/// Maximum UTF-8 byte length retained in a single [`DisplayBlock`] after clamping.
pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;

/// Tool declaration advertised by the plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Qualified tool name exposed to the host.
    pub name: String,
    /// Human-readable description of the tool.
    pub description: String,
    /// JSON Schema describing the tool arguments.
    pub input_schema: Value,
    /// When `true`, the host omits the full schema from model requests until explicitly loaded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
}

/// Named section contributed to the host's system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSection {
    /// Unique section identifier.
    pub name: String,
    /// Markdown or plain-text body rendered into the system prompt.
    pub content: String,
}

/// Argument declaration for a plugin-provided slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandArg {
    /// Argument name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the argument must be supplied when invoking the command.
    #[serde(default)]
    pub required: bool,
}

/// Slash command advertised by the plugin manifest or `command/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommand {
    /// Command name without leading slash (`<server>:<prompt>`).
    pub name: String,
    /// Short description shown in help output.
    pub description: String,
    /// Optional default keybinding hint.
    pub default_keybinding: Option<String>,
    /// Optional argument declarations accepted by `command/invoke`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PluginCommandArg>,
}

/// Plugin metadata and capabilities returned by `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Plugin identifier.
    pub name: String,
    /// Semantic version string reported by the plugin.
    pub version: String,
    /// Discovered tools provided by the plugin.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Slash commands provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
    /// Static system prompt sections contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_sections: Vec<PromptSection>,
}

/// Parameters for the `tool/call` host request.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallParams {
    /// Qualified tool name (`<server>__<tool>`).
    pub name: String,
    /// JSON object of tool arguments.
    #[serde(default)]
    pub arguments: Value,
}

/// Structured presentation metadata returned alongside a tool's model-facing text output.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDisplay {
    /// Optional single-line header summary identifying the target of the tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional compact single-line status or result preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Ordered semantic content blocks rendered when expanding the tool output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<DisplayBlock>,
}

/// Semantic content block inside [`ToolDisplay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DisplayBlock {
    /// Syntax-highlighted source or structured text snippet.
    Code {
        /// Optional language identifier.
        #[serde(skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Optional 1-indexed starting line number.
        #[serde(skip_serializing_if = "Option::is_none")]
        start_line: Option<usize>,
        /// Raw code body.
        content: String,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
    /// Plain preformatted text output.
    Text {
        /// Optional heading for the block.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Plain text body.
        content: String,
        /// Whether the text represents an error stream.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        /// Whether `content` was truncated for display.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Optional count of lines omitted when `truncated` is `true`.
        #[serde(skip_serializing_if = "Option::is_none")]
        omitted_lines: Option<usize>,
    },
}

/// Result payload for the `tool/call` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResult {
    /// Flattened text output returned to the model.
    pub content: String,
    /// Whether the tool reported an error.
    pub is_error: bool,
    /// Optional structured presentation payload for UI hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolDisplay>,
}

/// Parameters for the `command/invoke` host request.
#[derive(Debug, Clone, Deserialize)]
pub struct CommandInvokeParams {
    /// Qualified command name (`<server>:<prompt>`).
    pub name: String,
    /// Named string arguments passed to the prompt template.
    #[serde(default)]
    pub arguments: BTreeMap<String, String>,
}

/// Result payload for the `command/invoke` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvokeResult {
    /// Rendered prompt text returned to the host.
    pub content: String,
    /// Optional short description returned by the MCP prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Namespaces an MCP tool name under its server identifier (`<server>__<tool>`).
pub fn qualify_tool_name(server: &str, tool: &str) -> String {
    format!("{server}{TOOL_NAME_SEPARATOR}{tool}")
}

/// Splits a qualified tool name (`<server>__<tool>`) into `(server, tool)`.
pub fn split_tool_name(qualified: &str) -> Option<(&str, &str)> {
    let (server, tool) = qualified.split_once(TOOL_NAME_SEPARATOR)?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

/// Namespaces an MCP prompt name under its server identifier (`<server>:<prompt>`).
pub fn qualify_command_name(server: &str, prompt: &str) -> String {
    format!("{server}{COMMAND_NAME_SEPARATOR}{prompt}")
}

/// Splits a qualified command name (`<server>:<prompt>`) into `(server, prompt)`.
pub fn split_command_name(qualified: &str) -> Option<(&str, &str)> {
    let (server, prompt) = qualified.split_once(COMMAND_NAME_SEPARATOR)?;
    if server.is_empty() || prompt.is_empty() {
        return None;
    }
    Some((server, prompt))
}

/// Truncates `input` line by line to at most `max_lines` lines and `max_bytes` UTF-8 bytes.
///
/// Strips `\r` from `\r\n` line endings and slices oversized single lines at a UTF-8 character
/// boundary via [`str::floor_char_boundary`]. Returns `(text, truncated, omitted_lines)`.
#[must_use]
pub(crate) fn truncate_display_text(
    input: &str,
    max_lines: usize,
    max_bytes: usize,
) -> (String, bool, Option<usize>) {
    let mut out = String::new();
    let mut lines = 0usize;
    let mut truncated = false;
    let mut dropped = 0usize;
    let mut iter = input.lines();

    while let Some(line) = iter.next() {
        if lines >= max_lines {
            truncated = true;
            dropped = 1 + iter.count();
            break;
        }

        if lines == 0 {
            if line.len() > max_bytes {
                let end = line.floor_char_boundary(max_bytes);
                out.push_str(&line[..end]);
                truncated = true;
                dropped = iter.count();
                break;
            }
            out.push_str(line);
            lines += 1;
            continue;
        }

        if out.len() + 1 + line.len() > max_bytes {
            truncated = true;
            dropped = 1 + iter.count();
            break;
        }

        out.push('\n');
        out.push_str(line);
        lines += 1;
    }

    (out, truncated, (dropped > 0).then_some(dropped))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn qualify_and_split_tool_name_roundtrip() {
        let qualified = qualify_tool_name("github", "list_issues");
        assert_eq!(qualified, "github__list_issues");
        assert_eq!(split_tool_name(&qualified), Some(("github", "list_issues")));
        assert_eq!(split_tool_name("no_separator"), None);
        assert_eq!(split_tool_name("__leading"), None);
        assert_eq!(split_tool_name("trailing__"), None);
    }

    #[test]
    fn qualify_and_split_command_name_roundtrip() {
        let qualified = qualify_command_name("github", "review");
        assert_eq!(qualified, "github:review");
        assert_eq!(split_command_name(&qualified), Some(("github", "review")));
        assert_eq!(split_command_name("no_separator"), None);
        assert_eq!(split_command_name(":leading"), None);
        assert_eq!(split_command_name("trailing:"), None);
    }

    #[test]
    fn tool_display_matches_ox_core_wire_contract() {
        let display = ToolDisplay {
            summary: None,
            preview: Some("3 lines".into()),
            blocks: vec![
                DisplayBlock::Code {
                    lang: Some("json".into()),
                    title: None,
                    start_line: None,
                    content: indoc! {r#"
                        {
                          "ok": true
                        }"#
                    }
                    .into(),
                    truncated: true,
                    omitted_lines: Some(5),
                },
                DisplayBlock::Text {
                    title: None,
                    content: "boom".into(),
                    is_error: true,
                    truncated: false,
                    omitted_lines: None,
                },
            ],
        };

        let encoded = serde_json::to_value(&display).expect("serialize local display");
        let decoded_core: ox_core::plugin::ToolDisplay =
            serde_json::from_value(encoded.clone()).expect("deserialize ox_core::ToolDisplay");
        let re_encoded_core =
            serde_json::to_value(&decoded_core).expect("re-serialize ox_core::ToolDisplay");
        assert_eq!(re_encoded_core, encoded);
    }

    #[test]
    fn truncate_display_text_clamps_lines_bytes_and_utf8() {
        let cases = [
            ("empty", "", 5, 100, "", false, None),
            (
                "crlf_line_limit",
                "a\r\nb\r\nc",
                2,
                100,
                "a\nb",
                true,
                Some(1),
            ),
            ("byte_limit", "one\ntwo\nthree", 10, 5, "one", true, Some(2)),
            ("utf8_boundary", "é🚀ab\nnext", 10, 4, "é", true, Some(1)),
        ];

        for (name, input, max_lines, max_bytes, expected, truncated, omitted) in cases {
            assert_eq!(
                truncate_display_text(input, max_lines, max_bytes),
                (expected.to_owned(), truncated, omitted),
                "case `{name}`"
            );
        }
    }
}
