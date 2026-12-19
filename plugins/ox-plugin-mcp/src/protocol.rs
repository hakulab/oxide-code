//! `oxide-code` stdio JSON-RPC 2.0 plugin protocol re-exports and MCP-specific helpers.

pub(crate) use ox_jsonrpc::{
    Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse, RpcError,
};
pub(crate) use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, truncate_display_text,
};
pub(crate) use ox_protocol::plugin::{
    CommandInvokeParams, HOST_METHOD_LOG, HostLogLevel, HostLogParams, METHOD_SERVICE_RESTART,
    PluginCapabilities, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode, PluginManifest, PluginServiceState, PluginServiceStatus,
    PromptSection, ServiceRestartParams, ServiceRestartResult, ToolCallParams, ToolCallResult,
    ToolDefinition,
};

/// Separator placed between the MCP server name and the MCP tool name.
pub(crate) const TOOL_NAME_SEPARATOR: &str = "__";

/// Separator placed between the MCP server name and the MCP prompt name.
pub(crate) const COMMAND_NAME_SEPARATOR: &str = ":";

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
    fn qualify_and_split_names_roundtrip_and_reject_invalid() {
        let tool = qualify_tool_name("github", "list_issues");
        let cmd = qualify_command_name("github", "review");
        assert_eq!(
            (tool.as_str(), cmd.as_str()),
            ("github__list_issues", "github:review")
        );
        assert_eq!(split_tool_name(&tool), Some(("github", "list_issues")));
        assert_eq!(
            split_tool_name(&qualify_tool_name("docs", "_lookup")),
            Some(("docs", "_lookup"))
        );
        assert_eq!(split_command_name(&cmd), Some(("github", "review")));
        for invalid in ["no_separator", "__leading", "trailing__"] {
            assert_eq!(split_tool_name(invalid), None, "tool `{invalid}`");
        }
        for invalid in ["no_separator", ":leading", "trailing:"] {
            assert_eq!(split_command_name(invalid), None, "command `{invalid}`");
        }
    }
}
