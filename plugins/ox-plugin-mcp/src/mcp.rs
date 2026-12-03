//! MCP client implementations for stdio and Streamable HTTP transports.

use std::collections::{BTreeMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::config::{HttpServerConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{
    CommandInvokeResult, PluginCommand, PluginCommandArg, RPC_METHOD_NOT_FOUND, ToolCallResult,
    ToolDefinition, qualify_command_name, qualify_tool_name,
};

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const MAX_TOOLS_PAGES: usize = 100;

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

        for _ in 0..MAX_TOOLS_PAGES {
            let params = match &cursor {
                Some(next) => json!({ "cursor": next }),
                None => json!({}),
            };
            let result = match self.request(method, params).await {
                Ok(val) => val,

                Err(McpError::Rpc {
                    code: RPC_METHOD_NOT_FOUND,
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

/// Stdio NDJSON JSON-RPC 2.0 MCP client.
pub struct StdioMcpClient {
    io: Mutex<StdioIo>,
    next_id: AtomicU64,
    timeout: Duration,
}

struct StdioIo {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioMcpClient {
    fn spawn(config: &StdioServerConfig) -> Result<Self, McpError> {
        let command_line = config.argv();
        let Some((program, args)) = command_line.split_first() else {
            return Err(McpError::Spawn {
                program: String::new(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "MCP stdio server command must not be empty",
                ),
            });
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|source| McpError::Spawn {
            program: program.clone(),
            source,
        })?;

        let stdin = child.stdin.take().ok_or(McpError::Closed)?;
        let stdout = child.stdout.take().ok_or(McpError::Closed)?;

        Ok(Self {
            io: Mutex::new(StdioIo {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
            next_id: AtomicU64::new(1),
            timeout: config.timeout(),
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let fut = async {
            let mut io = self.io.lock().await;
            write_ndjson_line(&mut io.stdin, &payload).await?;

            let mut line = String::new();
            loop {
                line.clear();
                let n = io.stdout.read_line(&mut line).await?;
                if n == 0 {
                    return Err(McpError::Closed);
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = serde_json::from_str(trimmed)?;
                // Skip server-initiated notifications while waiting for our response id.
                if msg.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                return extract_rpc_result(&msg);
            }
        };

        tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|_| McpError::Timeout {
                method: method.to_owned(),
                timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            })?
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut io = self.io.lock().await;
        write_ndjson_line(&mut io.stdin, &payload).await
    }

    async fn shutdown(self) {
        let mut io = self.io.into_inner();
        drop(io.stdin);
        _ = tokio::time::timeout(Duration::from_secs(2), io.child.wait()).await;
        _ = io.child.kill().await;
    }
}

/// Streamable HTTP JSON-RPC 2.0 MCP client.
pub struct HttpMcpClient {
    client: reqwest::Client,
    url: String,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpMcpClient {
    fn new(config: &HttpServerConfig) -> Result<Self, McpError> {
        let mut default_headers = reqwest::header::HeaderMap::new();
        for (name, value) in &config.headers {
            let header_name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                    McpError::InvalidHeader {
                        name: name.clone(),
                        reason: err.to_string(),
                    }
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|err| {
                McpError::InvalidHeader {
                    name: name.clone(),
                    reason: err.to_string(),
                }
            })?;
            default_headers.insert(header_name, header_value);
        }

        let client = reqwest::Client::builder()
            .default_headers(default_headers)
            .timeout(config.timeout())
            .build()?;

        Ok(Self {
            client,
            url: config.url.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    async fn post_json(&self, payload: &Value) -> Result<reqwest::Response, McpError> {
        let mut req = self
            .client
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(payload);

        if let Some(session_id) = self.session_id.lock().await.as_ref() {
            req = req.header("mcp-session-id", session_id);
        }

        Ok(req.send().await?)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let resp = self.post_json(&payload).await?;
        let status = resp.status();
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().await = Some(sid.to_owned());
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = resp.text().await?;

        if !status.is_success() {
            return Err(McpError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        let msg = if content_type.contains("text/event-stream") {
            parse_sse_json_rpc(&body, id)?
        } else {
            serde_json::from_str(&body)?
        };
        extract_rpc_result(&msg)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        let resp = self.post_json(&payload).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(McpError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        Ok(())
    }
}

async fn write_ndjson_line(stdin: &mut ChildStdin, payload: &Value) -> Result<(), McpError> {
    let mut encoded = serde_json::to_string(payload)?;
    encoded.push('\n');
    stdin.write_all(encoded.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

fn parse_sse_json_rpc(body: &str, expected_id: u64) -> Result<Value, McpError> {
    let mut last_value: Option<Value> = None;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let trimmed = data.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed)?;
        if value.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return Ok(value);
        }
        last_value = Some(value);
    }
    last_value.ok_or(McpError::MalformedResponse)
}

fn extract_rpc_result(msg: &Value) -> Result<Value, McpError> {
    if let Some(error) = msg.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error")
            .to_owned();
        return Err(McpError::Rpc { code, message });
    }
    msg.get("result")
        .cloned()
        .ok_or(McpError::MalformedResponse)
}

#[derive(Debug, Deserialize)]
struct ToolsListResult {
    #[serde(default)]
    tools: Vec<McpToolEntry>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpToolEntry {
    name: String,
    description: Option<String>,
    #[serde(rename = "inputSchema")]
    input_schema: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct McpCallToolResult {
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
    fn into_tool_call_result(self) -> ToolCallResult {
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
struct PromptsListResult {
    #[serde(default)]
    prompts: Vec<McpPromptEntry>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpPromptEntry {
    name: String,
    description: Option<String>,
    #[serde(default)]
    arguments: Vec<McpPromptArg>,
}

#[derive(Debug, Deserialize)]
struct McpPromptArg {
    name: String,
    description: Option<String>,
    #[serde(default)]
    required: bool,
}

#[derive(Debug, Deserialize)]
struct McpGetPromptResult {
    description: Option<String>,
    #[serde(default)]
    messages: Vec<McpPromptMessage>,
}

#[derive(Debug, Deserialize)]
struct McpPromptMessage {
    content: McpContentBlock,
}

impl McpGetPromptResult {
    fn into_command_invoke_result(self) -> CommandInvokeResult {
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
    use std::collections::BTreeMap;

    use indoc::indoc;
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn parse_sse_json_rpc_extracts_matching_id() {
        let sse = indoc! {r#"
            event: message
            data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}

            event: message
            data: {"jsonrpc":"2.0","id":2,"result":{"ok":true}}
        "#};
        let value = parse_sse_json_rpc(sse, 2).expect("parse sse");
        assert_eq!(value["result"]["ok"], json!(true));
    }

    #[test]
    fn extract_rpc_result_maps_error_and_result() {
        let ok = extract_rpc_result(&json!({"jsonrpc": "2.0", "id": 1, "result": {"a": 1}}))
            .expect("ok result");
        assert_eq!(ok["a"], json!(1));

        let err = extract_rpc_result(&json!({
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
                body
            "}
            .trim_end()
        );
        assert!(mapped.is_error);
    }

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

    #[test]
    fn stdio_spawn_rejects_empty_command_without_panicking() {
        let config = StdioServerConfig {
            command: crate::config::CommandSpec::List(Vec::new()),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: None,
        };
        let err = StdioMcpClient::spawn(&config)
            .err()
            .expect("empty argv error");
        assert!(matches!(err, McpError::Spawn { .. }));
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
        use crate::config::CommandSpec;

        // Server exits immediately (EOF) -> McpError::Closed.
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

        // Server emits blank lines and notifications before the matching response id.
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

        // Server stalls past timeout -> McpError::Timeout.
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
