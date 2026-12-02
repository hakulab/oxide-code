//! Standalone `oxide-code` stdio JSON-RPC 2.0 plugin protocol types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Separator placed between the MCP server name and the MCP tool name.
pub const TOOL_NAME_SEPARATOR: &str = "__";

/// Separator placed between the MCP server name and the MCP prompt name.
pub const COMMAND_NAME_SEPARATOR: &str = ":";

/// JSON-RPC 2.0 standard error code for invalid JSON.
pub const RPC_PARSE_ERROR: i64 = -32700;

/// JSON-RPC 2.0 standard error code for invalid request parameters.
pub const RPC_INVALID_PARAMS: i64 = -32602;

/// JSON-RPC 2.0 standard error code for an unknown method.
pub const RPC_METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC 2.0 standard error code for an internal server error.
pub const RPC_INTERNAL_ERROR: i64 = -32603;

/// Incoming JSON-RPC 2.0 request or notification from the host.
#[derive(Debug, Clone, Deserialize)]
pub struct RpcRequest {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: String,
    /// Request identifier (`None` for notifications).
    #[serde(default)]
    pub id: Option<Value>,
    /// Target RPC method name.
    pub method: String,
    /// Optional method parameters.
    #[serde(default)]
    pub params: Value,
}

/// Outgoing JSON-RPC 2.0 response sent to the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    /// JSON-RPC version string (`"2.0"`).
    pub jsonrpc: &'static str,
    /// Matching request identifier.
    pub id: Value,
    /// Successful result payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error payload when the request failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    /// Builds a successful JSON-RPC 2.0 response.
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error JSON-RPC 2.0 response.
    pub fn err(id: Value, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    /// Numeric JSON-RPC error code.
    pub code: i64,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error details.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Constructs a JSON-RPC error with the given code and message.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Constructs a standard `-32601` method-not-found error.
    pub fn method_not_found(method: &str) -> Self {
        Self::new(RPC_METHOD_NOT_FOUND, format!("method not found: {method}"))
    }
}

/// Tool declaration advertised by the plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Qualified tool name exposed to the host.
    pub name: String,
    /// Human-readable description of the tool.
    pub description: String,
    /// JSON Schema describing the tool arguments.
    pub input_schema: Value,
}

/// Argument declaration for a plugin-provided slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandArg {
    /// Argument name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    #[serde(default)]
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

/// Result payload for the `tool/call` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResult {
    /// Flattened text output returned to the model.
    pub content: String,
    /// Whether the tool reported an error.
    pub is_error: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rpc_response_constructors_set_expected_fields() {
        let ok = RpcResponse::ok(json!(1), json!({"status": "ok"}));
        assert_eq!(ok.jsonrpc, "2.0");
        assert!(ok.result.is_some());
        assert!(ok.error.is_none());

        let err = RpcResponse::err(json!(2), RpcError::method_not_found("foo"));
        assert!(err.result.is_none());
        assert_eq!(err.error.expect("error present").code, RPC_METHOD_NOT_FOUND);
    }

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
