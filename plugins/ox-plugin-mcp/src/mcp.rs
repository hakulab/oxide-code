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

    /// Discovers tools from the server via `tools/list` and namespaces them under `server_name`.
    pub async fn list_tools(&self, server_name: &str) -> Result<Vec<ToolDefinition>, McpError> {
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
                    deferred: true,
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

    use indoc::indoc;
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{CommandSpec, HttpServerConfig, StdioServerConfig};

    #[tokio::test]
    async fn http_client_completes_handshake_list_and_call() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(header("x-api-key", "secret"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).expect("json body");
                let rpc_method = body["method"].as_str().unwrap_or("");
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                match rpc_method {
                    "initialize" => ResponseTemplate::new(200)
                        .insert_header("mcp-session-id", "session-123")
                        .set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "mock", "version": "1.0.0"}
                            }
                        })),

                    "notifications/initialized" => ResponseTemplate::new(202),

                    "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping",
                                "description": "Ping the server",
                                "inputSchema": {"type": "object"}
                            }]
                        }
                    })),

                    "tools/call" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "pong"}],
                            "isError": false
                        }
                    })),

                    _ => ResponseTemplate::new(400),
                }
            })
            .mount(&server)
            .await;

        let mut headers = BTreeMap::new();
        headers.insert("x-api-key".to_owned(), "secret".to_owned());
        let config = McpServerConfig::Http(HttpServerConfig {
            url: server.uri(),
            headers,
            timeout_ms: Some(5_000),
        });

        let client = McpClient::connect(&config).await.expect("connect http");
        let tools = client.list_tools("remote").await.expect("list tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "remote__ping");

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

        Mock::given(method("POST"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).expect("json body");
                let rpc_method = body["method"].as_str().unwrap_or("");
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                match rpc_method {
                    "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock", "version": "1.0.0"}
                        }
                    })),

                    "notifications/initialized" => ResponseTemplate::new(202),

                    "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping",
                                "description": "Ping",
                                "inputSchema": {"type": "object"}
                            }],
                            "nextCursor": "loop-cursor"
                        }
                    })),

                    _ => ResponseTemplate::new(400),
                }
            })
            .mount(&server)
            .await;

        let config = McpServerConfig::Http(HttpServerConfig {
            url: server.uri(),
            headers: BTreeMap::new(),
            timeout_ms: Some(5_000),
        });
        let client = McpClient::connect(&config).await.expect("connect");
        let tools = client.list_tools("srv").await.expect("list tools");
        assert_eq!(tools.len(), 2);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_client_handles_eof_notifications_blank_lines_and_timeout() {
        let eof_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), "exit 0".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(5_000),
        });
        let err = McpClient::connect(&eof_cfg)
            .await
            .err()
            .expect("eof should fail");
        assert!(matches!(err, McpError::Closed));

        let noisy_script = indoc! {r#"
            while IFS= read -r line; do
              id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
              case "$line" in
                *'"method":"initialize"'*)
                  printf '\n'
                  printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{}}\n'
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}\n' "$id"
                  ;;
              esac
            done
        "#};
        let noisy_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), noisy_script.into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(5_000),
        });
        let client = McpClient::connect(&noisy_cfg)
            .await
            .expect("noisy server handshake should succeed");
        client.shutdown().await;

        let timeout_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(50),
        });
        let err = McpClient::connect(&timeout_cfg)
            .await
            .err()
            .expect("stalled server should time out");
        assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));
    }

    #[tokio::test]
    async fn http_client_rejects_invalid_headers() {
        let cases = [("bad header", "ok"), ("x-valid", "line1\nline2")];
        for (name, value) in cases {
            let mut headers = BTreeMap::new();
            headers.insert(name.to_owned(), value.to_owned());
            let config = McpServerConfig::Http(HttpServerConfig {
                url: "http://127.0.0.1:1/mcp".to_owned(),
                headers,
                timeout_ms: Some(1_000),
            });
            let err = McpClient::connect(&config)
                .await
                .err()
                .expect("invalid header should fail");
            assert!(
                matches!(err, McpError::InvalidHeader { name: ref n, .. } if n == name),
                "unexpected error for header `{name}`: {err:?}"
            );
        }
    }
}
