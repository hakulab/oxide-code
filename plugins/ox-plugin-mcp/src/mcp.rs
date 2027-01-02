//! MCP client adapter backed by `rmcp` over stdio and Streamable HTTP transports.

mod convert;
mod http;
mod reconnect;
mod stdio;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use rmcp::ClientHandler;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ErrorCode, GetPromptRequestParams,
    Implementation, PaginatedRequestParams,
};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
pub(in crate::mcp) use self::convert::build_mcp_display;
pub(in crate::mcp) use self::convert::{convert_call_tool_result, convert_get_prompt_result};
#[cfg(test)]
pub(in crate::mcp) use self::http::resolve_http_headers;
pub(crate) use self::http::{build_http_client, run_auth_command};
pub(in crate::mcp) use self::reconnect::ReconnectPolicy;
use self::reconnect::http_diagnostic_hint;
pub(crate) use self::reconnect::is_transient_mcp_error;
pub(crate) use self::stdio::format_stderr_suffix;
use self::stdio::{AbortOnDrop, StderrTail, snapshot_stderr_tail};
#[cfg(test)]
pub(in crate::mcp) use self::stdio::{
    MAX_STDERR_LINE_BYTES, MAX_STDERR_TAIL_LINES, PROXY_ENV_VARS, build_stdio_command,
    drain_child_stderr, resolve_stdio_env,
};
use crate::auth::token_store::TokenStore;
use crate::config::McpServerConfig;
use crate::protocol::{
    PluginCommand, PluginCommandArg, PluginCommandOutput, ToolCallResult, ToolDefinition,
    qualify_command_name, qualify_tool_name,
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Failed to resolve an environment variable from `env_commands`.
    #[error("MCP env_commands failed for `{key}`: {reason}")]
    EnvCommand {
        /// Environment variable name.
        key: String,
        /// Failure detail (never includes command stdout or stderr).
        reason: String,
    },
    /// Upstream MCP server requires interactive user authentication before it can connect.
    #[error("{message}")]
    AuthRequired {
        /// Server identifier.
        server: String,
        /// Actionable message instructing the user how to authenticate.
        message: String,
    },
    /// MCP session initialization failed.
    #[error(
        "MCP initialize failed: {source}{}{}",
        format_stderr_suffix(.stderr_tail.as_deref()),
        format_hint_suffix(.hint.as_deref())
    )]
    Initialize {
        /// Underlying initialization error.
        source: Box<ClientInitializeError>,
        /// Recent child stderr lines captured before failure, if any.
        stderr_tail: Option<String>,
        /// Actionable diagnostic hint for HTTP connection failures, if any.
        hint: Option<String>,
    },
    /// Upstream MCP service request failed.
    #[error(
        "MCP request failed: {source}{}",
        format_hint_suffix(.hint.as_deref())
    )]
    Service {
        /// Underlying service error.
        source: Box<ServiceError>,
        /// Actionable diagnostic hint for HTTP request failures, if any.
        hint: Option<String>,
    },
    /// Tool arguments were neither a JSON object nor null.
    #[error("MCP tool arguments must be a JSON object")]
    InvalidToolArguments,
    /// Paginated listing exceeded the configured maximum number of pages.
    #[error("MCP server `{server}` exceeded pagination limit for `{method}` ({max_pages} pages)")]
    PaginationLimitExceeded {
        /// Server identifier.
        server: String,
        /// Paginated MCP method name.
        method: &'static str,
        /// Configured page cap.
        max_pages: usize,
    },
    /// Paginated listing returned a `nextCursor` that was already seen.
    #[error(
        "MCP server `{server}` returned repeated nextCursor `{cursor}` for `{method}` on page {page}"
    )]
    PaginationCycle {
        /// Server identifier.
        server: String,
        /// Paginated MCP method name.
        method: &'static str,
        /// Repeated pagination cursor.
        cursor: String,
        /// 1-based page number where the repeated cursor was observed.
        page: usize,
    },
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
    /// The operation was cancelled before completion.
    #[error("MCP operation cancelled")]
    Cancelled,
}

/// Returns the standard actionable message shown when an OAuth MCP server requires login.
pub(crate) fn auth_required_message(server: &str) -> String {
    format!("Authentication required. Run /mcp auth {server} (or ox mcp auth {server}).")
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
    server_name: String,
    timeout: Duration,
    max_list_pages: usize,
    is_http: bool,
    has_extra_ca_certs: bool,
    stderr_tail: Option<StderrTail>,
    _stderr_task: Option<AbortOnDrop>,
}

