//! MCP client adapter backed by `rmcp` over stdio and Streamable HTTP transports.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    ErrorCode, GetPromptRequestParams, GetPromptResult, Implementation, ResourceContents,
};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, ServiceExt as _};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::process::Command;

use crate::config::{HttpServerConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{
    CommandInvokeResult, DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, PluginCommand,
    PluginCommandArg, ToolCallResult, ToolDefinition, ToolDisplay, qualify_command_name,
    qualify_tool_name, truncate_display_text,
};

/// Errors produced while communicating with an upstream MCP server.
#[derive(Debug, Error)]
pub(crate) enum McpError {
    /// Failed to spawn a stdio MCP server process.
    #[error("failed to spawn MCP server `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// HTTP client construction or transport error.
    #[error("MCP HTTP client error: {0}")]
    Http(#[from] reqwest::Error),
    /// Invalid HTTP header name or value in configuration.
    #[error("invalid HTTP header `{name}`: {reason}")]
    InvalidHeader {
        /// Header name.
        name: String,
        /// Validation error.
        reason: String,
    },
    /// MCP session initialization failed.
    #[error("MCP initialize failed: {0}")]
    Initialize(#[from] Box<ClientInitializeError>),
    /// Upstream MCP service request failed.
    #[error("MCP request failed: {0}")]
    Service(#[from] Box<ServiceError>),
    /// Tool arguments were neither a JSON object nor null.
    #[error("MCP tool arguments must be a JSON object")]
    InvalidToolArguments,
    /// An MCP request timed out.
    #[error("MCP request `{method}` timed out after {timeout_ms}ms")]
    Timeout {
        /// Method that timed out.
        method: String,
        /// Timeout in milliseconds.
        timeout_ms: u64,
    },
}

struct OxMcpClientHandler;

impl ClientHandler for OxMcpClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
    }
}

/// Connected MCP client over either stdio or Streamable HTTP.
pub(crate) struct McpClient {
    service: RunningService<RoleClient, OxMcpClientHandler>,
    timeout: Duration,
}

impl McpClient {
    /// Connects to an MCP server, runs the `initialize` handshake, and returns the live client.
    pub(crate) async fn connect(config: &McpServerConfig) -> Result<Self, McpError> {
        match config {
            McpServerConfig::Stdio(stdio) => Self::connect_stdio(stdio).await,
            McpServerConfig::Http(http) => Self::connect_http(http).await,
        }
    }

    async fn connect_stdio(config: &StdioServerConfig) -> Result<Self, McpError> {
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
        command.args(args).envs(&config.env);

        let transport = TokioChildProcess::new(command).map_err(|source| McpError::Spawn {
            program: program.clone(),
            source,
        })?;
        let timeout = config.timeout();
        let service = with_timeout(timeout, "initialize", OxMcpClientHandler.serve(transport))
            .await?
            .map_err(|err| McpError::Initialize(Box::new(err)))?;
        Ok(Self { service, timeout })
    }

    async fn connect_http(config: &HttpServerConfig) -> Result<Self, McpError> {
        let mut custom_headers = HashMap::with_capacity(config.headers.len());
        for (name, value) in &config.headers {
            let header_name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|err| McpError::InvalidHeader {
                    name: name.clone(),
                    reason: err.to_string(),
                })?;
            let header_value =
                HeaderValue::from_str(value).map_err(|err| McpError::InvalidHeader {
                    name: name.clone(),
                    reason: err.to_string(),
                })?;
            custom_headers.insert(header_name, header_value);
        }

        let timeout = config.timeout();
        let http_client = reqwest::Client::builder()
            .connect_timeout(timeout)
            .build()?;
        let transport_config = StreamableHttpClientTransportConfig::with_uri(config.url.clone())
            .custom_headers(custom_headers);
        let transport = StreamableHttpClientTransport::with_client(http_client, transport_config);

        let service = with_timeout(timeout, "initialize", OxMcpClientHandler.serve(transport))
            .await?
            .map_err(|err| McpError::Initialize(Box::new(err)))?;
        Ok(Self { service, timeout })
    }

    /// Discovers tools from the server via `tools/list` and namespaces them under `server_name`.
    pub(crate) async fn list_tools(
        &self,
        server_name: &str,
        deferred: bool,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let tools = with_timeout(self.timeout, "tools/list", self.service.list_all_tools())
            .await?
            .map_err(|err| McpError::Service(Box::new(err)))?;

        Ok(tools
            .into_iter()
            .map(|tool| ToolDefinition {
                name: qualify_tool_name(server_name, &tool.name),
                description: tool.description.map(Cow::into_owned).unwrap_or_default(),
                input_schema: Value::Object((*tool.input_schema).clone()),
                deferred,
                display_arg: None,
            })
            .collect())
    }

    /// Invokes a tool on the server via `tools/call` and maps its result to `ToolCallResult`.
    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<ToolCallResult, McpError> {
        let args = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => return Err(McpError::InvalidToolArguments),
        };
        let params = CallToolRequestParams::new(name.to_owned()).with_arguments(args);
        let result = with_timeout(self.timeout, "tools/call", self.service.call_tool(params))
            .await?
            .map_err(|err| McpError::Service(Box::new(err)))?;
        Ok(convert_call_tool_result(result))
    }

    /// Discovers prompts via `prompts/list` and namespaces them as `<server>:<prompt>`.
    ///
    /// Returns an empty list if the server did not advertise `capabilities.prompts` or does not
    /// implement `prompts/list` (`-32601`).
    pub(crate) async fn list_prompts(
        &self,
        server_name: &str,
    ) -> Result<Vec<PluginCommand>, McpError> {
        if !self.supports_prompts() {
            return Ok(Vec::new());
        }

        let prompts = match with_timeout(
            self.timeout,
            "prompts/list",
            self.service.list_all_prompts(),
        )
        .await?
        {
            Ok(prompts) => prompts,

            Err(ServiceError::McpError(err)) if err.code == ErrorCode::METHOD_NOT_FOUND => {
                return Ok(Vec::new());
            }

            Err(err) => return Err(McpError::Service(Box::new(err))),
        };

        Ok(prompts
            .into_iter()
            .map(|prompt| PluginCommand {
                name: qualify_command_name(server_name, &prompt.name),
                description: prompt.description.unwrap_or_default(),
                default_keybinding: None,
                arguments: prompt
                    .arguments
                    .unwrap_or_default()
                    .into_iter()
                    .map(|arg| PluginCommandArg {
                        name: arg.name,
                        description: arg.description,
                        required: arg.required.unwrap_or(false),
                    })
                    .collect(),
            })
            .collect())
    }

    /// Renders a prompt on the server via `prompts/get` and flattens its messages into text.
    pub(crate) async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> Result<CommandInvokeResult, McpError> {
        let args: Map<String, Value> = arguments
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        let params = GetPromptRequestParams::new(name.to_owned()).with_arguments(args);
        let result = with_timeout(self.timeout, "prompts/get", self.service.get_prompt(params))
            .await?
            .map_err(|err| McpError::Service(Box::new(err)))?;
        Ok(convert_get_prompt_result(result))
    }

    /// Shuts down the underlying transport cleanly.
    pub(crate) async fn shutdown(self) {
        _ = with_timeout(self.timeout, "shutdown", self.service.cancel()).await;
    }

    fn supports_prompts(&self) -> bool {
        self.service
            .peer_info()
            .is_some_and(|info| info.capabilities.prompts.is_some())
    }
}

