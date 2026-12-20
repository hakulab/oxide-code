//! MCP client adapter backed by `rmcp` over stdio and Streamable HTTP transports.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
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

const MAX_AUTH_STDERR_BYTES: usize = 256;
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
        /// Failure detail (never includes command stdout).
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
        .stderr(Stdio::piped());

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
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr_raw.trim();
        let reason = if stderr.is_empty() {
            format!("`{program}` exited with {status}")
        } else {
            let end = stderr.floor_char_boundary(MAX_AUTH_STDERR_BYTES.min(stderr.len()));
            let detail = &stderr[..end];
            format!("`{program}` exited with {status}: {detail}")
        };
        return Err(McpError::AuthCommand { reason });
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
                        let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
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
    let guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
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
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::NamedTempFile;
    use tokio::io::AsyncWriteExt as _;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{CommandSpec, HttpServerConfig, StdioServerConfig};
    use crate::test_support::MockMcpServerBuilder;

    const TEST_CA_PEM: &str = indoc! {"
        -----BEGIN CERTIFICATE-----
        MIICETCCAbgCCQDJdUS14m8bWjAKBggqhkjOPQQDAjAXMRUwEwYDVQQDDAx0ZXN0
        LmludmFsaWQwHhcNMjYxMTMwMDk1MjAwWhcNMjYxMjAxMDk1MjAwWjAXMRUwEwYD
        VQQDDAx0ZXN0LmludmFsaWQwggFLMIIBAwYHKoZIzj0CATCB9wIBATAsBgcqhkjO
        PQEBAiEA/////wAAAAEAAAAAAAAAAAAAAAD///////////////8wWwQg/////wAA
        AAEAAAAAAAAAAAAAAAD///////////////wEIFrGNdiqOpPns+u9VXaYhrxlHQaw
        zFOw9jvOPD4n0mBLAxUAxJ02CIbnBJNqZnjhE50mt4GffpAEQQRrF9Hy4SxCR/i8
        5uVjpEDydwN9gS3rM6D0oTlF2JjClk/jQuL+Gn+bjufrSnwPnhYrzjNXazFezsu2
        QGg3v1H1AiEA/////wAAAAD//////////7zm+q2nF56E87nKwvxjJVECAQEDQgAE
        OvYM8OnZvwd3wGiHPbeXH1jGSl0BT/el4chhb37QqULW6cRcFXLu39F7Oi7nKatr
        po6nxG+RLOo2OTfMojPjvzAKBggqhkjOPQQDAgNHADBEAiAZv9lEi8cEU7HwyPKU
        dKd6+x5RFdCAUF0uIIyrVQxyxQIgKORyLumyytOzXJGaeF1A36OjB5pON7CIWxdm
        Gbktu40=
        -----END CERTIFICATE-----
    "};

    fn test_http_config(url: impl Into<String>) -> HttpServerConfig {
        HttpServerConfig {
            url: url.into(),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            defer_tools: None,
        }
    }

    fn test_stdio_config(command: CommandSpec) -> StdioServerConfig {
        StdioServerConfig {
            command,
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            defer_tools: None,
        }
    }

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
            headers,
            ..test_http_config(server.uri())
        });

        let client = McpClient::connect("http-test", &config, None)
            .await
            .expect("connect http");
        let tools = client
            .list_tools("remote", true, None)
            .await
            .expect("list tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "remote__ping");
        assert!(tools[0].deferred);

        let eager_tools = client
            .list_tools("remote", false, None)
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
    async fn list_tools_maps_mcp_read_only_hint_and_defaults_fail_closed() {
        let server = MockServer::start().await;

        MockMcpServerBuilder::new()
            .tool_with_annotations("query", "Read-only query", json!({ "readOnlyHint": true }))
            .tool_with_annotations(
                "mutate",
                "Mutating action",
                json!({ "readOnlyHint": false }),
            )
            .tool("unannotated", "No annotations")
            .mount(&server)
            .await;

        let config = McpServerConfig::Http(test_http_config(server.uri()));
        let client = McpClient::connect("http-test", &config, None)
            .await
            .expect("connect http");
        let tools = client
            .list_tools("svc", false, None)
            .await
            .expect("list tools");

        let by_name: BTreeMap<&str, bool> = tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool.read_only))
            .collect();
        assert_eq!(
            by_name,
            BTreeMap::from([
                ("svc__mutate", false),
                ("svc__query", true),
                ("svc__unannotated", false),
            ])
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn http_client_sends_resolved_bearer_and_header_files_with_no_proxy() {
        let server = MockServer::start().await;

        MockMcpServerBuilder::new()
            .require_header("authorization", "Bearer file-bearer-token")
            .require_header("x-api-key", "file-api-key")
            .tool("ping", "Ping the server")
            .call_text_reply("pong")
            .mount(&server)
            .await;

        let mut bearer_file = NamedTempFile::new().expect("temp bearer file");
        writeln!(bearer_file, "  file-bearer-token  ").expect("write bearer");
        let mut key_file = NamedTempFile::new().expect("temp key file");
        writeln!(key_file, "file-api-key").expect("write key");

        let config = McpServerConfig::Http(HttpServerConfig {
            bearer_token_file: Some(bearer_file.path().to_path_buf()),
            header_files: BTreeMap::from([("X-Api-Key".to_owned(), key_file.path().to_path_buf())]),
            no_proxy: true,
            ..test_http_config(server.uri())
        });

        let client = McpClient::connect("http-test", &config, None)
            .await
            .expect("connect http");
        let result = client
            .call_tool("ping", json!({}))
            .await
            .expect("call tool");
        assert_eq!(result.content, "pong");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn http_client_follows_same_origin_307_and_308_and_stops_on_302_and_cross_origin() {
        let same_origin = MockServer::start().await;
        for status in [307u16, 308] {
            Mock::given(method("POST"))
                .and(path(format!("/start-{status}")))
                .and(header("x-api-key", "test-key"))
                .respond_with(ResponseTemplate::new(status).insert_header("location", "/end"))
                .mount(&same_origin)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/start-302"))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/blocked"))
            .expect(1)
            .mount(&same_origin)
            .await;
        Mock::given(path("/blocked"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&same_origin)
            .await;
        MockMcpServerBuilder::new()
            .path("/end")
            .require_header("x-api-key", "test-key")
            .tool("ping", "Ping the server")
            .call_text_reply("pong")
            .mount(&same_origin)
            .await;

        for status in [307u16, 308] {
            let config = McpServerConfig::Http(HttpServerConfig {
                headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
                no_proxy: true,
                ..test_http_config(format!("{}/start-{status}", same_origin.uri()))
            });
            let client = McpClient::connect("http-test", &config, None)
                .await
                .unwrap_or_else(|err| panic!("same-origin {status} should succeed: {err:?}"));
            let reply = client
                .call_tool("ping", json!({}))
                .await
                .unwrap_or_else(|err| panic!("call tool after {status} redirect: {err:?}"));
            assert_eq!(reply.content, "pong");
            client.shutdown().await;
        }

        let config_302 = McpServerConfig::Http(HttpServerConfig {
            headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
            no_proxy: true,
            ..test_http_config(format!("{}/start-302", same_origin.uri()))
        });
        let stopped_302 = McpClient::connect("http-test", &config_302, None).await;
        assert!(matches!(stopped_302, Err(McpError::Initialize { .. })));

        let origin = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", target.uri()))
            .expect(1)
            .mount(&origin)
            .await;
        let config_cross = McpServerConfig::Http(HttpServerConfig {
            headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
            no_proxy: true,
            ..test_http_config(origin.uri())
        });

        let result = McpClient::connect("http-test", &config_cross, None).await;

        assert!(matches!(result, Err(McpError::Initialize { .. })));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn http_client_rejects_invalid_headers() {
        let mut headers = BTreeMap::new();
        headers.insert("bad header".to_owned(), "value".to_owned());
        let config = McpServerConfig::Http(HttpServerConfig {
            headers,
            timeout_ms: Some(1_000),
            ..test_http_config("http://127.0.0.1:1")
        });

        let err = McpClient::connect("http-test", &config, None)
            .await
            .err()
            .expect("invalid header should fail");
        assert!(matches!(err, McpError::InvalidHeader { ref name, .. } if name == "bad header"));
    }

    #[tokio::test]
    async fn build_http_client_validates_extra_ca_certs_and_no_proxy() {
        let mut valid_file = NamedTempFile::new().expect("temp valid pem");
        valid_file
            .write_all(TEST_CA_PEM.as_bytes())
            .expect("write valid pem");

        let mut invalid_file = NamedTempFile::new().expect("temp invalid pem");
        invalid_file
            .write_all(
                indoc! {"
                    -----BEGIN CERTIFICATE-----
                    !!!not-base64!!!
                    -----END CERTIFICATE-----
                "}
                .as_bytes(),
            )
            .expect("write invalid pem");

        let empty_file = NamedTempFile::new().expect("temp empty pem");

        let cases = [
            ("valid pem", valid_file.path().to_path_buf(), true),
            (
                "missing file",
                PathBuf::from("/nonexistent/ox-plugin-mcp-ca.pem"),
                false,
            ),
            ("invalid pem", invalid_file.path().to_path_buf(), false),
            ("empty pem", empty_file.path().to_path_buf(), false),
        ];

        for (label, cert_path, expect_ok) in cases {
            let cfg = HttpServerConfig {
                extra_ca_certs: vec![cert_path],
                no_proxy: true,
                ..test_http_config("https://mcp.example.com/rpc")
            };
            let result = build_http_client(&cfg).await;
            if expect_ok {
                result.unwrap_or_else(|err| panic!("case `{label}` expected Ok, got {err:?}"));
            } else {
                assert!(
                    matches!(result, Err(McpError::CaCert { .. })),
                    "case `{label}` expected CaCert error"
                );
            }
        }
    }

    #[tokio::test]
    async fn resolve_http_headers_applies_precedence_and_marks_sensitive() {
        let mut bearer_file = NamedTempFile::new().expect("temp bearer file");
        writeln!(bearer_file, "  bearer-from-file  ").expect("write bearer");

        let mut key_file = NamedTempFile::new().expect("temp key file");
        writeln!(key_file, "  key-from-file  ").expect("write key");

        let mut auth_header_file = NamedTempFile::new().expect("temp auth header file");
        writeln!(auth_header_file, "Bearer from-header-file").expect("write auth header");

        let auth_cmd = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r"printf ' token-from-cmd \n'".to_owned(),
        ];

        let cmd_cfg = HttpServerConfig {
            header_files: BTreeMap::from([("X-Api-Key".to_owned(), key_file.path().to_path_buf())]),
            auth_command: Some(auth_cmd.clone()),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        let cmd_headers = resolve_http_headers(&cmd_cfg)
            .await
            .expect("resolve auth_command headers");
        let auth_val = cmd_headers
            .get(&AUTHORIZATION)
            .expect("Authorization header");
        assert_eq!(auth_val.to_str().expect("utf8"), "Bearer token-from-cmd");
        assert!(auth_val.is_sensitive());
        let key_val = cmd_headers
            .get(&HeaderName::from_static("x-api-key"))
            .expect("X-Api-Key header");
        assert_eq!(key_val.to_str().expect("utf8"), "key-from-file");
        assert!(key_val.is_sensitive());

        let bearer_cfg = HttpServerConfig {
            bearer_token_file: Some(bearer_file.path().to_path_buf()),
            auth_command: Some(vec!["sh".to_owned(), "-c".to_owned(), "exit 1".to_owned()]),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        let bearer_headers = resolve_http_headers(&bearer_cfg)
            .await
            .expect("bearer_token_file suppresses auth_command");
        assert_eq!(
            bearer_headers
                .get(&AUTHORIZATION)
                .expect("Authorization")
                .to_str()
                .expect("utf8"),
            "Bearer bearer-from-file"
        );

        let precedence_cfg = HttpServerConfig {
            headers: BTreeMap::from([("x-api-key".to_owned(), "inline-key".to_owned())]),
            header_files: BTreeMap::from([
                (
                    "X-Api-Key".to_owned(),
                    PathBuf::from("/nonexistent/ignored"),
                ),
                (
                    "Authorization".to_owned(),
                    auth_header_file.path().to_path_buf(),
                ),
            ]),
            bearer_token_file: Some(PathBuf::from("/nonexistent/ignored-bearer")),
            auth_command: Some(auth_cmd),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        let precedence_headers = resolve_http_headers(&precedence_cfg)
            .await
            .expect("resolve with precedence");
        assert_eq!(
            precedence_headers
                .get(&HeaderName::from_static("x-api-key"))
                .expect("X-Api-Key")
                .to_str()
                .expect("utf8"),
            "inline-key"
        );
        assert_eq!(
            precedence_headers
                .get(&AUTHORIZATION)
                .expect("Authorization")
                .to_str()
                .expect("utf8"),
            "Bearer from-header-file"
        );
        assert!(precedence_headers.values().all(HeaderValue::is_sensitive));
    }

    #[tokio::test]
    async fn resolve_http_headers_reports_secret_file_and_auth_command_errors() {
        let mut blank_file = NamedTempFile::new().expect("temp blank file");
        writeln!(blank_file, "   \t ").expect("write blank");

        let missing_cfg = HttpServerConfig {
            bearer_token_file: Some(PathBuf::from("/nonexistent/ox-plugin-mcp-secret")),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        assert!(matches!(
            resolve_http_headers(&missing_cfg).await,
            Err(McpError::SecretFile { ref key, .. }) if key == "bearer_token_file"
        ));

        let blank_cfg = HttpServerConfig {
            header_files: BTreeMap::from([(
                "X-Api-Key".to_owned(),
                blank_file.path().to_path_buf(),
            )]),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        assert!(matches!(
            resolve_http_headers(&blank_cfg).await,
            Err(McpError::SecretFile { ref key, .. }) if key == "X-Api-Key"
        ));

        let failing_cmd_cfg = HttpServerConfig {
            auth_command: Some(vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "printf 'leaked-stdout-secret'; printf 'auth denied' >&2; exit 2".to_owned(),
            ]),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        let err = resolve_http_headers(&failing_cmd_cfg)
            .await
            .expect_err("non-zero auth_command should fail");
        match err {
            McpError::AuthCommand { ref reason } => {
                assert!(reason.contains("auth denied"), "got `{reason}`");
                assert!(
                    !reason.contains("leaked-stdout-secret"),
                    "stdout leaked into error: `{reason}`"
                );
            }
            other => panic!("expected AuthCommand error, got {other:?}"),
        }

        let empty_cmd_cfg = HttpServerConfig {
            auth_command: Some(vec![
                "sh".to_owned(),
                "-c".to_owned(),
                r"printf '   \n'".to_owned(),
            ]),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        assert!(matches!(
            resolve_http_headers(&empty_cmd_cfg).await,
            Err(McpError::AuthCommand { .. })
        ));

        let timeout_cmd_cfg = HttpServerConfig {
            auth_command: Some(vec!["sh".to_owned(), "-c".to_owned(), "sleep 5".to_owned()]),
            timeout_ms: Some(100),
            ..test_http_config("https://mcp.example.com/rpc")
        };
        assert!(matches!(
            resolve_http_headers(&timeout_cmd_cfg).await,
            Err(McpError::Timeout { ref method, .. }) if method == "auth_command"
        ));
    }

    #[tokio::test]
    async fn resolve_stdio_env_and_clear_proxy_apply_precedence() {
        let mut token_file = NamedTempFile::new().expect("temp token file");
        writeln!(token_file, "  secret-from-file  ").expect("write token");

        let cfg = StdioServerConfig {
            env: BTreeMap::from([
                ("OVERRIDE_KEY".to_owned(), "from-env".to_owned()),
                (
                    "HTTP_PROXY".to_owned(),
                    "http://explicit-proxy:8080".to_owned(),
                ),
            ]),
            env_files: BTreeMap::from([
                ("FILE_KEY".to_owned(), token_file.path().to_path_buf()),
                (
                    "OVERRIDE_KEY".to_owned(),
                    PathBuf::from("/nonexistent/ignored"),
                ),
            ]),
            clear_proxy: true,
            ..test_stdio_config(CommandSpec::Single("echo".to_owned()))
        };

        let resolved = resolve_stdio_env(&cfg).await.expect("resolve stdio env");
        assert_eq!(
            resolved.get("FILE_KEY").map(String::as_str),
            Some("secret-from-file")
        );
        assert_eq!(
            resolved.get("OVERRIDE_KEY").map(String::as_str),
            Some("from-env")
        );

        let cmd = build_stdio_command("echo", &[], &cfg, resolved);
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.as_std().get_envs().collect();
        for var in PROXY_ENV_VARS {
            if var == "HTTP_PROXY" {
                assert_eq!(
                    envs.get(OsStr::new(var)),
                    Some(&Some(OsStr::new("http://explicit-proxy:8080")))
                );
            } else {
                assert_eq!(
                    envs.get(OsStr::new(var)),
                    Some(&None),
                    "expected `{var}` to be removed"
                );
            }
        }
        assert_eq!(
            envs.get(OsStr::new("FILE_KEY")),
            Some(&Some(OsStr::new("secret-from-file")))
        );
    }

    #[tokio::test]
    async fn stdio_client_ignores_notifications_and_blank_lines() {
        let mock_mcp = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mock_mcp.sh")
            .to_string_lossy()
            .into_owned();
        let noisy_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec![
            "sh".into(),
            mock_mcp,
            "noisy".into(),
        ])));

        let client = McpClient::connect("noisy", &noisy_cfg, None)
            .await
            .expect("noisy server handshake should succeed");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_client_fails_on_premature_eof() {
        let eof_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec![
            "sh".into(),
            "-c".into(),
            "exit 0".into(),
        ])));

        let err = McpClient::connect("eof", &eof_cfg, None)
            .await
            .err()
            .expect("eof should fail");
        assert!(matches!(err, McpError::Initialize { .. }));
    }

    #[tokio::test]
    async fn stdio_client_times_out_on_stalled_server() {
        let timeout_cfg = McpServerConfig::Stdio(StdioServerConfig {
            timeout_ms: Some(50),
            ..test_stdio_config(CommandSpec::List(vec![
                "sh".into(),
                "-c".into(),
                "sleep 5".into(),
            ]))
        });

        let err = McpClient::connect("timeout", &timeout_cfg, None)
            .await
            .err()
            .expect("stalled server should time out");
        assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));
    }

    #[tokio::test]
    async fn drain_child_stderr_skips_blank_bounds_tail_and_caps_oversized_lines() {
        let mut input = String::from("\n   \t  \n");
        for idx in 1..=(MAX_STDERR_TAIL_LINES + 2) {
            _ = writeln!(input, "line {idx}");
        }
        let oversized = format!(
            "{}{}\nafter-oversized\n",
            "x".repeat(MAX_STDERR_LINE_BYTES),
            "y".repeat(64)
        );
        input.push_str(&oversized);

        let (mut writer, reader) = tokio::io::duplex(MAX_STDERR_LINE_BYTES * 2);
        let write_task = tokio::spawn(async move {
            writer
                .write_all(input.as_bytes())
                .await
                .expect("write mock child stderr");
        });

        let tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
            MAX_STDERR_TAIL_LINES,
        )));
        drain_child_stderr(reader, "demo".to_owned(), Arc::clone(&tail)).await;
        write_task.await.expect("writer task");

        let captured: Vec<String> = tail.lock().expect("lock tail").iter().cloned().collect();
        assert_eq!(captured.len(), MAX_STDERR_TAIL_LINES);
        assert_eq!(captured[0], "line 5");
        assert_eq!(captured[MAX_STDERR_TAIL_LINES - 3], "line 12");
        assert_eq!(
            captured[MAX_STDERR_TAIL_LINES - 2].len(),
            MAX_STDERR_LINE_BYTES
        );
        assert!(
            captured[MAX_STDERR_TAIL_LINES - 2]
                .bytes()
                .all(|b| b == b'x')
        );
        assert_eq!(captured[MAX_STDERR_TAIL_LINES - 1], "after-oversized");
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
    fn convert_call_tool_result_uses_structured_content_as_fallback() {
        let detail = json!({"status": "failed", "count": 3});
        let structured_only: CallToolResult = serde_json::from_value(json!({
            "content": [],
            "structuredContent": detail,
            "isError": true
        }))
        .expect("parse structured-only result");
        let with_text: CallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": "summary"}],
            "structuredContent": {"status": "ok"}
        }))
        .expect("parse result with both content and structuredContent");

        let mapped = convert_call_tool_result(structured_only);
        let mapped_with_text = convert_call_tool_result(with_text);

        assert_eq!(
            serde_json::from_str::<Value>(&mapped.content).unwrap(),
            detail
        );
        assert!(mapped.is_error);
        assert_eq!(mapped_with_text.content, "summary");
    }

    #[test]
    fn build_mcp_display_selects_code_text_or_none() {
        let cases = [
            (
                "valid_json",
                r#"{"a":1,"b":[2,3]}"#,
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
