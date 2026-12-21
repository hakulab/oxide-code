//! MCP client adapter backed by `rmcp` over stdio and Streamable HTTP transports.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ox_sys::sync::lock_unpoisoned;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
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
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::config::{HttpServerConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, PluginCommand, PluginCommandArg,
    PluginCommandOutput, PluginCommandOutputMode, ToolCallResult, ToolDefinition, ToolDisplay,
    qualify_command_name, qualify_tool_name, truncate_display_text,
};

const PROXY_ENV_VARS: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const MAX_STDERR_TAIL_LINES: usize = 10;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

type StderrTail = Arc<StdMutex<VecDeque<String>>>;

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
    /// Failed to load an extra CA certificate bundle.
    #[error("failed to load CA certificate `{}`: {reason}", path.display())]
    CaCert {
        /// Certificate file path.
        path: PathBuf,
        /// Error detail.
        reason: String,
    },
    /// Failed to read or validate a secret file.
    #[error("failed to read secret file for `{key}` at `{}`: {reason}", path.display())]
    SecretFile {
        /// Header, environment variable, or config key name.
        key: String,
        /// Secret file path.
        path: PathBuf,
        /// Error detail.
        reason: String,
    },
    /// Failed to obtain a bearer token from `auth_command`.
    #[error("MCP auth_command failed: {reason}")]
    AuthCommand {
        /// Failure detail (never includes command stdout or stderr).
        reason: String,
    },
    /// MCP session initialization failed.
    #[error("MCP initialize failed: {source}{}", format_stderr_suffix(.stderr_tail.as_deref()))]
    Initialize {
        /// Underlying initialization error.
        source: Box<ClientInitializeError>,
        /// Recent child stderr lines captured before failure, if any.
        stderr_tail: Option<String>,
    },
    /// Upstream MCP service request failed.
    #[error("MCP request failed: {0}")]
    Service(#[from] Box<ServiceError>),
    /// Tool arguments were neither a JSON object nor null.
    #[error("MCP tool arguments must be a JSON object")]
    InvalidToolArguments,
    /// An MCP request timed out.
    #[error(
        "MCP request `{method}` timed out after {timeout_ms}ms{}",
        format_stderr_suffix(.stderr_tail.as_deref())
    )]
    Timeout {
        /// Method that timed out.
        method: String,
        /// Timeout in milliseconds.
        timeout_ms: u64,
        /// Recent child stderr lines captured before timeout, if any.
        stderr_tail: Option<String>,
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

struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    async fn drain_or_abort(mut self, timeout: Duration) {
        _ = tokio::time::timeout(timeout, &mut self.0).await;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Connected MCP client over either stdio or Streamable HTTP.
pub(crate) struct McpClient {
    service: RunningService<RoleClient, OxMcpClientHandler>,
    timeout: Duration,
    stderr_tail: Option<StderrTail>,
    _stderr_task: Option<AbortOnDrop>,
}

impl McpClient {
    /// Connects to an MCP server, runs the `initialize` handshake, and returns the live client.
    pub(crate) async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        startup_timeout: Option<Duration>,
    ) -> Result<Self, McpError> {
        match config {
            McpServerConfig::Stdio(stdio) => {
                Self::connect_stdio(server_name, stdio, startup_timeout).await
            }
            McpServerConfig::Http(http) => Self::connect_http(http, startup_timeout).await,
        }
    }

    async fn connect_stdio(
        server_name: &str,
        config: &StdioServerConfig,
        startup_timeout: Option<Duration>,
    ) -> Result<Self, McpError> {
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

        let resolved_env = resolve_stdio_env(config).await?;
        let command = build_stdio_command(program, args, config, resolved_env);

        let (transport, child_stderr) = TokioChildProcess::builder(command)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| McpError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stderr_tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
            MAX_STDERR_TAIL_LINES,
        )));
        let mut stderr_task = child_stderr.map(|stderr| {
            AbortOnDrop(tokio::spawn(drain_child_stderr(
                stderr,
                server_name.to_owned(),
                Arc::clone(&stderr_tail),
            )))
        });

        let startup_timeout = startup_timeout.unwrap_or_else(|| config.startup_timeout());
        let service = match with_timeout(
            startup_timeout,
            "initialize",
            OxMcpClientHandler.serve(transport),
        )
        .await
        {
            Ok(Ok(service)) => service,
            Ok(Err(err)) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(McpError::Initialize {
                    source: Box::new(err),
                    stderr_tail: snapshot_stderr_tail(&stderr_tail),
                });
            }
            Err(McpError::Timeout {
                method, timeout_ms, ..
            }) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(McpError::Timeout {
                    method,
                    timeout_ms,
                    stderr_tail: snapshot_stderr_tail(&stderr_tail),
                });
            }
            Err(err) => {
                drain_stderr_task(&mut stderr_task).await;
                return Err(err);
            }
        };

        Ok(Self {
            service,
            timeout: config.timeout(),
            stderr_tail: Some(stderr_tail),
            _stderr_task: stderr_task,
        })
    }

    async fn connect_http(
        config: &HttpServerConfig,
        startup_timeout: Option<Duration>,
    ) -> Result<Self, McpError> {
        let startup_timeout = startup_timeout.unwrap_or_else(|| config.startup_timeout());
        let custom_headers = resolve_http_headers(config).await?;
        let http_client = build_http_client(config).await?;
        let transport_config = StreamableHttpClientTransportConfig::with_uri(config.url.clone())
            .custom_headers(custom_headers);
        let transport = StreamableHttpClientTransport::with_client(http_client, transport_config);

        let service = with_timeout(
            startup_timeout,
            "initialize",
            OxMcpClientHandler.serve(transport),
        )
        .await?
        .map_err(|err| McpError::Initialize {
            source: Box::new(err),
            stderr_tail: None,
        })?;
        Ok(Self {
            service,
            timeout: config.timeout(),
            stderr_tail: None,
            _stderr_task: None,
        })
    }

    /// Returns `true` when the underlying MCP transport has closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.service.is_closed()
    }

    /// Returns the recent non-empty stderr lines captured from a stdio MCP child process, if any.
    pub(crate) fn stderr_tail(&self) -> Option<String> {
        self.stderr_tail.as_deref().and_then(snapshot_stderr_tail)
    }

    /// Discovers tools from the server via `tools/list` and namespaces them under `server_name`.
    ///
    /// Returns an empty list if the server does not implement `tools/list` (`-32601`).
    pub(crate) async fn list_tools(
        &self,
        server_name: &str,
        deferred: bool,
        timeout: Option<Duration>,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let tools = match with_timeout(
            timeout.unwrap_or(self.timeout),
            "tools/list",
            self.service.list_all_tools(),
        )
        .await?
        {
            Ok(tools) => tools,

            Err(ServiceError::McpError(err)) if err.code == ErrorCode::METHOD_NOT_FOUND => {
                return Ok(Vec::new());
            }

            Err(err) => return Err(McpError::Service(Box::new(err))),
        };

        Ok(tools
            .into_iter()
            .map(|tool| ToolDefinition {
                name: qualify_tool_name(server_name, &tool.name),
                description: tool.description.map(Cow::into_owned).unwrap_or_default(),
                input_schema: Value::Object((*tool.input_schema).clone()),
                deferred,
                read_only: tool
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
                    .unwrap_or(false),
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
        timeout: Option<Duration>,
    ) -> Result<Vec<PluginCommand>, McpError> {
        if !self.supports_prompts() {
            return Ok(Vec::new());
        }

        let prompts = match with_timeout(
            timeout.unwrap_or(self.timeout),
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
    ) -> Result<PluginCommandOutput, McpError> {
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

    /// Shuts down the underlying transport cleanly within a bounded shutdown timeout.
    pub(crate) async fn shutdown(self) {
        let timeout = SHUTDOWN_TIMEOUT.min(self.timeout);
        _ = with_timeout(timeout, "shutdown", self.service.cancel()).await;
    }

    /// Shuts down a shared [`Arc<McpClient>`], cancelling immediately if other clones exist.
    pub(crate) async fn shutdown_shared(self: Arc<Self>) {
        match Arc::try_unwrap(self) {
            Ok(client) => client.shutdown().await,
            Err(shared) => shared.service.cancellation_token().cancel(),
        }
    }

    fn supports_prompts(&self) -> bool {
        self.service
            .peer_info()
            .is_some_and(|info| info.capabilities.prompts.is_some())
    }
}

async fn resolve_stdio_env(
    config: &StdioServerConfig,
) -> Result<BTreeMap<String, String>, McpError> {
    let mut env = config.env.clone();
    for (key, path) in &config.env_files {
        if env.contains_key(key) {
            continue;
        }
        let value = read_secret_file(key, path).await?;
        env.insert(key.clone(), value);
    }
    Ok(env)
}

fn build_stdio_command(
    program: &str,
    args: &[String],
    config: &StdioServerConfig,
    resolved_env: BTreeMap<String, String>,
) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    if config.clear_proxy {
        for var in PROXY_ENV_VARS {
            command.env_remove(var);
        }
    }
    command.envs(resolved_env);
    command
}

async fn resolve_http_headers(
    config: &HttpServerConfig,
) -> Result<HashMap<HeaderName, HeaderValue>, McpError> {
    let mut custom_headers = HashMap::with_capacity(
        config.headers.len()
            + config.header_files.len()
            + usize::from(config.bearer_token_file.is_some() || config.auth_command.is_some()),
    );

    for (name, value) in &config.headers {
        let header_name = parse_header_name(name)?;
        let header_value = parse_sensitive_header_value(name, value)?;
        custom_headers.insert(header_name, header_value);
    }

    for (name, path) in &config.header_files {
        let header_name = parse_header_name(name)?;
        if custom_headers.contains_key(&header_name) {
            continue;
        }
        let value = read_secret_file(name, path).await?;
        let header_value = parse_sensitive_header_value(name, &value)?;
        custom_headers.insert(header_name, header_value);
    }

    if let Entry::Vacant(entry) = custom_headers.entry(AUTHORIZATION) {
        if let Some(path) = &config.bearer_token_file {
            let token = read_secret_file("bearer_token_file", path).await?;
            let header_value =
                parse_sensitive_header_value("Authorization", &format!("Bearer {token}"))?;
            entry.insert(header_value);
        } else if let Some(cmd) = &config.auth_command {
            let token = run_auth_command(cmd, config.startup_timeout()).await?;
            let header_value =
                parse_sensitive_header_value("Authorization", &format!("Bearer {token}"))?;
            entry.insert(header_value);
        }
    }

    Ok(custom_headers)
}

async fn build_http_client(config: &HttpServerConfig) -> Result<reqwest::Client, McpError> {
    // Only set connect_timeout so long-lived Streamable HTTP SSE streams are not aborted.
    let mut builder = reqwest::Client::builder()
        .connect_timeout(config.startup_timeout())
        .redirect(same_origin_redirect_policy());

    let mut extra_certs = Vec::new();
    for cert_path in &config.extra_ca_certs {
        let pem = tokio::fs::read(cert_path)
            .await
            .map_err(|err| McpError::CaCert {
                path: cert_path.clone(),
                reason: err.to_string(),
            })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| McpError::CaCert {
                path: cert_path.clone(),
                reason: err.to_string(),
            })?;
        if certs.is_empty() {
            return Err(McpError::CaCert {
                path: cert_path.clone(),
                reason: "PEM bundle contained no certificates".to_owned(),
            });
        }
        extra_certs.extend(certs);
    }
    if !extra_certs.is_empty() {
        // Use `tls_certs_only` so rustls / webpki verifies directly against these roots.
        // In reqwest 0.13, `tls_certs_merge` routes through rustls-platform-verifier / macOS
        // `SecTrustEvaluateWithError`, which rejects private-CA leaf certs >398 days (-67901).
        builder = builder.tls_certs_only(extra_certs);
    }

    if config.no_proxy {
        builder = builder.no_proxy();
    }

    Ok(builder.build()?)
}

// A custom client bypasses rmcp's redirect policy. Only 307 and 308 preserve the JSON-RPC POST.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.origin() == attempt.url().origin());
        if same_origin && matches!(attempt.status().as_u16(), 307 | 308) {
            reqwest::redirect::Policy::default().redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

async fn read_secret_file(key: &str, path: &Path) -> Result<String, McpError> {
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|err| McpError::SecretFile {
            key: key.to_owned(),
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpError::SecretFile {
            key: key.to_owned(),
            path: path.to_path_buf(),
            reason: "secret file is empty".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

async fn run_auth_command(command: &[String], timeout: Duration) -> Result<String, McpError> {
    let Some((program, args)) = command.split_first() else {
        return Err(McpError::AuthCommand {
            reason: "command must not be empty".to_owned(),
        });
    };

    let mut process = Command::new(program);
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child =
        ProcessGroupChild::spawn(&mut process).map_err(|err| McpError::AuthCommand {
            reason: format!("failed to spawn `{program}`: {err}"),
        })?;

    let output = match child
        .wait_with_output(None, Some(timeout), None)
        .await
        .map_err(|err| McpError::AuthCommand {
            reason: format!("failed to wait for `{program}`: {err}"),
        })? {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut | ProcessOutput::Cancelled => {
            return Err(McpError::Timeout {
                method: "auth_command".to_owned(),
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                stderr_tail: None,
            });
        }
    };

    if !output.status.success() {
        let status = output.status;
        return Err(McpError::AuthCommand {
            reason: format!("`{program}` exited with {status}"),
        });
    }

    let stdout = String::from_utf8(output.stdout).map_err(|_| McpError::AuthCommand {
        reason: format!("`{program}` produced non-UTF-8 output"),
    })?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(McpError::AuthCommand {
            reason: format!("`{program}` produced empty output"),
        });
    }
    Ok(trimmed.to_owned())
}

fn parse_header_name(name: &str) -> Result<HeaderName, McpError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|err| McpError::InvalidHeader {
        name: name.to_owned(),
        reason: err.to_string(),
    })
}

fn parse_sensitive_header_value(name: &str, value: &str) -> Result<HeaderValue, McpError> {
    let mut header_value = HeaderValue::from_str(value).map_err(|err| McpError::InvalidHeader {
        name: name.to_owned(),
        reason: err.to_string(),
    })?;
    header_value.set_sensitive(true);
    Ok(header_value)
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
            stderr_tail: None,
        })
}

async fn drain_child_stderr<R>(stderr: R, server_name: String, tail: StderrTail)
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader)
            .take(MAX_STDERR_LINE_BYTES as u64)
            .read_until(b'\n', &mut buf)
            .await
        {
            Ok(0) => break,

            Ok(_) => {
                let hit_limit = buf.len() == MAX_STDERR_LINE_BYTES && !buf.ends_with(b"\n");
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                if !line.trim().is_empty() {
                    {
                        let mut guard = lock_unpoisoned(&tail);
                        if guard.len() >= MAX_STDERR_TAIL_LINES {
                            _ = guard.pop_front();
                        }
                        guard.push_back(line.clone().into_owned());
                    }
                    tracing::debug!(server = %server_name, stderr = %line, "MCP server stderr");
                }
                if hit_limit && discard_until_newline(&mut reader).await.is_err() {
                    break;
                }
            }

            Err(err) => {
                tracing::debug!(
                    server = %server_name,
                    error = %err,
                    "failed reading MCP server stderr"
                );
                break;
            }
        }
    }
}

async fn discard_until_newline<R>(reader: &mut BufReader<R>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = chunk.len();
        reader.consume(len);
    }
}

async fn drain_stderr_task(stderr_task: &mut Option<AbortOnDrop>) {
    if let Some(task) = stderr_task.take() {
        task.drain_or_abort(STDERR_DRAIN_TIMEOUT).await;
    }
}

fn snapshot_stderr_tail(tail: &StdMutex<VecDeque<String>>) -> Option<String> {
    let guard = lock_unpoisoned(tail);
    if guard.is_empty() {
        return None;
    }
    Some(guard.iter().cloned().collect::<Vec<_>>().join("\n"))
}

pub(crate) fn format_stderr_suffix(tail: Option<&str>) -> String {
    match tail {
        Some(lines) if !lines.is_empty() => format!(" (stderr: {lines})"),
        _ => String::new(),
    }
}

fn convert_call_tool_result(result: CallToolResult) -> ToolCallResult {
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
    }
}

fn convert_get_prompt_result(result: GetPromptResult) -> PluginCommandOutput {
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
mod tests;