async fn with_timeout<T>(
    timeout: Duration,
    method: &str,
    fut: impl Future<Output = T>,
) -> Result<T, McpError> {
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| McpError::Timeout {
            method: method.to_owned(),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        })
}

fn convert_call_tool_result(result: CallToolResult) -> ToolCallResult {
    let parts: Vec<String> = result
        .content
        .into_iter()
        .map(content_block_into_text)
        .collect();
    let content = parts.join("\n");
    let is_error = result.is_error.unwrap_or(false);
    let display = build_mcp_display(&content, is_error).and_then(|d| serde_json::to_value(d).ok());
    ToolCallResult {
        content,
        is_error,
        display,
    }
}

fn convert_get_prompt_result(result: GetPromptResult) -> CommandInvokeResult {
    let parts: Vec<String> = result
        .messages
        .into_iter()
        .map(|msg| content_block_into_text(msg.content))
        .collect();
    CommandInvokeResult {
        content: parts.join("\n"),
        description: result.description,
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

fn build_mcp_display(content: &str, is_error: bool) -> Option<ToolDisplay> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use indoc::indoc;
    use serde_json::json;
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
    async fn http_client_rejects_invalid_headers() {
        let mut headers = BTreeMap::new();
        headers.insert("bad header".to_owned(), "value".to_owned());
        let config = McpServerConfig::Http(HttpServerConfig {
            url: "http://127.0.0.1:1".to_owned(),
            headers,
            timeout_ms: Some(1_000),
            defer_tools: None,
        });

        let err = McpClient::connect(&config)
            .await
            .err()
            .expect("invalid header should fail");
        assert!(matches!(err, McpError::InvalidHeader { ref name, .. } if name == "bad header"));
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
    async fn stdio_client_fails_on_premature_eof() {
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
        assert!(matches!(err, McpError::Initialize(_)));
    }

    #[tokio::test]
    async fn stdio_client_times_out_on_stalled_server() {
        let timeout_cfg = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: Some(50),
            defer_tools: None,
        });

        let err = McpClient::connect(&timeout_cfg)
            .await
            .err()
            .expect("stalled server should time out");
        assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));
    }

    #[test]
    fn convert_call_tool_result_flattens_content_blocks() {
        let parsed: CallToolResult = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "mimeType": "image/png", "data": "abc"},
                {"type": "audio", "mimeType": "audio/wav", "data": "xyz"},
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
                {"type": "resource", "resource": {"uri": "file:///bin.dat", "blob": "AAAA"}},
                {"type": "resource_link", "uri": "file:///link.txt", "name": "link.txt"}
            ],
            "isError": true
        }))
        .expect("parse result");
        let mapped = convert_call_tool_result(parsed);
        let expected = indoc! {"
            hello
            [image: image/png]
            [audio: audio/wav]
            body
            [resource: file:///bin.dat]
            [resource: file:///link.txt]"
        };
        assert_eq!(mapped.content, expected);
        assert!(mapped.is_error);
        assert_eq!(
            mapped.display,
            serde_json::to_value(ToolDisplay {
                summary: None,
                preview: None,
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: expected.into(),
                    is_error: true,
                    truncated: false,
                    omitted_lines: None,
                }],
            })
            .ok()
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
                        content: indoc! {r#"
                            {
                              "a": 1,
                              "b": [
                                2,
                                3
                              ]
                            }"#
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
