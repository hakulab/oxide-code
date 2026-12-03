//! Long-lived stdio JSON-RPC 2.0 plugin host and tool bridge.

mod transport;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

pub use ox_jsonrpc::{
    INVALID_PARAMS as RPC_INVALID_PARAMS, METHOD_NOT_FOUND as RPC_METHOD_NOT_FOUND, RpcError,
};

use self::transport::PluginTransport;
use crate::catalog::InputModality;
use crate::hooks::{
    HookErrorPolicy, HookEvent, HookInput, HookSpecificOutput, PermissionDecision,
    matches_tool_matcher,
};
use crate::message::{ContentBlock, Message, ToolSpec};
use crate::prompt::PromptSection;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

/// Plugin protocol version negotiated during `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Environment variable injected into plugin subprocesses with the active SQLite state DB path.
pub const OX_STATE_DB_ENV: &str = "OX_STATE_DB";

/// Default RPC request timeout for a plugin process (30 seconds).
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 30_000;

/// Standardized host callback method for structured plugin log messages.
pub const HOST_METHOD_LOG: &str = "host/log";

/// Standardized host callback method for requesting a tool permission decision.
pub const HOST_METHOD_ASK_PERMISSION: &str = "host/ask_permission";

/// Standardized host callback method for invoking a registered host tool.
pub const HOST_METHOD_INVOKE_TOOL: &str = "host/invoke_tool";

/// Standardized host callback method for running a model completion through the host.
pub const HOST_METHOD_COMPLETE: &str = "host/complete";

/// Standardized host callback method for emitting a dynamic contextual TUI hint.
pub const HOST_METHOD_EMIT_HINT: &str = "host/emit_hint";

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
    #[serde(skip_serializing_if = "Option::is_none")]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_keybinding: Option<String>,
    /// Optional argument declarations accepted by `command/invoke`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PluginCommandArg>,
}

/// How the host should present or handle output returned by `command/invoke`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCommandOutputMode {
    /// Render the output as a Markdown message in the transcript.
    #[default]
    Markdown,
    /// Render the output as a plain system notice in the transcript.
    System,
    /// Submit the output as a user prompt to the agent.
    Prompt,
}

/// Runtime context passed to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandContext {
    /// Path to the host's SQLite state database, when backed by a file on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_db_path: Option<PathBuf>,
    /// Active session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Active workspace directory, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Active wire model identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Active provider name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Rendered output returned by a plugin in response to `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandOutput {
    /// Rendered prompt or text returned by the command.
    pub content: String,
    /// Optional short description of the rendered command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Presentation or dispatch mode for [`Self::content`] (defaults to `markdown`).
    #[serde(default)]
    pub mode: PluginCommandOutputMode,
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

/// Parameters sent to a plugin when converting an attachment via `attachment/convert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentConvertParams {
    /// MIME media type of the input attachment (for example `application/pdf`).
    pub media_type: String,
    /// Optional original filename.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Optional path to a local file on disk (preferred for large files such as videos or PDFs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Optional standard base64-encoded payload for in-memory or inline attachments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Input modalities accepted by the target model so the plugin can tailor its output blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_modalities: Vec<InputModality>,
}

/// Contextual TUI hint advertised by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHint {
    /// Stable identifier used for rate limiting and dismissal persistence.
    pub id: String,
    /// Single-line tip text rendered in the TUI hint bar.
    pub text: String,
    /// Optional selection priority (higher values win, defaults to `0`).
    #[serde(default)]
    pub priority: i32,
}

/// Parameters sent to a compaction plugin via `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRpcParams {
    /// Older conversation messages selected for summarization.
    pub messages: Vec<Message>,
    /// Prior compaction summary when performing an incremental compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<String>,
    /// Optional user-supplied focus instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    /// Optional guidance injected by `PreCompact` hooks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_guidance: Option<String>,
    /// Compaction trigger (`"manual"` or `"auto"`).
    pub trigger: String,
    /// Active wire model identifier.
    pub model: String,
}

