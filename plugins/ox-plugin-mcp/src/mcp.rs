//! MCP client implementations for stdio and Streamable HTTP transports.

mod http;
mod stdio;
mod wire;

use std::collections::{BTreeMap, HashSet};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;

pub use self::http::HttpMcpClient;
pub use self::stdio::StdioMcpClient;
use self::wire::{McpCallToolResult, McpGetPromptResult, PromptsListResult, ToolsListResult};
use crate::config::McpServerConfig;
use crate::protocol::{
    CommandInvokeResult, PluginCommand, PluginCommandArg, ToolCallResult, ToolDefinition,
    qualify_command_name, qualify_tool_name,
};

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const MAX_LIST_PAGES: usize = 100;

/// Errors produced while communicating with an upstream MCP server.
#[derive(Debug, Error)]
pub enum McpError {
    /// Failed to spawn a stdio MCP server process.
    #[error("failed to spawn MCP server `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// I/O error on stdio pipes.
    #[error("MCP stdio I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// HTTP transport error.
    #[error("MCP HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Non-success HTTP status from an MCP server.
    #[error("MCP HTTP server returned status {status}: {body}")]
    HttpStatus {
        /// HTTP status code.
        status: u16,
        /// Response body snippet.
        body: String,
    },
    /// Invalid HTTP header name or value in configuration.
    #[error("invalid HTTP header `{name}`: {reason}")]
    InvalidHeader {
        /// Header name.
        name: String,
        /// Validation error.
        reason: String,
    },
    /// Failed to encode or decode JSON payloads.
    #[error("MCP JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// The upstream MCP server closed stdout before sending a response.
    #[error("MCP server closed stdout unexpectedly")]
    Closed,
    /// An MCP request timed out.
    #[error("MCP request `{method}` timed out after {timeout_ms}ms")]
    Timeout {
        /// Method that timed out.
        method: String,
        /// Timeout in milliseconds.
        timeout_ms: u64,
    },
    /// The upstream MCP server returned a JSON-RPC error object.
    #[error("MCP server error ({code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Error message.
        message: String,
    },
    /// Response payload was missing both `result` and `error`.
    #[error("MCP response missing result and error")]
    MalformedResponse,
}

/// Connected MCP client over either stdio or Streamable HTTP.
pub struct McpClient {
    transport: McpTransport,
    supports_prompts: bool,
}

enum McpTransport {
    /// Local child process communicating over stdio NDJSON.
    Stdio(Box<StdioMcpClient>),
    /// Remote server communicating over Streamable HTTP JSON-RPC POST.
    Http(HttpMcpClient),
}

impl McpClient {
    /// Connects to an MCP server, runs the `initialize` handshake, and returns the live client.
    pub async fn connect(config: &McpServerConfig) -> Result<Self, McpError> {
        let transport = match config {
            McpServerConfig::Stdio(stdio) => {
                McpTransport::Stdio(Box::new(StdioMcpClient::spawn(stdio)?))
            }

            McpServerConfig::Http(http) => McpTransport::Http(HttpMcpClient::new(http)?),
        };
        let mut client = Self {
            transport,
            supports_prompts: false,
        };
        client.initialize().await?;
        Ok(client)
    }