impl McpClient {
    /// Connects to an MCP server, runs the `initialize` handshake, and returns the live client.
    #[cfg(test)]
    pub(crate) async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        startup_timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        Self::connect_with_token_store(server_name, config, startup_timeout, None, cancel).await
    }

    /// Connects to an MCP server using an optional explicit [`TokenStore`] override.
    pub(crate) async fn connect_with_token_store(
        server_name: &str,
        config: &McpServerConfig,
        startup_timeout: Option<Duration>,
        token_store: Option<TokenStore>,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        match config {
            McpServerConfig::Stdio(stdio) => {
                Self::connect_stdio(server_name, stdio, startup_timeout, cancel).await
            }
            McpServerConfig::Http(http) => {
                Self::connect_http_with_policy(
                    server_name,
                    http,
                    startup_timeout,
                    ReconnectPolicy::default(),
                    token_store,
                    cancel,
                )
                .await
            }
        }
    }

    /// Returns `true` when this client uses Streamable HTTP transport.
    pub(crate) const fn is_http(&self) -> bool {
        self.is_http
    }

    /// Returns `true` when the underlying MCP transport has closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.service.is_closed()
    }

    /// Returns the recent non-empty stderr lines captured from a stdio MCP child process, if any.
    pub(crate) fn stderr_tail(&self) -> Option<String> {
        self.stderr_tail.as_deref().and_then(snapshot_stderr_tail)
    }

    /// Discovers tools from the server via `tools/list` and namespaces them under this server's
    /// configured name.
    ///
    /// Returns an empty list if the server does not implement `tools/list` (`-32601`).
    pub(crate) async fn list_tools(
        &self,
        deferred: bool,
        subagent_only: bool,
        timeout: Option<Duration>,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let tools = self
            .collect_paginated("tools/list", timeout, |params| async move {
                let result = self.service.list_tools(params).await?;
                Ok((result.tools, result.next_cursor))
            })
            .await?;

        Ok(tools
            .into_iter()
            .map(|tool| {
                let read_only = tool
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
                    .unwrap_or(false);
                ToolDefinition {
                    name: qualify_tool_name(&self.server_name, &tool.name),
                    description: tool.description.map(Cow::into_owned).unwrap_or_default(),
                    input_schema: Value::Object((*tool.input_schema).clone()),
                    deferred,
                    read_only,
                    parallel_safe: read_only,
                    backgroundable: false,
                    subagent_only,
                    display_arg: None,
                }
            })
            .collect())
    }

    /// Invokes a tool on the server via `tools/call` and maps its result to `ToolCallResult`.
    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<ToolCallResult, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let args = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => return Err(McpError::InvalidToolArguments),
        };
        let params = CallToolRequestParams::new(name.to_owned()).with_arguments(args);
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            res = with_timeout(self.timeout, "tools/call", self.service.call_tool(params)) => res,
        }?
        .map_err(|err| self.service_error(err))?;
        Ok(convert_call_tool_result(result))
    }

    /// Discovers prompts via `prompts/list` and namespaces them as `<server>:<prompt>`.
    ///
    /// Returns an empty list if the server did not advertise `capabilities.prompts` or does not
    /// implement `prompts/list` (`-32601`).
    pub(crate) async fn list_prompts(
        &self,
        timeout: Option<Duration>,
    ) -> Result<Vec<PluginCommand>, McpError> {
        if !self.supports_prompts() {
            return Ok(Vec::new());
        }

        let prompts = self
            .collect_paginated("prompts/list", timeout, |params| async move {
                let result = self.service.list_prompts(params).await?;
                Ok((result.prompts, result.next_cursor))
            })
            .await?;

        Ok(prompts
            .into_iter()
            .map(|prompt| PluginCommand {
                name: qualify_command_name(&self.server_name, &prompt.name),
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
                inline_trigger: None,
            })
            .collect())
    }

    /// Renders a prompt on the server via `prompts/get` and flattens its messages into text.
    pub(crate) async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<PluginCommandOutput, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let args: Map<String, Value> = arguments
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        let params = GetPromptRequestParams::new(name.to_owned()).with_arguments(args);
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(McpError::Cancelled),
            res = with_timeout(self.timeout, "prompts/get", self.service.get_prompt(params)) => res,
        }?
        .map_err(|err| self.service_error(err))?;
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

    /// Shuts down a shared [`Arc<McpClient>`] only when no other clones remain, letting healthy
    /// in-flight sibling calls finish before the underlying service drops.
    pub(crate) async fn shutdown_if_unique(self: Arc<Self>) {
        if let Ok(client) = Arc::try_unwrap(self) {
            client.shutdown().await;
        }
    }

    async fn collect_paginated<T, Fut, Fetch>(
        &self,
        method: &'static str,
        timeout: Option<Duration>,
        mut fetch_page: Fetch,
    ) -> Result<Vec<T>, McpError>
    where
        Fut: Future<Output = Result<(Vec<T>, Option<String>), ServiceError>>,
        Fetch: FnMut(Option<PaginatedRequestParams>) -> Fut,
    {
        with_timeout(timeout.unwrap_or(self.timeout), method, async {
            let mut items = Vec::new();
            let mut cursor: Option<String> = None;
            let mut seen_cursors = HashSet::new();
            let mut pages = 0usize;

            loop {
                pages += 1;
                let params = cursor
                    .take()
                    .map(|value| PaginatedRequestParams::default().with_cursor(Some(value)));

                let (page_items, next_cursor) = match fetch_page(params).await {
                    Ok(page) => page,

                    Err(ServiceError::McpError(err))
                        if pages == 1 && err.code == ErrorCode::METHOD_NOT_FOUND =>
                    {
                        return Ok(Vec::new());
                    }

                    Err(err) => return Err(self.service_error(err)),
                };

                items.extend(page_items);

                let Some(next) = next_cursor else {
                    break;
                };

                if !seen_cursors.insert(next.clone()) {
                    return Err(McpError::PaginationCycle {
                        server: self.server_name.clone(),
                        method,
                        cursor: next,
                        page: pages,
                    });
                }

                if pages >= self.max_list_pages {
                    return Err(McpError::PaginationLimitExceeded {
                        server: self.server_name.clone(),
                        method,
                        max_pages: self.max_list_pages,
                    });
                }

                cursor = Some(next);
            }

            Ok(items)
        })
        .await?
    }

    fn service_error(&self, err: ServiceError) -> McpError {
        let mut mcp_err = McpError::Service {
            source: Box::new(err),
            hint: None,
        };
        if self.is_http {
            let hint = http_diagnostic_hint(&mcp_err, &self.server_name, self.has_extra_ca_certs);
            if let McpError::Service { hint: slot, .. } = &mut mcp_err {
                *slot = hint;
            }
        }
        mcp_err
    }

    fn supports_prompts(&self) -> bool {
        self.service
            .peer_info()
            .is_some_and(|info| info.capabilities.prompts.is_some())
    }
}