/// Result returned by a compaction plugin in response to `compaction/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRpcResult {
    /// Summarized conversation body replacing the compacted prefix.
    pub summary: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a predicate taking &T"
)]
fn is_false(value: &bool) -> bool {
    !*value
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
    /// Media types or wildcard patterns (for example `application/pdf`, `video/*`) supported by
    /// this plugin's `attachment/convert` RPC.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_converters: Vec<String>,
    /// Static contextual hints contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<PluginHint>,
    /// Whether this plugin handles custom conversation compaction via `compaction/compact`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub compaction: bool,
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

/// Parameters for the standardized `host/emit_hint` callback notification or request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEmitHintParams {
    /// Stable identifier used for rate limiting and dismissal persistence.
    pub id: String,
    /// Single-line tip text rendered in the TUI hint bar.
    pub text: String,
    /// Optional selection priority (higher values win, defaults to `0`).
    #[serde(default)]
    pub priority: i32,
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
    /// Dynamic contextual TUI hint (`host/emit_hint`).
    EmitHint(HostEmitHintParams),
}

impl HostRequest {
    /// Parses a standardized `host/*` callback method and JSON params.
    ///
    /// Returns `Ok(None)` for methods outside the standardized `host/*` set, or `Err(RpcError)`
    /// with [`RPC_INVALID_PARAMS`] when a known method receives invalid params.
    pub fn parse(method: &str, params: Value) -> Result<Option<Self>, RpcError> {
        fn parse_params<T: serde::de::DeserializeOwned>(
            method: &str,
            params: Value,
        ) -> Result<T, RpcError> {
            serde_json::from_value(params).map_err(|err| {
                RpcError::invalid_params(format!("invalid `{method}` params: {err}"))
            })
        }

        match method {
            HOST_METHOD_LOG => parse_params(method, params).map(|parsed| Some(Self::Log(parsed))),

            HOST_METHOD_ASK_PERMISSION => {
                parse_params(method, params).map(|parsed| Some(Self::AskPermission(parsed)))
            }

            HOST_METHOD_INVOKE_TOOL => {
                parse_params(method, params).map(|parsed| Some(Self::InvokeTool(parsed)))
            }

            HOST_METHOD_COMPLETE => {
                parse_params(method, params).map(|parsed| Some(Self::Complete(parsed)))
            }

            HOST_METHOD_EMIT_HINT => {
                parse_params(method, params).map(|parsed| Some(Self::EmitHint(parsed)))
            }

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
        Self::spawn_with_state_db(config, callback, None).await
    }

    /// Spawns a plugin subprocess with an optional state database path, injecting `OX_STATE_DB`
    /// unless already configured in `config.env`, and forwarding `state_db_path` in `initialize`.
    pub async fn spawn_with_state_db(
        config: &PluginConfig,
        callback: Arc<dyn HostCallback>,
        state_db_path: Option<&Path>,
    ) -> Result<Self, PluginError> {
        let transport = PluginTransport::spawn(config, state_db_path)?;
        Self::from_transport(
            transport,
            config.config.clone(),
            state_db_path,
            config.timeout(),
            callback,
        )
        .await
    }

    /// Connects a plugin client over arbitrary async streams and completes `initialize`.
    pub async fn from_io<R, W>(
        reader: R,
        writer: W,
        plugin_config: Value,
        timeout: Duration,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let transport = PluginTransport::from_io(reader, writer);
        Self::from_transport(transport, plugin_config, None, timeout, callback).await
    }

    async fn from_transport(
        mut transport: PluginTransport,
        plugin_config: Value,
        state_db_path: Option<&Path>,
        timeout: Duration,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError> {
        let plugin_config = if plugin_config.is_null() {
            json!({})
        } else {
            plugin_config
        };

        let mut init_params = json!({
            "protocol_version": PROTOCOL_VERSION,
            "config": plugin_config,
        });
        if let Some(path) = state_db_path
            && let Some(obj) = init_params.as_object_mut()
        {
            obj.insert("state_db_path".into(), json!(path));
        }

        let init_result = transport
            .send_request_locked(callback.as_ref(), 1, "initialize", init_params, timeout)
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

    /// Invokes a plugin slash command with raw arguments and runtime context via `command/invoke`.
    pub async fn invoke_command(
        &self,
        name: &str,
        args: &str,
        context: &PluginCommandContext,
    ) -> Result<PluginCommandOutput, PluginError> {
        let result = self
            .request(
                "command/invoke",
                json!({
                    "name": name,
                    "args": args,
                    "context": context,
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

    /// Converts an attachment into one or more [`ContentBlock`]s via `attachment/convert`.
    pub async fn convert_attachment(
        &self,
        params: &AttachmentConvertParams,
    ) -> Result<Vec<ContentBlock>, PluginError> {
        let raw_params = serde_json::to_value(params)?;
        let result = self.request("attachment/convert", raw_params).await?;
        let parsed: AttachmentConvertResult = serde_json::from_value(result)?;
        Ok(parsed.blocks)
    }

    /// Requests a custom conversation compaction summary via `compaction/compact`.
    pub async fn compact(
        &self,
        params: &CompactionRpcParams,
    ) -> Result<CompactionRpcResult, PluginError> {
        let raw_params = serde_json::to_value(params)?;
        let result = self.request("compaction/compact", raw_params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Sends a graceful `shutdown` request to the plugin.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        _ = self.request("shutdown", json!({})).await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut transport = self.transport.lock().await;
        transport
            .send_request_locked(self.callback.as_ref(), id, method, params, self.timeout)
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

/// Registry of active [`PluginClient`] instances for capability lookup and dispatch.
#[derive(Default, Clone)]
pub struct PluginManager {
    plugins: Vec<Arc<PluginClient>>,
}

impl fmt::Debug for PluginManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self
            .plugins
            .iter()
            .map(|p| p.manifest().name.as_str())
            .collect();
        f.debug_struct("PluginManager")
            .field("plugins", &names)
            .finish()
    }
}

impl PluginManager {
    /// Creates an empty [`PluginManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`PluginManager`] populated with `plugins`.
    #[must_use]
    pub fn from_clients(plugins: Vec<Arc<PluginClient>>) -> Self {
        Self { plugins }
    }

    /// Registers an active [`PluginClient`].
    pub fn register(&mut self, client: Arc<PluginClient>) {
        self.plugins.push(client);
    }

    /// Returns all registered plugins in registration order.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.plugins
    }

    /// Looks up a registered plugin by its manifest [`PluginManifest::name`].
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().name == name)
    }

    /// Returns the first registered plugin advertising `compaction = true` in its manifest.
    #[must_use]
    pub fn find_compactor(&self) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().compaction)
    }

    /// Finds the best converter plugin for `media_type`.
    ///
    /// Explicit `overrides` (mapping a media type or wildcard pattern to a plugin name) take
    /// precedence over manifest declarations with strict specificity `exact > type/* > */* or *`.
    /// Otherwise, returns the first registered plugin whose
    /// [`PluginManifest::attachment_converters`] matches `media_type`.
    #[must_use]
    pub fn find_attachment_converter(
        &self,
        media_type: &str,
        overrides: &BTreeMap<String, String>,
    ) -> Option<&Arc<PluginClient>> {
        let mut type_wildcard_match: Option<&str> = None;
        let mut catchall_match: Option<&str> = None;
        for (pattern, plugin_name) in overrides {
            if !crate::attachments::media_type_matches(pattern, media_type) {
                continue;
            }
            let trimmed = pattern.split(';').next().unwrap_or("").trim();
            if !trimmed.contains('*') {
                return self.get(plugin_name);
            }
            if trimmed == "*" || trimmed == "*/*" {
                if catchall_match.is_none() {
                    catchall_match = Some(plugin_name.as_str());
                }
            } else if type_wildcard_match.is_none() {
                type_wildcard_match = Some(plugin_name.as_str());
            }
        }
        if let Some(plugin_name) = type_wildcard_match.or(catchall_match) {
            return self.get(plugin_name);
        }

        self.plugins.iter().find(|client| {
            client
                .manifest()
                .attachment_converters
                .iter()
                .any(|pattern| crate::attachments::media_type_matches(pattern, media_type))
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

#[derive(Debug, Deserialize)]
struct AttachmentConvertResult {
    #[serde(default)]
    blocks: Vec<ContentBlock>,
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex as StdMutex;

    use tempfile::tempdir;

    use crate::test_support::{ScriptedPlugin, ScriptedReply};

    use super::*;

    fn test_manifest(name: &str) -> PluginManifest {
        PluginManifest {
            name: name.into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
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
        let default_cfg = PluginConfig {
            name: "default".into(),
            command: vec!["sh".into()],
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert_eq!(
            default_cfg.timeout(),
            Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS)
        );

        let custom_cfg = PluginConfig {
            name: "custom".into(),
            command: vec!["sh".into()],
            timeout_ms: Some(250),
            env: BTreeMap::new(),
            config: Value::Null,
        };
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
        let fixture_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh");
        let mut cfg = PluginConfig {
            name: "demo".into(),
            command: vec!["sh".into(), fixture_path.to_string_lossy().into_owned()],
            timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: Value::Null,
        };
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
        let mut dynamic_manifest = test_manifest("prompts");
        dynamic_manifest.commands.push(PluginCommand {
            name: "srv:old".into(),
            description: "Old".into(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let client = ScriptedPlugin::new(dynamic_manifest)
            .on_request("command/list", |_| {
                ScriptedReply::Result(json!({
                    "commands": [{
                        "name": "srv:review",
                        "description": "Review PR",
                        "arguments": [{
                            "name": "pr",
                            "description": "PR number",
                            "required": true,
                        }],
                    }],
                }))
            })
            .on_request("command/invoke", |params| {
                assert_eq!(params["name"], json!("srv:review"));
                assert_eq!(params["args"], json!("42"));
                assert_eq!(params["context"]["model"], json!("claude-sonnet"));
                assert_eq!(
                    params["context"]["state_db_path"],
                    json!("/tmp/ox-state.db")
                );
                ScriptedReply::Result(json!({
                    "content": "Review PR #42",
                    "description": "Review PR",
                    "mode": "prompt",
                }))
            })
            .connect()
            .await
            .unwrap();

        let cmds = client.list_commands().await.unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "srv:review");
        assert_eq!(cmds[0].arguments.len(), 1);
        assert!(cmds[0].arguments[0].required);

        let ctx = PluginCommandContext {
            state_db_path: Some(PathBuf::from("/tmp/ox-state.db")),
            session_id: Some("session-1".into()),
            cwd: None,
            model: Some("claude-sonnet".into()),
            provider: Some("anthropic".into()),
        };
        let output = client
            .invoke_command("srv:review", "42", &ctx)
            .await
            .unwrap();
        assert_eq!(
            output,
            PluginCommandOutput {
                content: "Review PR #42".into(),
                description: Some("Review PR".into()),
                mode: PluginCommandOutputMode::Prompt,
            }
        );

        // Fallback to manifest commands when plugin does not implement command/list (-32601).
        let mut static_manifest = test_manifest("static");
        static_manifest.commands.push(PluginCommand {
            name: "hello".into(),
            description: "Say hello".into(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let static_client = ScriptedPlugin::new(static_manifest)
            .connect()
            .await
            .unwrap();
        let fallback_cmds = static_client.list_commands().await.unwrap();
        assert_eq!(fallback_cmds.len(), 1);
        assert_eq!(fallback_cmds[0].name, "hello");

        // Non--32601 RPC errors from command/list propagate instead of falling back.
        let mut error_manifest = test_manifest("broken");
        error_manifest.commands.push(PluginCommand {
            name: "hello".into(),
            description: "Say hello".into(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let error_client = ScriptedPlugin::new(error_manifest)
            .on_request("command/list", |_| {
                ScriptedReply::Error(RpcError::new(-32603, "internal failure"))
            })
            .connect()
            .await
            .unwrap();
        let err = error_client.list_commands().await.unwrap_err();
        assert!(matches!(err, PluginError::Rpc { code: -32603, .. }));
    }

    #[tokio::test]
    async fn bidirectional_host_callback_during_tool_call() {
        let callback = Arc::new(RecordingCallback::new());
        let client = ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(5),
            callback.clone(),
            |mut peer| async move {
                let init = peer.read_message().await.unwrap();
                peer.respond_ok(
                    &init["id"],
                    serde_json::to_value(test_manifest("cb")).unwrap(),
                )
                .await;

                let call = peer.read_message().await.unwrap();
                let cb_reply = peer
                    .call_host("cb-1", "ui/confirm", json!({ "prompt": "proceed?" }))
                    .await;
                let err_reply = peer.call_host("cb-2", "ui/unknown", json!({})).await;
                peer.notify_host("log/notify", json!({ "msg": "ignored" }))
                    .await;

                if cb_reply["result"]["confirmed"] == true && err_reply["error"]["code"] == -32601 {
                    peer.respond_ok(
                        &call["id"],
                        json!({ "content": "confirmed", "is_error": false }),
                    )
                    .await;
                } else {
                    peer.respond_ok(
                        &call["id"],
                        json!({ "content": "unexpected", "is_error": true }),
                    )
                    .await;
                }
            },
        )
        .await
        .unwrap();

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
        let mut manifest = test_manifest("tools");
        manifest.tools.push(ToolDefinition {
            name: "greet".into(),
            description: "Greet user".into(),
            input_schema: json!({ "type": "object" }),
        });
        let client = Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("tool/call", |_| {
                    ScriptedReply::Result(json!({ "content": "hello from plugin" }))
                })
                .connect()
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
        assert!(matches!(
            ScriptedPlugin::new(test_manifest("rpc-err"))
                .on_request("initialize", |_| {
                    ScriptedReply::Error(RpcError::new(-32000, "boom"))
                })
                .connect()
                .await,
            Err(PluginError::Rpc { code: -32000, ref message }) if message == "boom"
        ));

        // Invalid JSON response
        assert!(matches!(
            ScriptedPlugin::new(test_manifest("bad-json"))
                .on_request("initialize", |_| ScriptedReply::Raw("not-json".into()))
                .connect()
                .await,
            Err(PluginError::Serialize(_))
        ));

        // Unexpected EOF
        assert!(matches!(
            ScriptedPlugin::new(test_manifest("eof"))
                .on_request("initialize", |_| ScriptedReply::Close)
                .connect()
                .await,
            Err(PluginError::Closed)
        ));

        // Protocol error: mismatched response id
        assert!(matches!(
            ScriptedPlugin::new(test_manifest("bad-id"))
                .on_request("initialize", |_| {
                    ScriptedReply::Raw(r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.into())
                })
                .connect()
                .await,
            Err(PluginError::Protocol(_))
        ));

        // Timeout
        assert!(matches!(
            ScriptedPlugin::new(test_manifest("timeout"))
                .with_timeout(Duration::from_millis(100))
                .on_request("initialize", |_| ScriptedReply::Hang)
                .connect()
                .await,
            Err(PluginError::Timeout(100))
        ));
    }

    #[tokio::test]
    async fn timeout_poisons_transport_for_subsequent_requests() {
        let client = ScriptedPlugin::new(test_manifest("slow"))
            .with_timeout(Duration::from_millis(100))
            .on_request("tool/call", |_| ScriptedReply::Hang)
            .connect()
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
        let bare = PluginConfig {
            name: "bare".into(),
            command: vec!["sh".into()],
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        };
        assert_eq!(bare.config, Value::Null);
        let serialized_bare = serde_json::to_value(&bare).unwrap();
        assert!(serialized_bare.get("config").is_none());

        let captured_empty = Arc::new(StdMutex::new(None));
        let captured_empty_ref = Arc::clone(&captured_empty);
        let empty_client = ScriptedPlugin::new(test_manifest("bare"))
            .on_request("initialize", move |params| {
                *captured_empty_ref.lock().unwrap() = Some(params);
                ScriptedReply::Result(serde_json::to_value(test_manifest("bare")).unwrap())
            })
            .connect()
            .await
            .unwrap();
        assert!(format!("{empty_client:?}").contains("PluginClient"));
        assert_eq!(
            captured_empty.lock().unwrap().as_ref().unwrap()["config"],
            json!({})
        );

        let custom_config = json!({
            "endpoint": "https://example.com",
            "retries": 2,
            "nested": { "flag": true },
        });
        let captured_custom = Arc::new(StdMutex::new(None));
        let captured_custom_ref = Arc::clone(&captured_custom);
        let _client = ScriptedPlugin::new(test_manifest("cfg"))
            .with_config(custom_config.clone())
            .on_request("initialize", move |params| {
                *captured_custom_ref.lock().unwrap() = Some(params);
                ScriptedReply::Result(serde_json::to_value(test_manifest("cfg")).unwrap())
            })
            .connect()
            .await
            .unwrap();
        assert_eq!(
            captured_custom.lock().unwrap().as_ref().unwrap()["config"],
            custom_config
        );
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
        let mut dynamic_manifest = test_manifest("dyn");
        dynamic_manifest
            .prompt_sections
            .push(PromptSection::new("static", "ignored"));
        let dynamic_client = ScriptedPlugin::new(dynamic_manifest)
            .on_request("prompt/sections", |params| {
                if params.get("cwd").and_then(Value::as_str) == Some("/workspace/demo") {
                    ScriptedReply::Result(json!({
                        "sections": [{ "name": "plugin_dynamic", "content": "Dynamic body." }],
                    }))
                } else {
                    ScriptedReply::Error(RpcError::invalid_params("missing cwd"))
                }
            })
            .connect()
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

        let mut fallback_manifest = test_manifest("stat");
        fallback_manifest
            .prompt_sections
            .push(PromptSection::new("plugin_static", "Static body."));
        let fallback_client = ScriptedPlugin::new(fallback_manifest)
            .connect()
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

        let err_client = ScriptedPlugin::new(test_manifest("err"))
            .on_request("prompt/sections", |_| {
                ScriptedReply::Error(RpcError::new(-32603, "internal error"))
            })
            .connect()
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
        let callback = Arc::new(StandardizedCallback::new());
        let client = ScriptedPlugin::from_peer(
            Value::Null,
            Duration::from_secs(5),
            callback.clone(),
            |mut peer| async move {
                let init = peer.read_message().await.unwrap();
                peer.respond_ok(
                    &init["id"],
                    serde_json::to_value(test_manifest("std-cb")).unwrap(),
                )
                .await;

                let call = peer.read_message().await.unwrap();
                peer.notify_host(
                    HOST_METHOD_LOG,
                    json!({ "level": "info", "message": "starting check" }),
                )
                .await;
                let perm_reply = peer
                    .call_host(
                        "perm-1",
                        HOST_METHOD_ASK_PERMISSION,
                        json!({ "tool_name": "bash", "arguments": { "command": "ls" } }),
                    )
                    .await;
                if perm_reply["result"]["decision"] == "allow" {
                    peer.respond_ok(
                        &call["id"],
                        json!({ "content": "allowed", "is_error": false }),
                    )
                    .await;
                } else {
                    peer.respond_ok(
                        &call["id"],
                        json!({ "content": "denied", "is_error": true }),
                    )
                    .await;
                }
            },
        )
        .await
        .unwrap();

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

    #[test]
    fn plugin_hints_and_emit_hint_params_round_trip() {
        assert_eq!(HOST_METHOD_EMIT_HINT, "host/emit_hint");

        let mut manifest = test_manifest("hint-plugin");
        let empty_json = serde_json::to_value(&manifest).unwrap();
        assert!(empty_json.get("hints").is_none());

        manifest.hints.push(PluginHint {
            id: "hint.demo".into(),
            text: "Use /demo to run the demo".into(),
            priority: 15,
        });
        let encoded = serde_json::to_string(&manifest).unwrap();
        let decoded: PluginManifest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.hints, manifest.hints);

        let params: HostEmitHintParams = serde_json::from_value(json!({
            "id": "hint.dynamic",
            "text": "Dynamic plugin tip",
        }))
        .unwrap();
        assert_eq!(params.id, "hint.dynamic");
        assert_eq!(params.text, "Dynamic plugin tip");
        assert_eq!(params.priority, 0);

        let parsed = HostRequest::parse(
            HOST_METHOD_EMIT_HINT,
            json!({
                "id": "hint.dynamic",
                "text": "Dynamic plugin tip",
                "priority": 42,
            }),
        )
        .unwrap();
        assert_eq!(
            parsed,
            Some(HostRequest::EmitHint(HostEmitHintParams {
                id: "hint.dynamic".into(),
                text: "Dynamic plugin tip".into(),
                priority: 42,
            }))
        );
    }

    #[tokio::test]
    async fn compaction_rpc_and_find_compactor() {
        let mut compactor_manifest = test_manifest("compactor");
        compactor_manifest.compaction = true;
        let plain_manifest = test_manifest("plain");

        let plain = Arc::new(ScriptedPlugin::new(plain_manifest).connect().await.unwrap());
        let compactor = Arc::new(
            ScriptedPlugin::new(compactor_manifest)
                .on_request("compaction/compact", |params| {
                    assert_eq!(params["trigger"], "manual");
                    assert_eq!(params["model"], "mock-model");
                    assert_eq!(params["focus"], "keep errors");
                    ScriptedReply::Result(json!({ "summary": "## Goal\nPlugin summary" }))
                })
                .connect()
                .await
                .unwrap(),
        );

        let manager = PluginManager::from_clients(vec![plain, compactor]);
        let found = manager.find_compactor().expect("compactor plugin");
        assert_eq!(found.manifest().name, "compactor");

        let result = found
            .compact(&CompactionRpcParams {
                messages: vec![Message::user("hello")],
                previous_summary: None,
                focus: Some("keep errors".into()),
                hook_guidance: None,
                trigger: "manual".into(),
                model: "mock-model".into(),
            })
            .await
            .unwrap();
        assert_eq!(result.summary, "## Goal\nPlugin summary");
    }
}
