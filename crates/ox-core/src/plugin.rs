//! Long-lived stdio JSON-RPC 2.0 plugin host and tool bridge.

mod protocol;
mod transport;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
pub use ox_jsonrpc::{
    INVALID_PARAMS as RPC_INVALID_PARAMS, METHOD_NOT_FOUND as RPC_METHOD_NOT_FOUND, RpcError,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

pub use self::protocol::{
    AttachmentConvertParams, AttachmentConvertResult, CANCEL_REQUEST_METHOD, CancelRequestParams,
    CommandInvokeParams, CommandListResult, CompactionRpcParams, CompactionRpcResult,
    DEFAULT_PLUGIN_TIMEOUT_MS, HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE,
    HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
    HOST_METHOD_SEND_MESSAGE, HostAskPermissionParams, HostAskPermissionResult, HostCapabilities,
    HostCompleteParams, HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult,
    HostListPeersParams, HostListPeersResult, HostLogLevel, HostLogParams, HostRequest,
    HostSendMessageParams, HostSendMessageResult, InitializeParams, NegotiatedProtocol,
    OX_STATE_DB_ENV, PROTOCOL_VERSION, PeerSessionInfo, PluginCapabilities, PluginCommand,
    PluginCommandArg, PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode,
    PluginConfig, PluginError, PluginHint, PluginHookResult, PluginHookSubscription,
    PluginManifest, PromptSectionsParams, PromptSectionsResult, ProtocolVersionMismatch,
    REQUEST_CANCELLED, ReasoningEffort, SUPPORTED_PROTOCOL_VERSIONS, SessionContextSnapshot,
    ToolCallParams, ToolCallResult, ToolDefinition, negotiate_protocol,
};
use self::transport::{PluginTransport, RpcCall};
use crate::hooks::HookInput;
use crate::message::{ContentBlock, ToolSpec};
use crate::prompt::PromptSection;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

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

/// Optional per-call context for [`PluginClient::call_tool`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ToolCallOptions<'a> {
    /// Optional active working directory forwarded to the plugin.
    pub cwd: Option<&'a Path>,
    /// Optional cancellation token that sends `$/cancelRequest` if triggered before the plugin
    /// responds.
    pub cancel: Option<&'a CancellationToken>,
    /// Optional active session identifier forwarded to the plugin.
    pub session_id: Option<&'a str>,
    /// Optional calling agent identifier forwarded to the plugin.
    pub agent_id: Option<&'a str>,
}

impl<'a> ToolCallOptions<'a> {
    /// Sets the working directory forwarded in `tool/call`.
    #[must_use]
    pub const fn with_cwd(mut self, cwd: &'a Path) -> Self {
        self.cwd = Some(cwd);
        self
    }

    /// Sets the cancellation token for the in-flight `tool/call` request.
    #[must_use]
    pub const fn with_cancel(mut self, cancel: &'a CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Sets the active session identifier forwarded in `tool/call`.
    #[must_use]
    pub const fn with_session_id(mut self, session_id: &'a str) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// Sets the calling agent identifier forwarded in `tool/call`.
    #[must_use]
    pub const fn with_agent_id(mut self, agent_id: &'a str) -> Self {
        self.agent_id = Some(agent_id);
        self
    }
}

struct PluginInitOptions<'a> {
    plugin_config: Value,
    state_db_path: Option<&'a Path>,
    timeout: Option<Duration>,
}

/// Long-lived bidirectional NDJSON JSON-RPC 2.0 client for a single plugin subprocess.
pub struct PluginClient {
    manifest: PluginManifest,
    negotiated: NegotiatedProtocol,
    timeout: Option<Duration>,
    next_id: AtomicU64,
    transport: PluginTransport,
}

impl fmt::Debug for PluginClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginClient")
            .field("manifest", &self.manifest)
            .field("negotiated", &self.negotiated)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl PluginClient {
    /// Spawns a plugin subprocess and completes the `initialize` handshake.
    ///
    /// When `state_db_path` is provided, injects `OX_STATE_DB` unless already configured in
    /// `config.env`, and forwards `state_db_path` in `initialize`.
    pub async fn spawn(
        config: &PluginConfig,
        callback: Arc<dyn HostCallback>,
        state_db_path: Option<&Path>,
    ) -> Result<Self, PluginError> {
        let transport = PluginTransport::spawn(config, state_db_path, callback)?;
        Self::from_transport(
            transport,
            PluginInitOptions {
                plugin_config: config.config.clone(),
                state_db_path,
                timeout: config.timeout(),
            },
        )
        .await
    }

    /// Connects a plugin client over arbitrary async streams and completes `initialize`.
    pub async fn from_io<R, W>(
        reader: R,
        writer: W,
        plugin_config: Value,
        timeout: impl Into<Option<Duration>>,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let transport = PluginTransport::from_io(reader, writer, callback);
        Self::from_transport(
            transport,
            PluginInitOptions {
                plugin_config,
                state_db_path: None,
                timeout: timeout.into(),
            },
        )
        .await
    }

    async fn from_transport(
        transport: PluginTransport,
        options: PluginInitOptions<'_>,
    ) -> Result<Self, PluginError> {
        let plugin_config = if options.plugin_config.is_null() {
            json!({})
        } else {
            options.plugin_config
        };

        let init_params = serde_json::to_value(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            supported_protocol_versions: SUPPORTED_PROTOCOL_VERSIONS.to_vec(),
            capabilities: HostCapabilities::v1_default(),
            config: plugin_config,
            state_db_path: options.state_db_path.map(Path::to_path_buf),
        })?;

        let init_result = transport
            .send_request(RpcCall {
                id: 1,
                method: "initialize",
                params: init_params,
                timeout: Some(lifecycle_timeout(options.timeout)),
                cancel: None,
            })
            .await?;
        let manifest: PluginManifest = serde_json::from_value(init_result)?;
        let negotiated = match negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, &manifest) {
            Ok(negotiated) => negotiated,
            Err(err) => {
                transport.shutdown_child().await;
                return Err(PluginError::IncompatibleProtocol(err));
            }
        };

