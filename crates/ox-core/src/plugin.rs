//! Long-lived stdio JSON-RPC 2.0 plugin host and tool bridge.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::hooks::{
    HookErrorPolicy, HookEvent, HookInput, HookSpecificOutput, PermissionDecision,
    matches_tool_matcher,
};
use crate::message::ToolSpec;
use crate::prompt::PromptSection;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

/// Plugin protocol version negotiated during `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default RPC request timeout for a plugin process (30 seconds).
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 30_000;

/// JSON-RPC 2.0 standard error code for an unknown method.
pub const RPC_METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC 2.0 standard error code for invalid method parameters.
pub const RPC_INVALID_PARAMS: i64 = -32602;

/// Standardized host callback method for structured plugin log messages.
pub const HOST_METHOD_LOG: &str = "host/log";

/// Standardized host callback method for requesting a tool permission decision.
pub const HOST_METHOD_ASK_PERMISSION: &str = "host/ask_permission";

/// Standardized host callback method for invoking a registered host tool.
pub const HOST_METHOD_INVOKE_TOOL: &str = "host/invoke_tool";

/// Standardized host callback method for running a model completion through the host.
pub const HOST_METHOD_COMPLETE: &str = "host/complete";

/// Tool declaration advertised by a plugin manifest.
pub type ToolDefinition = ToolSpec;

/// Configuration for a single long-lived stdio JSON-RPC plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Human-readable plugin name.
    pub name: String,
    /// Executable and arguments used to launch the plugin process.
    pub command: Vec<String>,
    /// Optional per-request timeout in milliseconds (defaults to [`DEFAULT_PLUGIN_TIMEOUT_MS`]).
    pub timeout_ms: Option<u64>,
    /// Additional environment variables passed to the plugin process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional plugin-specific configuration forwarded verbatim in `initialize`.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
}

impl PluginConfig {
    /// Returns the effective RPC timeout duration for this plugin.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_PLUGIN_TIMEOUT_MS))
    }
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

/// Slash command advertised by a plugin in its [`PluginManifest`] or via `command/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommand {
    /// Command name (without leading slash).
    pub name: String,
    /// Short description shown in command palettes or help output.
    pub description: String,
    /// Optional default keybinding hint.
    #[serde(default)]
    pub default_keybinding: Option<String>,
    /// Optional argument declarations accepted by `command/invoke`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PluginCommandArg>,
}

/// Rendered output returned by a plugin in response to `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandOutput {
    /// Rendered prompt or text returned by the command.
    pub content: String,
    /// Optional short description of the rendered command output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Lifecycle hook subscription advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHookSubscription {
    /// Lifecycle event that triggers this hook.
    pub event: HookEvent,
    /// Optional tool name filter (exact name or `*` glob, such as `mcp__*`) for tool events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Error handling policy for blocking-capable events (defaults to [`HookErrorPolicy::Allow`]).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
}

impl PluginHookSubscription {
    /// Returns `true` when this subscription applies to `event` and optional `tool_name`.
    pub fn matches(&self, event: HookEvent, tool_name: Option<&str>) -> bool {
        self.event == event && matches_tool_matcher(self.matcher.as_deref(), tool_name)
    }
}

/// Result returned by a plugin in response to `hook/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHookResult {
    /// When `true`, blocks the operation with [`Self::reason`].
    #[serde(default)]
    pub block: bool,
    /// Optional human-readable reason when [`Self::block`] is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional system message injected when the hook allows the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
    /// Optional structured hook output for input mutation, context, or permission decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<HookSpecificOutput>,
}

/// Parameters sent to a plugin when querying dynamic system prompt sections via `prompt/sections`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSectionsParams {
    /// Optional working directory for the current session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Capabilities and metadata returned by a plugin in response to `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Plugin identifier.
    pub name: String,
    /// Semantic version string reported by the plugin.
    pub version: String,
    /// Tools provided by the plugin.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Commands provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
    /// Lifecycle hooks subscribed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<PluginHookSubscription>,
    /// Static system prompt sections contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_sections: Vec<PromptSection>,
}

/// JSON-RPC 2.0 error object returned by host callbacks or plugins.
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

    /// Constructs a standard `-32602` invalid-params error.
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(RPC_INVALID_PARAMS, message)
    }
}

/// Log severity for standardized `host/log` callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostLogLevel {
    /// Very fine-grained diagnostic trace output.
    Trace,
    /// Diagnostic debug output.
    Debug,
    /// Informational message.
    Info,
    /// Recoverable warning.
    Warn,
    /// Error condition.
    Error,
}