    /// Performs the MCP `initialize` request and `notifications/initialized` notification.
    async fn initialize(&mut self) -> Result<(), McpError> {
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let init_result = self.request("initialize", params).await?;
        self.supports_prompts = init_result
            .get("capabilities")
            .and_then(|caps| caps.get("prompts"))
            .is_some_and(|val| !val.is_null());
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    /// Discovers tools from the server via `tools/list` and namespaces them under `server_name`.
    pub async fn list_tools(
        &self,
        server_name: &str,
        deferred: bool,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        self.paginate_list("tools/list", false, |page: ToolsListResult| {
            let tools = page
                .tools
                .into_iter()
                .map(|tool| ToolDefinition {
                    name: qualify_tool_name(server_name, &tool.name),
                    description: tool.description.unwrap_or_default(),
                    input_schema: tool
                        .input_schema
                        .unwrap_or_else(|| json!({"type": "object"})),
                    deferred,
                    display_arg: None,
                })
                .collect();
            (tools, page.next_cursor)
        })
        .await
    }

    /// Invokes a tool on the server via `tools/call` and maps its result to `ToolCallResult`.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<ToolCallResult, McpError> {
        let args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": args,
                }),
            )
            .await?;
        let parsed: McpCallToolResult = serde_json::from_value(result)?;
        Ok(parsed.into_tool_call_result())
    }

    /// Discovers prompts from the server via `prompts/list` and namespaces them as
    /// `<server>:<prompt>`.
    ///
    /// Returns an empty list if the server did not advertise `capabilities.prompts` or does not
    /// implement `prompts/list` (`-32601`).
    pub async fn list_prompts(&self, server_name: &str) -> Result<Vec<PluginCommand>, McpError> {
        if !self.supports_prompts {
            return Ok(Vec::new());
        }
        self.paginate_list("prompts/list", true, |page: PromptsListResult| {
            let commands = page
                .prompts
                .into_iter()
                .map(|prompt| PluginCommand {
                    name: qualify_command_name(server_name, &prompt.name),
                    description: prompt.description.unwrap_or_default(),
                    default_keybinding: None,
                    arguments: prompt
                        .arguments
                        .into_iter()
                        .map(|arg| PluginCommandArg {
                            name: arg.name,
                            description: arg.description,
                            required: arg.required,
                        })
                        .collect(),
                })
                .collect();
            (commands, page.next_cursor)
        })
        .await
    }

    /// Renders a prompt on the server via `prompts/get` and flattens its messages into text.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> Result<CommandInvokeResult, McpError> {
        let result = self
            .request(
                "prompts/get",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        let parsed: McpGetPromptResult = serde_json::from_value(result)?;
        Ok(parsed.into_command_invoke_result())
    }

    /// Shuts down the underlying transport cleanly.
    pub async fn shutdown(self) {
        if let McpTransport::Stdio(stdio) = self.transport {
            stdio.shutdown().await;
        }
    }

    async fn paginate_list<P, T, F>(
        &self,
        method: &str,
        ignore_method_not_found: bool,
        mut extract: F,
    ) -> Result<Vec<T>, McpError>
    where
        P: DeserializeOwned,
        F: FnMut(P) -> (Vec<T>, Option<String>),
    {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut items = Vec::new();

        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(next) => json!({ "cursor": next }),
                None => json!({}),
            };
            let result = match self.request(method, params).await {
                Ok(val) => val,

                Err(McpError::Rpc {
                    code: ox_jsonrpc::METHOD_NOT_FOUND,
                    ..
                }) if ignore_method_not_found => return Ok(Vec::new()),

                Err(err) => return Err(err),
            };
            let page: P = serde_json::from_value(result)?;
            let (page_items, next_cursor) = extract(page);
            items.extend(page_items);
            match next_cursor {
                Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                    cursor = Some(next);
                }

                _ => break,
            }
        }

        Ok(items)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        match &self.transport {
            McpTransport::Stdio(stdio) => stdio.request(method, params).await,
            McpTransport::Http(http) => http.request(method, params).await,
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        match &self.transport {
            McpTransport::Stdio(stdio) => stdio.notify(method, params).await,
            McpTransport::Http(http) => http.notify(method, params).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use wiremock::MockServer;

    use super::*;
    use crate::config::{CommandSpec, HttpServerConfig, StdioServerConfig};
    use crate::test_support::MockMcpServerBuilder;

    #[tokio::test]
    async fn http_client_completes_handshake_list_and_call() {
        let server = MockServer::start().await;

        MockMcpServerBuilder::new()
            .require_header("x-api-key", "secret")
            .session_id("session-123")
            .tool("ping", "Ping the server")
            .call_text_reply("pong")
            .mount(&server)
            .await;

        let mut headers = BTreeMap::new();
        headers.insert("x-api-key".to_owned(), "secret".to_owned());
        let config = McpServerConfig::Http(HttpServerConfig {
            url: server.uri(),
            headers,
            timeout_ms: Some(5_000),
            defer_tools: None,
        });

        let client = McpClient::connect(&config).await.expect("connect http");
        let tools = client.list_tools("remote", true).await.expect("list tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "remote__ping");
        assert!(tools[0].deferred);

        let eager_tools = client
            .list_tools("remote", false)
            .await
            .expect("list eager tools");
        assert_eq!(eager_tools.len(), 1);
        assert!(!eager_tools[0].deferred);

        let result = client
            .call_tool("ping", json!({}))
            .await
            .expect("call tool");
        assert_eq!(result.content, "pong");
        assert!(!result.is_error);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn list_tools_stops_on_repeated_cursor() {
        let server = MockServer::start().await;

        MockMcpServerBuilder::new()
            .tool("ping", "Ping")
            .next_cursor("loop-cursor")
            .mount(&server)
            .await;

        let config = McpServerConfig::Http(HttpServerConfig {
            url: server.uri(),
            headers: BTreeMap::new(),
            timeout_ms: Some(5_000),
            defer_tools: None,
        });
        let client = McpClient::connect(&config).await.expect("connect");
        let tools = client.list_tools("srv", true).await.expect("list tools");
        assert_eq!(tools.len(), 2);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_client_ignores_notifications_and_blank_lines() {
        let mock_mcp = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mock_mcp.sh")
            .to_string_lossy()
            .into_owned();
        let noisy_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), mock_mcp, "noisy".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(5_000),
            defer_tools: None,
        });

        let client = McpClient::connect(&noisy_cfg)
            .await
            .expect("noisy server handshake should succeed");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_client_returns_closed_on_premature_eof() {
        let eof_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), "exit 0".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(5_000),
            defer_tools: None,
        });

        let err = McpClient::connect(&eof_cfg)
            .await
            .err()
            .expect("eof should fail");
        assert!(matches!(err, McpError::Closed));
    }

    #[tokio::test]
    async fn stdio_client_times_out_on_stalled_server_and_poisons_client() {
        let timeout_cfg = StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(50),
            defer_tools: None,
        };
        let client = StdioMcpClient::spawn(&timeout_cfg).expect("spawn stalled server");

        let err = client
            .request("initialize", json!({}))
            .await
            .expect_err("stalled server should time out");
        assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));

        let poisoned_err = client
            .request("ping", json!({}))
            .await
            .expect_err("poisoned client should immediately return Closed");
        assert!(matches!(poisoned_err, McpError::Closed));

        client.shutdown().await;
    }
}