pub(crate) const MAX_SECRET_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;

pub(crate) async fn run_secret_command<F>(
    command: &[String],
    timeout: Duration,
    timeout_method: &str,
    cancel: &CancellationToken,
    map_error: F,
) -> Result<String, McpError>
where
    F: Fn(String) -> McpError,
{
    if cancel.is_cancelled() {
        return Err(McpError::Cancelled);
    }

    let Some((program, args)) = command.split_first() else {
        return Err(map_error("command must not be empty".to_owned()));
    };
    if program.trim().is_empty() {
        return Err(map_error("command executable must not be empty".to_owned()));
    }

    let mut process = Command::new(program);
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = ProcessGroupChild::spawn(&mut process)
        .map_err(|err| map_error(format!("failed to spawn `{program}`: {err}")))?;

    let output = match child
        .wait_with_bounded_output(
            None,
            Some(timeout),
            Some(cancel),
            MAX_SECRET_COMMAND_OUTPUT_BYTES + 1,
        )
        .await
        .map_err(|err| map_error(format!("failed to wait for `{program}`: {err}")))?
    {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut => {
            return Err(McpError::Timeout {
                method: timeout_method.to_owned(),
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                stderr_tail: None,
            });
        }
        ProcessOutput::Cancelled => return Err(McpError::Cancelled),
    };

    if !output.status.success() {
        let status = output.status;
        return Err(map_error(format!("`{program}` exited with {status}")));
    }

    if output.stdout.len() > MAX_SECRET_COMMAND_OUTPUT_BYTES {
        return Err(map_error(format!(
            "`{program}` stdout exceeded {MAX_SECRET_COMMAND_OUTPUT_BYTES} byte limit"
        )));
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| map_error(format!("`{program}` produced non-UTF-8 output")))?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(map_error(format!("`{program}` produced empty output")));
    }
    Ok(trimmed.to_owned())
}

pub(crate) async fn read_secret_file(key: &str, path: &Path) -> Result<String, McpError> {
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

fn format_hint_suffix(hint: Option<&str>) -> String {
    match hint {
        Some(text) if !text.is_empty() => format!(" ({text})"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests;