/// Parameters for the standardized `host/log` callback request or notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLogParams {
    /// Severity level of the log entry.
    pub level: HostLogLevel,
    /// Human-readable log message.
    pub message: String,
    /// Optional subsystem or module target name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Parameters for the standardized `host/ask_permission` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAskPermissionParams {
    /// Name of the tool requesting permission.
    pub tool_name: String,
    /// Tool arguments being evaluated.
    pub arguments: Value,
    /// Optional human-readable reason for the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result returned by the host for a `host/ask_permission` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAskPermissionResult {
    /// Permission decision rendered by the host.
    pub decision: PermissionDecision,
    /// Optional human-readable explanation for the decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parameters for the standardized `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInvokeToolParams {
    /// Name of the registered host tool to invoke.
    pub name: String,
    /// JSON arguments passed to the tool.
    pub arguments: Value,
}

/// Result returned by the host for a `host/invoke_tool` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInvokeToolResult {
    /// Text output returned by the tool.
    pub content: String,
    /// Whether the tool reported an error.
    #[serde(default)]
    pub is_error: bool,
}

/// Parameters for the standardized `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompleteParams {
    /// User prompt sent to the model.
    pub prompt: String,
    /// Optional system prompt override for the completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Optional maximum output token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// Result returned by the host for a `host/complete` callback request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompleteResult {
    /// Text generated by the model.
    pub content: String,
}

/// Parsed standardized plugin-to-host callback request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRequest {
    /// Structured log message (`host/log`).
    Log(HostLogParams),
    /// Tool permission check (`host/ask_permission`).
    AskPermission(HostAskPermissionParams),
    /// Host tool invocation (`host/invoke_tool`).
    InvokeTool(HostInvokeToolParams),
    /// Host model completion (`host/complete`).
    Complete(HostCompleteParams),
}

impl HostRequest {
    /// Parses a standardized `host/*` callback method and JSON params.
    ///
    /// Returns `Ok(None)` for methods outside the standardized `host/*` set, or `Err(RpcError)`
    /// with [`RPC_INVALID_PARAMS`] when a known method receives invalid params.
    pub fn parse(method: &str, params: Value) -> Result<Option<Self>, RpcError> {
        match method {
            HOST_METHOD_LOG => serde_json::from_value(params)
                .map(|parsed| Some(Self::Log(parsed)))
                .map_err(|err| {
                    RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
                }),

            HOST_METHOD_ASK_PERMISSION => serde_json::from_value(params)
                .map(|parsed| Some(Self::AskPermission(parsed)))
                .map_err(|err| {
                    RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
                }),

            HOST_METHOD_INVOKE_TOOL => serde_json::from_value(params)
                .map(|parsed| Some(Self::InvokeTool(parsed)))
                .map_err(|err| {
                    RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
                }),

            HOST_METHOD_COMPLETE => serde_json::from_value(params)
                .map(|parsed| Some(Self::Complete(parsed)))
                .map_err(|err| {
                    RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
                }),

            _ => Ok(None),
        }
    }
}

/// Errors produced while spawning or communicating with a plugin process.
#[derive(Debug, Error)]
pub enum PluginError {
    /// `PluginConfig::command` was empty.
    #[error("plugin command must contain at least an executable name")]
    EmptyCommand,
    /// Failed to spawn the plugin subprocess.
    #[error("failed to spawn plugin `{program}`: {source}")]
    Spawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// I/O error on plugin stdin or stdout.
    #[error("plugin I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization error.
    #[error("plugin JSON error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Malformed or unexpected JSON-RPC message.
    #[error("plugin protocol error: {0}")]
    Protocol(String),
    /// JSON-RPC error response returned by the plugin.
    #[error("plugin RPC error ({code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// Plugin did not respond before the configured timeout elapsed.
    #[error("plugin request timed out after {0} ms")]
    Timeout(u64),
    /// Plugin closed stdout before replying to an in-flight request.
    #[error("plugin process closed connection unexpectedly")]
    Closed,
}

/// Host-side handler for bidirectional JSON-RPC requests initiated by a plugin.
#[async_trait]
pub trait HostCallback: Send + Sync {
    /// Handles a plugin-initiated JSON-RPC request such as `host/log`, `host/ask_permission`,
    /// `host/invoke_tool`, `host/complete`, `ui/select`, `ui/confirm`, `ui/input`, `ui/notify`, or
    /// `session/list`.
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError>;

    /// Handles a plugin-initiated JSON-RPC notification (a message with `method` and no `id`).
    async fn handle_notification(&self, _method: &str, _params: Value) {}
}

/// Default [`HostCallback`] that rejects every plugin-initiated request with `-32601`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHostCallback;

#[async_trait]
impl HostCallback for NoopHostCallback {
    async fn handle_request(&self, method: &str, _params: Value) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }
}

struct PluginTransport {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    poisoned: bool,
}

/// Long-lived bidirectional NDJSON JSON-RPC 2.0 client for a single plugin subprocess.
pub struct PluginClient {
    manifest: PluginManifest,
    timeout: Duration,
    callback: Arc<dyn HostCallback>,
    next_id: AtomicU64,
    transport: Mutex<PluginTransport>,
}

