//! `oxide-code` stdio JSON-RPC 2.0 plugin protocol re-exports and MCP-specific helpers.

use std::collections::BTreeMap;

pub(crate) use ox_jsonrpc::{Request as RpcRequest, Response as RpcResponse, RpcError};
pub(crate) use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, truncate_display_text,
};
pub(crate) use ox_protocol::plugin::{
    METHOD_SERVICE_RESTART, PluginCommand, PluginCommandArg, PluginManifest, PluginServiceState,
    PluginServiceStatus, PromptSection, ServiceRestartParams, ServiceRestartResult, ToolCallParams,
    ToolCallResult, ToolDefinition,
};
use serde::{Deserialize, Serialize};

/// Separator placed between the MCP server name and the MCP tool name.
pub(crate) const TOOL_NAME_SEPARATOR: &str = "__";

/// Separator placed between the MCP server name and the MCP prompt name.
pub(crate) const COMMAND_NAME_SEPARATOR: &str = ":";

/// Parameters for the `command/invoke` host request.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CommandInvokeParams {
    /// Qualified command name (`<server>:<prompt>`).
    pub(crate) name: String,
    /// Named string arguments passed to the prompt template.
    #[serde(default)]
    pub(crate) arguments: BTreeMap<String, String>,
}

/// Result payload for the `command/invoke` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CommandInvokeResult {
    /// Rendered prompt text returned to the host.
    pub(crate) content: String,
    /// Optional short description returned by the MCP prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// Namespaces an MCP tool name under its server identifier (`<server>__<tool>`).
pub(crate) fn qualify_tool_name(server: &str, tool: &str) -> String {
    format!("{server}{TOOL_NAME_SEPARATOR}{tool}")
}

/// Splits a qualified tool name (`<server>__<tool>`) into `(server, tool)`.
pub(crate) fn split_tool_name(qualified: &str) -> Option<(&str, &str)> {
    let (server, tool) = qualified.split_once(TOOL_NAME_SEPARATOR)?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

/// Namespaces an MCP prompt name under its server identifier (`<server>:<prompt>`).
pub(crate) fn qualify_command_name(server: &str, prompt: &str) -> String {
    format!("{server}{COMMAND_NAME_SEPARATOR}{prompt}")
}

/// Splits a qualified command name (`<server>:<prompt>`) into `(server, prompt)`.
pub(crate) fn split_command_name(qualified: &str) -> Option<(&str, &str)> {
    let (server, prompt) = qualified.split_once(COMMAND_NAME_SEPARATOR)?;
    if server.is_empty() || prompt.is_empty() {
        return None;
    }
    Some((server, prompt))
}

#[cfg(test)]
mod tests {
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
}