        Ok(Self {
            manifest,
            negotiated,
            timeout: options.timeout,
            next_id: AtomicU64::new(2),
            transport,
        })
    }

    /// Returns the [`PluginManifest`] advertised by the plugin during `initialize`.
    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    /// Returns the protocol version and capabilities negotiated during `initialize`.
    pub fn negotiated_protocol(&self) -> &NegotiatedProtocol {
        &self.negotiated
    }

    /// Sends an arbitrary JSON-RPC request to the plugin with an optional per-call timeout
    /// override.
    pub async fn call_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.transport
            .send_request(RpcCall {
                id,
                method,
                params,
                timeout: timeout.or(self.timeout),
                cancel: None,
            })
            .await
    }

    /// Sends an arbitrary JSON-RPC notification (no `id`, no reply expected) to the plugin.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), PluginError> {
        self.transport.send_notification(method, params)
    }

    /// Invokes a plugin tool via `tool/call` with optional working directory, caller metadata, and
    /// cancellation controls.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        options: ToolCallOptions<'_>,
    ) -> Result<ToolOutput, PluginError> {
        let mut params = json!({
            "name": name,
            "arguments": arguments,
        });
        if let Some(obj) = params.as_object_mut() {
            if let Some(cwd) = options.cwd {
                obj.insert("cwd".into(), json!(cwd.to_string_lossy()));
            }
            if let Some(session_id) = options.session_id {
                obj.insert("session_id".into(), json!(session_id));
            }
            if let Some(agent_id) = options.agent_id {
                obj.insert("agent_id".into(), json!(agent_id));
            }
        }

        let result = self
            .request_with_cancel("tool/call", params, options.cancel)
            .await?;
        let parsed: ToolCallResult = serde_json::from_value(result)?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
            display: parsed.display,
        })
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
        let parsed: AttachmentConvertResult<ContentBlock> = serde_json::from_value(result)?;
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

    /// Sends a graceful `shutdown` request to the plugin, closes stdin, and escalates to
    /// process-group termination if the child does not exit within the grace period.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let result = self
            .transport
            .send_request(RpcCall {
                id,
                method: "shutdown",
                params: json!({}),
                timeout: Some(lifecycle_timeout(self.timeout)),
                cancel: None,
            })
            .await;
        self.transport.shutdown_child().await;
        _ = result?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        self.request_with_cancel(method, params, None).await
    }

    async fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.transport
            .send_request(RpcCall {
                id,
                method,
                params,
                timeout: self.timeout,
                cancel,
            })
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

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let options = ToolCallOptions {
            cwd: Some(ctx.cwd.as_path()),
            cancel: Some(&ctx.cancel),
            session_id: ctx.session_id.as_deref(),
            agent_id: ctx.agent_id.as_deref(),
        };

        match self.client.call_tool(&self.spec.name, args, options).await {
            Ok(output) => Ok(output),

            Err(PluginError::Cancelled) => Ok(ToolOutput::error(crate::CANCELLED_BY_USER_MESSAGE)),

            Err(PluginError::Timeout(ms)) => Err(ToolError::Timeout(ms.div_ceil(1000))),

            Err(PluginError::Io(io_err)) => Err(ToolError::Io(io_err)),

            Err(other) => Err(ToolError::PreconditionFailed(other.to_string())),
        }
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
    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.plugins
    }

    /// Looks up a registered plugin by its manifest [`PluginManifest::name`].
    pub fn get(&self, name: &str) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().name == name)
    }

    /// Returns the first registered plugin advertising `compaction = true` in its manifest.
    pub fn find_compactor(&self) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().compaction)
    }

    /// Finds the best converter plugin for `media_type`.
    ///
    /// Explicit `overrides` (mapping a media type or wildcard pattern to a plugin name) take
    /// precedence over manifest declarations with strict specificity `exact > type/* > */* or *`.
    /// Otherwise, returns the first registered plugin whose
    /// [`PluginManifest::attachment_converters`] matches `media_type`.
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
            let trimmed = crate::attachments::strip_mime_params(pattern);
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

/// Resolves a plugin executable by `name`, checking the directory containing the current
/// executable first and then absolute entries on `PATH`.
#[must_use]
pub fn resolve_plugin_binary(name: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_plugin_binary_in(name, exe_dir.as_deref(), path_env.as_deref())
}

/// Resolves a plugin executable by `name` in `exe_dir` (if provided) and then absolute entries in
/// `path_env`.
#[must_use]
pub fn resolve_plugin_binary_in(
    name: &str,
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = exe_dir {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

/// Returns `true` when `path` is a regular file with any Unix execute permission bit set.
#[must_use]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

fn lifecycle_timeout(timeout: Option<Duration>) -> Duration {
    timeout.unwrap_or(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS))
}

#[cfg(test)]
mod tests;