impl fmt::Debug for PluginClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginClient")
            .field("manifest", &self.manifest)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl PluginClient {
    /// Spawns a plugin subprocess and completes the `initialize` handshake.
    pub async fn spawn(
        config: &PluginConfig,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError> {
        let (program, args) = config
            .command
            .split_first()
            .ok_or(PluginError::EmptyCommand)?;

        let mut child = Command::new(program)
            .args(args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| PluginError::Spawn {
                program: program.clone(),
                source,
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Protocol("failed to capture plugin stdout".into()))?;

        let mut transport = PluginTransport {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            poisoned: false,
        };
        let timeout = config.timeout();

        let plugin_config = if config.config.is_null() {
            json!({})
        } else {
            config.config.clone()
        };

        let init_result = send_request_locked(
            &mut transport,
            callback.as_ref(),
            1,
            "initialize",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "config": plugin_config,
            }),
            timeout,
        )
        .await?;
        let manifest: PluginManifest = serde_json::from_value(init_result)?;

        Ok(Self {
            manifest,
            timeout,
            callback,
            next_id: AtomicU64::new(2),
            transport: Mutex::new(transport),
        })
    }

    /// Returns the [`PluginManifest`] advertised by the plugin during `initialize`.
    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    /// Invokes a plugin tool via `tool/call`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolOutput, PluginError> {
        let result = self
            .request(
                "tool/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        let parsed: ToolCallResult = serde_json::from_value(result)?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
        })
    }

    /// Invokes a plugin command via `command/execute`.
    pub async fn execute_command(&self, name: &str, args: &str) -> Result<Value, PluginError> {
        self.request(
            "command/execute",
            json!({
                "name": name,
                "args": args,
            }),
        )
        .await
    }

    /// Queries the plugin's current slash commands via optional `command/list`.
    ///
    /// If the plugin does not implement `command/list` (returns `-32601`), falls back to the static
    /// commands advertised in [`PluginManifest::commands`].
    pub async fn list_commands(&self) -> Result<Vec<PluginCommand>, PluginError> {
        match self.request("command/list", json!({})).await {
            Ok(result) => {
                let parsed: CommandListResult = serde_json::from_value(result)?;
                Ok(parsed.commands)
            }

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(self.manifest.commands.clone()),

            Err(err) => Err(err),
        }
    }

    /// Invokes a plugin slash command with named arguments via `command/invoke`.
    pub async fn invoke_command(
        &self,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<PluginCommandOutput, PluginError> {
        let result = self
            .request(
                "command/invoke",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Invokes a subscribed lifecycle hook via `hook/invoke`.
    pub async fn invoke_hook(&self, input: &HookInput) -> Result<PluginHookResult, PluginError> {
        let params = serde_json::to_value(input)?;
        let result = self.request("hook/invoke", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Queries the plugin's dynamic system prompt sections via optional `prompt/sections`.
    ///
    /// If the plugin does not implement `prompt/sections` (returns `-32601`), falls back to the
    /// static sections advertised in [`PluginManifest::prompt_sections`].
    pub async fn prompt_sections(
        &self,
        params: &PromptSectionsParams,
    ) -> Result<Vec<PromptSection>, PluginError> {
        let raw_params = serde_json::to_value(params)?;
        match self.request("prompt/sections", raw_params).await {
            Ok(result) => {
                let parsed: PromptSectionsResult = serde_json::from_value(result)?;
                Ok(parsed.sections)
            }

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(self.manifest.prompt_sections.clone()),

            Err(err) => Err(err),
        }
    }

    /// Sends a graceful `shutdown` request to the plugin.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        let _: Value = self.request("shutdown", json!({})).await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut transport = self.transport.lock().await;
        send_request_locked(
            &mut transport,
            self.callback.as_ref(),
            id,
            method,
            params,
            self.timeout,
        )
        .await
    }
}

/// [`Tool`] adapter backed by a remote tool hosted in a [`PluginClient`].
pub struct PluginTool {
    client: Arc<PluginClient>,
    spec: ToolDefinition,
}

impl PluginTool {
    /// Creates a new [`PluginTool`] delegating `spec` to `client`.
    pub fn new(client: Arc<PluginClient>, spec: ToolDefinition) -> Self {
        Self { client, spec }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        self.client
            .call_tool(&self.spec.name, args)
            .await
            .map_err(|err| match err {
                PluginError::Timeout(ms) => ToolError::Timeout(ms.div_ceil(1000)),

                PluginError::Io(io_err) => ToolError::Io(io_err),

                other => ToolError::PreconditionFailed(other.to_string()),
            })
    }
}

/// Registers every tool declared in `client.manifest().tools` into `registry`.
pub fn register_plugin_tools(registry: &mut ToolRegistry, client: &Arc<PluginClient>) {
    for spec in &client.manifest().tools {
        registry.register(Arc::new(PluginTool::new(Arc::clone(client), spec.clone())));
    }
}

#[derive(Debug, Deserialize)]
struct ToolCallResult {
    content: String,
    #[serde(default)]
    is_error: bool,
}

#[derive(Debug, Deserialize)]
struct CommandListResult {
    #[serde(default)]
    commands: Vec<PluginCommand>,
}

#[derive(Debug, Deserialize)]
struct PromptSectionsResult {
    #[serde(default)]
    sections: Vec<PromptSection>,
}

async fn write_ndjson(stdin: &mut ChildStdin, payload: &Value) -> Result<(), PluginError> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await?;
    Ok(())
}

async fn send_request_locked(
    transport: &mut PluginTransport,
    callback: &dyn HostCallback,
    id: u64,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, PluginError> {
    if transport.poisoned {
        return Err(PluginError::Closed);
    }

    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let expected_id = json!(id);
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);

    let timed = tokio::time::timeout(timeout, async {
        write_ndjson(&mut transport.stdin, &request).await?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = transport.stdout.read_line(&mut line).await?;
            if n == 0 {
                return Err(PluginError::Closed);
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let msg: Value = serde_json::from_str(trimmed)?;

            // Plugin-initiated request or notification
            if let Some(req_method) = msg.get("method").and_then(Value::as_str) {
                let req_params = msg.get("params").cloned().unwrap_or(Value::Null);
                if let Some(req_id) = msg.get("id").cloned() {
                    let reply = match callback.handle_request(req_method, req_params).await {
                        Ok(result) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result,
                        }),

                        Err(error) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": error,
                        }),
                    };
                    write_ndjson(&mut transport.stdin, &reply).await?;
                } else {
                    callback.handle_notification(req_method, req_params).await;
                }
                continue;
            }

            // Response to our pending request
            let resp_id = msg.get("id").ok_or_else(|| {
                PluginError::Protocol("JSON-RPC message missing both `method` and `id`".into())
            })?;
            if resp_id != &expected_id {
                return Err(PluginError::Protocol(format!(
                    "mismatched response id: expected {expected_id}, got {resp_id}"
                )));
            }

            if let Some(err_val) = msg.get("error") {
                let rpc_err: RpcError = serde_json::from_value(err_val.clone())?;
                return Err(PluginError::Rpc {
                    code: rpc_err.code,
                    message: rpc_err.message,
                });
            }

            return msg
                .get("result")
                .cloned()
                .ok_or_else(|| PluginError::Protocol("JSON-RPC response missing `result`".into()));
        }
    })
    .await;

    if let Ok(result) = timed {
        result
    } else {
        transport.poisoned = true;
        Err(PluginError::Timeout(timeout_ms))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use indoc::{formatdoc, indoc};
    use tempfile::tempdir;

    use super::*;

    fn shell_plugin_config(name: &str, script: &str, timeout_ms: Option<u64>) -> PluginConfig {
        PluginConfig {
            name: name.into(),
            command: vec!["sh".into(), "-c".into(), script.into()],
            timeout_ms,
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }

    struct RecordingCallback {
        calls: StdMutex<Vec<(String, Value)>>,
    }

    impl RecordingCallback {
        fn new() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HostCallback for RecordingCallback {
        async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            match method {
                "ui/confirm" => Ok(json!({ "confirmed": true })),

                _ => Err(RpcError::method_not_found(method)),
            }
        }
    }

    #[test]
    fn plugin_config_timeout_uses_default_and_override() {
        let default_cfg = shell_plugin_config("default", "exit 0", None);
        assert_eq!(
            default_cfg.timeout(),
            Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)
        );

        let custom_cfg = shell_plugin_config("custom", "exit 0", Some(250));
        assert_eq!(custom_cfg.timeout(), Duration::from_millis(250));
    }

    #[tokio::test]
    async fn noop_host_callback_returns_method_not_found() {
        let err = NoopHostCallback
            .handle_request("ui/select", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err.code, RPC_METHOD_NOT_FOUND);
        assert!(err.message.contains("ui/select"));
    }

    #[tokio::test]
    async fn spawn_initialize_call_tool_execute_command_and_shutdown() {
        let script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"demo","version":"0.1.0","tools":[{"name":"echo_tool","description":"Echo input","input_schema":{"type":"object"}}],"commands":[{"name":"hello","description":"Say hello","default_keybinding":"ctrl+h"}]}}\n'
                  ;;
                *'"method":"tool/call"'*)
                  printf '{"jsonrpc":"2.0","id":2,"result":{"content":"tool ok","is_error":false}}\n'
                  ;;
                *'"method":"command/execute"'*)
                  printf '{"jsonrpc":"2.0","id":3,"result":{"status":"ran","env":"%s"}}\n' "$PLUGIN_TEST_ENV"
                  ;;
                *'"method":"shutdown"'*)
                  printf '{"jsonrpc":"2.0","id":4,"result":{}}\n'
                  exit 0
                  ;;
              esac
            done
        "#};
        let mut cfg = shell_plugin_config("demo", script, Some(5_000));
        cfg.env.insert("PLUGIN_TEST_ENV".into(), "from-env".into());

        let client = PluginClient::spawn(&cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        assert_eq!(client.manifest().name, "demo");
        assert_eq!(client.manifest().version, "0.1.0");
        assert_eq!(client.manifest().tools.len(), 1);
        assert_eq!(client.manifest().commands.len(), 1);
        assert_eq!(
            client.manifest().commands[0].default_keybinding.as_deref(),
            Some("ctrl+h")
        );

        let tool_out = client
            .call_tool("echo_tool", json!({ "msg": "hi" }))
            .await
            .unwrap();
        assert_eq!(tool_out, ToolOutput::ok("tool ok"));

        let cmd_out = client.execute_command("hello", "world").await.unwrap();
        assert_eq!(cmd_out, json!({ "status": "ran", "env": "from-env" }));

        client.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn list_commands_and_invoke_command_with_fallback() {
        let dynamic_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"prompts","version":"0.1.0","commands":[{"name":"srv:old","description":"Old"}]}}\n'
                  ;;
                *'"method":"command/list"'*)
                  printf '{"jsonrpc":"2.0","id":2,"result":{"commands":[{"name":"srv:review","description":"Review PR","arguments":[{"name":"pr","description":"PR number","required":true}]}]}}\n'
                  ;;
                *'"method":"command/invoke"'*)
                  printf '{"jsonrpc":"2.0","id":3,"result":{"content":"Review PR #42","description":"Review PR"}}\n'
                  ;;
              esac
            done
        "#};
        let cfg = shell_plugin_config("prompts", dynamic_script, Some(5_000));
        let client = PluginClient::spawn(&cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();

        let cmds = client.list_commands().await.unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "srv:review");
        assert_eq!(cmds[0].arguments.len(), 1);
        assert!(cmds[0].arguments[0].required);

        let mut args = BTreeMap::new();
        args.insert("pr".into(), "42".into());
        let output = client.invoke_command("srv:review", args).await.unwrap();
        assert_eq!(
            output,
            PluginCommandOutput {
                content: "Review PR #42".into(),
                description: Some("Review PR".into()),
            }
        );

        // Fallback to manifest commands when plugin does not implement command/list (-32601).
        let static_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"static","version":"0.1.0","commands":[{"name":"hello","description":"Say hello"}]}}\n'
                  ;;
                *'"method":"command/list"'*)
                  printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"method not found"}}\n'
                  ;;
              esac
            done
        "#};
        let static_cfg = shell_plugin_config("static", static_script, Some(5_000));
        let static_client = PluginClient::spawn(&static_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        let fallback_cmds = static_client.list_commands().await.unwrap();
        assert_eq!(fallback_cmds.len(), 1);
        assert_eq!(fallback_cmds[0].name, "hello");

        // Non--32601 RPC errors from command/list propagate instead of falling back.
        let error_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"broken","version":"0.1.0","commands":[{"name":"hello","description":"Say hello"}]}}\n'
                  ;;
                *'"method":"command/list"'*)
                  printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"internal failure"}}\n'
                  ;;
              esac
            done
        "#};
        let error_cfg = shell_plugin_config("broken", error_script, Some(5_000));
        let error_client = PluginClient::spawn(&error_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        let err = error_client.list_commands().await.unwrap_err();
        assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
    }

    #[tokio::test]
    async fn bidirectional_host_callback_during_tool_call() {
        let script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"cb","version":"0.1.0"}}\n'
                  ;;
                *'"method":"tool/call"'*)
                  printf '{"jsonrpc":"2.0","id":"cb-1","method":"ui/confirm","params":{"prompt":"proceed?"}}\n'
                  IFS= read -r cb_reply
                  printf '{"jsonrpc":"2.0","id":"cb-2","method":"ui/unknown","params":{}}\n'
                  IFS= read -r err_reply
                  printf '{"jsonrpc":"2.0","method":"log/notify","params":{"msg":"ignored"}}\n'
                  case "$cb_reply:$err_reply" in
                    *'"confirmed":true'*'-32601'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"content":"confirmed","is_error":false}}\n'
                      ;;
                    *)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"content":"unexpected","is_error":true}}\n'
                      ;;
                  esac
                  ;;
              esac
            done
        "#};
        let cfg = shell_plugin_config("cb", script, Some(5_000));
        let callback = Arc::new(RecordingCallback::new());
        let client = PluginClient::spawn(&cfg, callback.clone()).await.unwrap();

        let out = client.call_tool("ask", json!({})).await.unwrap();
        assert_eq!(out, ToolOutput::ok("confirmed"));

        let calls = callback.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "ui/confirm");
        assert_eq!(calls[0].1, json!({ "prompt": "proceed?" }));
        assert_eq!(calls[1].0, "ui/unknown");
    }

    #[tokio::test]
    async fn plugin_tool_registers_and_executes_via_tool_registry() {
        let script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"tools","version":"0.1.0","tools":[{"name":"greet","description":"Greet user","input_schema":{"type":"object"}}]}}\n'
                  ;;
                *'"method":"tool/call"'*)
                  printf '{"jsonrpc":"2.0","id":2,"result":{"content":"hello from plugin"}}\n'
                  ;;
              esac
            done
        "#};
        let cfg = shell_plugin_config("tools", script, Some(5_000));
        let client = Arc::new(
            PluginClient::spawn(&cfg, Arc::new(NoopHostCallback))
                .await
                .unwrap(),
        );

        let mut registry = ToolRegistry::new();
        register_plugin_tools(&mut registry, &client);
        assert!(registry.get("greet").is_some());

        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = registry
            .execute(&ctx, "greet", json!({ "name": "ox" }))
            .await
            .unwrap();
        assert_eq!(out, ToolOutput::ok("hello from plugin"));
    }

    #[tokio::test]
    async fn error_paths_empty_command_spawn_rpc_json_eof_and_timeout() {
        // Empty command
        let empty = PluginConfig {
            name: "empty".into(),
            command: Vec::new(),
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert!(matches!(
            PluginClient::spawn(&empty, Arc::new(NoopHostCallback)).await,
            Err(PluginError::EmptyCommand)
        ));

        // Spawn failure
        let missing = PluginConfig {
            name: "missing".into(),
            command: vec!["/nonexistent/ox-plugin-binary".into()],
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert!(matches!(
            PluginClient::spawn(&missing, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Spawn { .. })
        ));

        // RPC error response
        let rpc_err_cfg = shell_plugin_config(
            "rpc-err",
            r#"IFS= read -r _; printf '{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}\n'"#,
            Some(5_000),
        );
        assert!(matches!(
            PluginClient::spawn(&rpc_err_cfg, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Rpc { code: -32000, ref message }) if message == "boom"
        ));

        // Invalid JSON response
        let bad_json_cfg = shell_plugin_config(
            "bad-json",
            r"IFS= read -r _; printf 'not-json\n'",
            Some(5_000),
        );
        assert!(matches!(
            PluginClient::spawn(&bad_json_cfg, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Serialize(_))
        ));

        // Unexpected EOF
        let eof_cfg = shell_plugin_config("eof", "IFS= read -r _; exit 0", Some(5_000));
        assert!(matches!(
            PluginClient::spawn(&eof_cfg, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Closed)
        ));

        // Protocol error: mismatched response id
        let bad_id_cfg = shell_plugin_config(
            "bad-id",
            r#"IFS= read -r _; printf '{"jsonrpc":"2.0","id":99,"result":{}}\n'"#,
            Some(5_000),
        );
        assert!(matches!(
            PluginClient::spawn(&bad_id_cfg, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Protocol(_))
        ));

        // Timeout
        let timeout_cfg = shell_plugin_config("timeout", "sleep 5", Some(100));
        assert!(matches!(
            PluginClient::spawn(&timeout_cfg, Arc::new(NoopHostCallback)).await,
            Err(PluginError::Timeout(100))
        ));
    }

    #[tokio::test]
    async fn timeout_poisons_transport_for_subsequent_requests() {
        let script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"slow","version":"0.1.0"}}\n'
                  ;;
                *'"method":"tool/call"'*)
                  sleep 5
                  ;;
              esac
            done
        "#};
        let cfg = shell_plugin_config("slow", script, Some(100));
        let client = PluginClient::spawn(&cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();

        assert!(matches!(
            client.call_tool("hang", json!({})).await,
            Err(PluginError::Timeout(100))
        ));
        assert!(matches!(
            client.call_tool("after_timeout", json!({})).await,
            Err(PluginError::Closed)
        ));
    }

    #[tokio::test]
    async fn opaque_plugin_config_serialization_and_initialize_forwarding() {
        let dir = tempdir().unwrap();

        let bare = shell_plugin_config("bare", "exit 0", None);
        assert_eq!(bare.config, Value::Null);
        let serialized_bare = serde_json::to_value(&bare).unwrap();
        assert!(serialized_bare.get("config").is_none());

        let empty_path = dir.path().join("init-empty.json");
        let empty_path_str = empty_path.display();
        let empty_script = formatdoc! {r#"
            IFS= read -r line
            printf '%s\n' "$line" > '{empty_path_str}'
            printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"bare","version":"0.1.0"}}}}\n'
        "#}
        .trim_end()
        .to_owned();
        let empty_cfg = shell_plugin_config("bare", &empty_script, Some(5_000));
        let empty_client = PluginClient::spawn(&empty_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        assert!(format!("{empty_client:?}").contains("PluginClient"));

        let captured_empty: Value =
            serde_json::from_str(&std::fs::read_to_string(&empty_path).unwrap()).unwrap();
        assert_eq!(captured_empty["params"]["config"], json!({}));

        let custom_path = dir.path().join("init-custom.json");
        let custom_path_str = custom_path.display();
        let custom_script = formatdoc! {r#"
            IFS= read -r line
            printf '%s\n' "$line" > '{custom_path_str}'
            printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"cfg","version":"0.1.0"}}}}\n'
        "#}
        .trim_end()
        .to_owned();
        let mut custom_cfg = shell_plugin_config("cfg", &custom_script, Some(5_000));
        custom_cfg.config = json!({
            "endpoint": "https://example.com",
            "retries": 2,
            "nested": { "flag": true },
        });

        let _client = PluginClient::spawn(&custom_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();

        let captured_custom: Value =
            serde_json::from_str(&std::fs::read_to_string(&custom_path).unwrap()).unwrap();
        assert_eq!(captured_custom["params"]["config"], custom_cfg.config);
    }

    #[test]
    fn manifest_hooks_default_and_subscription_matcher() {
        let minimal: PluginManifest =
            serde_json::from_value(json!({ "name": "minimal", "version": "0.1.0" })).unwrap();
        assert_eq!(minimal.hooks, Vec::new());
        assert_eq!(minimal.prompt_sections, Vec::new());
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json.get("hooks").is_none());
        assert!(minimal_json.get("prompt_sections").is_none());

        let with_hooks: PluginManifest = serde_json::from_value(json!({
            "name": "guard",
            "version": "0.1.0",
            "hooks": [
                { "event": "PreToolUse", "matcher": "mcp__*", "on_error": "block" },
                { "event": "Stop" },
            ],
        }))
        .unwrap();
        assert_eq!(with_hooks.hooks.len(), 2);
        assert_eq!(with_hooks.hooks[0].on_error, HookErrorPolicy::Block);
        assert_eq!(with_hooks.hooks[1].on_error, HookErrorPolicy::Allow);

        let sub = &with_hooks.hooks[0];
        let cases = [
            (HookEvent::PreToolUse, Some("mcp__github__list"), true),
            (HookEvent::PreToolUse, Some("bash"), false),
            (HookEvent::PreToolUse, None, false),
            (HookEvent::PostToolUse, Some("mcp__github__list"), false),
        ];
        for (event, tool_name, expected) in cases {
            assert_eq!(
                sub.matches(event, tool_name),
                expected,
                "event={event:?} tool_name={tool_name:?}"
            );
        }
    }

    #[tokio::test]
    async fn prompt_sections_dynamic_fallback_and_error_propagation() {
        let dynamic_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"dyn","version":"0.1.0","prompt_sections":[{"name":"static","content":"ignored"}]}}\n'
                  ;;
                *'"method":"prompt/sections"'*)
                  case "$line" in
                    *'"cwd":"/workspace/demo"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"sections":[{"name":"plugin_dynamic","content":"Dynamic body."}]}}\n'
                      ;;
                    *)
                      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"missing cwd"}}\n'
                      ;;
                  esac
                  ;;
              esac
            done
        "#};
        let dynamic_cfg = shell_plugin_config("dyn", dynamic_script, Some(5_000));
        let dynamic_client = PluginClient::spawn(&dynamic_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();

        let params = PromptSectionsParams {
            cwd: Some(PathBuf::from("/workspace/demo")),
        };
        let sections = dynamic_client.prompt_sections(&params).await.unwrap();
        assert_eq!(
            sections,
            vec![PromptSection::new("plugin_dynamic", "Dynamic body.")]
        );

        let fallback_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"stat","version":"0.1.0","prompt_sections":[{"name":"plugin_static","content":"Static body."}]}}\n'
                  ;;
                *'"method":"prompt/sections"'*)
                  printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"method not found"}}\n'
                  ;;
              esac
            done
        "#};
        let fallback_cfg = shell_plugin_config("stat", fallback_script, Some(5_000));
        let fallback_client = PluginClient::spawn(&fallback_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        let fallback_sections = fallback_client
            .prompt_sections(&PromptSectionsParams::default())
            .await
            .unwrap();
        assert_eq!(
            fallback_sections,
            vec![PromptSection::new("plugin_static", "Static body.")]
        );

        let err_script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"err","version":"0.1.0"}}\n'
                  ;;
                *'"method":"prompt/sections"'*)
                  printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"internal error"}}\n'
                  ;;
              esac
            done
        "#};
        let err_cfg = shell_plugin_config("err", err_script, Some(5_000));
        let err_client = PluginClient::spawn(&err_cfg, Arc::new(NoopHostCallback))
            .await
            .unwrap();
        let err = err_client
            .prompt_sections(&PromptSectionsParams::default())
            .await
            .unwrap_err();
        assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
    }

    #[test]
    fn host_request_parse_handles_all_methods_unknown_and_invalid_params() {
        let valid_cases = [
            (
                HOST_METHOD_LOG,
                json!({ "level": "warn", "message": "disk low", "target": "storage" }),
                HostRequest::Log(HostLogParams {
                    level: HostLogLevel::Warn,
                    message: "disk low".into(),
                    target: Some("storage".into()),
                }),
            ),
            (
                HOST_METHOD_ASK_PERMISSION,
                json!({ "tool_name": "bash", "arguments": { "cmd": "ls" }, "reason": "inspect" }),
                HostRequest::AskPermission(HostAskPermissionParams {
                    tool_name: "bash".into(),
                    arguments: json!({ "cmd": "ls" }),
                    reason: Some("inspect".into()),
                }),
            ),
            (
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "read", "arguments": { "path": "README.md" } }),
                HostRequest::InvokeTool(HostInvokeToolParams {
                    name: "read".into(),
                    arguments: json!({ "path": "README.md" }),
                }),
            ),
            (
                HOST_METHOD_COMPLETE,
                json!({ "prompt": "summarize", "system": "be brief", "max_tokens": 64 }),
                HostRequest::Complete(HostCompleteParams {
                    prompt: "summarize".into(),
                    system: Some("be brief".into()),
                    max_tokens: Some(64),
                }),
            ),
        ];
        for (method, params, expected) in valid_cases {
            assert_eq!(
                HostRequest::parse(method, params).unwrap(),
                Some(expected),
                "method `{method}`"
            );
        }

        assert_eq!(
            HostRequest::parse("ui/confirm", json!({ "prompt": "ok?" })).unwrap(),
            None
        );

        for method in [
            HOST_METHOD_LOG,
            HOST_METHOD_ASK_PERMISSION,
            HOST_METHOD_INVOKE_TOOL,
            HOST_METHOD_COMPLETE,
        ] {
            let err = HostRequest::parse(method, json!({})).unwrap_err();
            assert_eq!(err.code, RPC_INVALID_PARAMS, "method `{method}`");
            assert!(err.message.contains(method), "method `{method}`");
        }
    }

    struct StandardizedCallback {
        notifications: StdMutex<Vec<HostLogParams>>,
        permission_requests: StdMutex<Vec<HostAskPermissionParams>>,
    }

    impl StandardizedCallback {
        fn new() -> Self {
            Self {
                notifications: StdMutex::new(Vec::new()),
                permission_requests: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HostCallback for StandardizedCallback {
        async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
            match HostRequest::parse(method, params)? {
                Some(HostRequest::AskPermission(req)) => {
                    self.permission_requests.lock().unwrap().push(req);
                    let reply = HostAskPermissionResult {
                        decision: PermissionDecision::Allow,
                        reason: Some("approved by test host".into()),
                    };
                    Ok(serde_json::to_value(reply).unwrap())
                }

                _ => Err(RpcError::method_not_found(method)),
            }
        }

        async fn handle_notification(&self, method: &str, params: Value) {
            if let Ok(Some(HostRequest::Log(log))) = HostRequest::parse(method, params) {
                self.notifications.lock().unwrap().push(log);
            }
        }
    }

    #[tokio::test]
    async fn bidirectional_host_log_notification_and_ask_permission_request() {
        let script = indoc! {r#"
            while IFS= read -r line; do
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":1,"result":{"name":"std-cb","version":"0.1.0"}}\n'
                  ;;
                *'"method":"tool/call"'*)
                  printf '{"jsonrpc":"2.0","method":"host/log","params":{"level":"info","message":"starting check"}}\n'
                  printf '{"jsonrpc":"2.0","id":"perm-1","method":"host/ask_permission","params":{"tool_name":"bash","arguments":{"command":"ls"}}}\n'
                  IFS= read -r perm_reply
                  case "$perm_reply" in
                    *'"decision":"allow"'*)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"content":"allowed","is_error":false}}\n'
                      ;;
                    *)
                      printf '{"jsonrpc":"2.0","id":2,"result":{"content":"denied","is_error":true}}\n'
                      ;;
                  esac
                  ;;
              esac
            done
        "#};
        let cfg = shell_plugin_config("std-cb", script, Some(5_000));
        let callback = Arc::new(StandardizedCallback::new());
        let client = PluginClient::spawn(&cfg, callback.clone()).await.unwrap();

        let out = client.call_tool("check", json!({})).await.unwrap();
        assert_eq!(out, ToolOutput::ok("allowed"));

        let logs = callback.notifications.lock().unwrap();
        assert_eq!(
            *logs,
            vec![HostLogParams {
                level: HostLogLevel::Info,
                message: "starting check".into(),
                target: None,
            }]
        );

        let perms = callback.permission_requests.lock().unwrap();
        assert_eq!(
            *perms,
            vec![HostAskPermissionParams {
                tool_name: "bash".into(),
                arguments: json!({ "command": "ls" }),
                reason: None,
            }]
        );
    }
}
