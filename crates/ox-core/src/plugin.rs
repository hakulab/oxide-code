//! Long-lived stdio JSON-RPC 2.0 plugin host and tool bridge.

mod protocol;
mod transport;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio_util::sync::CancellationToken;

use self::transport::{AbortOnDrop, PluginTransport, RpcCall};
use crate::hooks::HookInput;
use crate::message::{ContentBlock, ToolSpec};
use crate::prompt::PromptSection;
use crate::retry::{DEFAULT_RETRY_ATTEMPTS, exponential_backoff_schedule};
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

pub use self::protocol::{CompactionRpcParams, PluginError};
pub use ox_jsonrpc::{
    INVALID_PARAMS as RPC_INVALID_PARAMS, METHOD_NOT_FOUND as RPC_METHOD_NOT_FOUND, RpcError,
};
pub use ox_protocol::plugin::{
    AttachmentConvertParams, AttachmentConvertResult, CANCEL_REQUEST_METHOD, CancelRequestParams,
    CommandInvokeParams, CommandListResult, CompactionRpcResult, DEFAULT_PLUGIN_TIMEOUT_MS,
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
    HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE,
    HostAskPermissionParams, HostAskPermissionResult, HostCapabilities, HostCompleteParams,
    HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult, HostListPeersParams,
    HostListPeersResult, HostLogLevel, HostLogParams, HostRequest, HostSendMessageParams,
    HostSendMessageResult, InitializeParams, METHOD_SERVICE_RESTART, METHOD_TASK_CANCEL,
    METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, NegotiatedProtocol,
    PROTOCOL_VERSION, PeerSessionInfo, PluginCapabilities, PluginCommand, PluginCommandArg,
    PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode, PluginConfig, PluginHint,
    PluginHookResult, PluginHookSubscription, PluginManifest, PromptSectionsParams,
    PromptSectionsResult, ProtocolVersionMismatch, REQUEST_CANCELLED, ReasoningEffort,
    SUPPORTED_PROTOCOL_VERSIONS, ServiceRestartParams, ServiceRestartResult,
    SessionContextSnapshot, TaskCancelParams, TaskCancelResult, TaskFinalState, TaskFinishedParams,
    TaskOutputParams, TaskOutputStream, TaskStartedParams, ToolCallParams, ToolCallResult,
    ToolDefinition, negotiate_protocol,
};

/// Host-side handler for bidirectional JSON-RPC requests initiated by a plugin.
#[async_trait]
pub trait HostCallback: Send + Sync {
    /// Handles a plugin-initiated JSON-RPC request such as `host/log`, `host/ask_permission`,
    /// `host/invoke_tool`, `host/complete`, `ui/select`, `ui/confirm`, `ui/input`, `ui/notify`, or
    /// `session/list`.
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError>;

    /// Handles a plugin-initiated JSON-RPC notification (a message with `method` and no `id`).
    async fn handle_notification(&self, _method: &str, _params: Value) {}

    /// Called when the plugin transport closes (EOF, I/O error, or protocol failure).
    async fn handle_disconnect(&self) {}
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
    /// Optional workspace trust state for `cwd` forwarded to the plugin.
    pub trusted: Option<bool>,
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

    /// Sets the workspace trust state forwarded in `tool/call`.
    #[must_use]
    pub const fn with_trusted(mut self, trusted: bool) -> Self {
        self.trusted = Some(trusted);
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

/// Maximum consecutive automatic restart attempts after a plugin process crashes.
pub const MAX_PLUGIN_RESTART_ATTEMPTS: usize = DEFAULT_RETRY_ATTEMPTS;

/// Default exponential backoff delays between consecutive automatic plugin restart attempts.
pub const DEFAULT_RESTART_BACKOFFS: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS] =
    exponential_backoff_schedule();

/// Lifecycle event emitted when a plugin restarts or transitions to unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLifecycleEvent {
    /// Automatic restart attempt `attempt` of `max_attempts` has started for `plugin`.
    Restarting {
        /// Plugin manifest name.
        plugin: String,
        /// One-based restart attempt number.
        attempt: usize,
        /// Maximum restart attempts before marking the plugin unavailable.
        max_attempts: usize,
    },
    /// `plugin` restarted successfully and is healthy again.
    Restarted {
        /// Plugin manifest name.
        plugin: String,
    },
    /// An in-progress automatic restart for `plugin` was cancelled or aborted before completing.
    RestartCancelled {
        /// Plugin manifest name.
        plugin: String,
    },
    /// `plugin` exhausted automatic restart attempts or failed manual reload and is unavailable.
    Unavailable {
        /// Plugin manifest name.
        plugin: String,
        /// Last failure reason.
        reason: String,
    },
}

/// Lifecycle or output event emitted by a plugin background task, attributed to its owning plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginTaskEvent {
    /// A plugin background task started.
    Started {
        /// Host-attributed plugin name.
        plugin_name: String,
        /// Task startup metadata.
        params: TaskStartedParams,
    },
    /// A plugin background task produced incremental output.
    Output {
        /// Host-attributed plugin name.
        plugin_name: String,
        /// Incremental output chunk.
        params: TaskOutputParams,
    },
    /// A plugin background task reached a terminal state.
    Finished {
        /// Host-attributed plugin name.
        plugin_name: String,
        /// Terminal state and optional summary.
        params: TaskFinishedParams,
    },
}

impl PluginTaskEvent {
    /// Returns the host-attributed plugin name for this event.
    #[must_use]
    pub fn plugin_name(&self) -> &str {
        match self {
            Self::Started { plugin_name, .. }
            | Self::Output { plugin_name, .. }
            | Self::Finished { plugin_name, .. } => plugin_name,
        }
    }

    /// Returns the plugin-local task identifier for this event.
    #[must_use]
    pub fn task_id(&self) -> &str {
        match self {
            Self::Started { params, .. } => &params.task_id,
            Self::Output { params, .. } => &params.task_id,
            Self::Finished { params, .. } => &params.task_id,
        }
    }
}

struct PluginInitOptions {
    plugin_config: Value,
    timeout: Option<Duration>,
    startup_timeout: Option<Duration>,
}

struct SpawnSource {
    config: PluginConfig,
    callback: Arc<dyn HostCallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrashReplay<'a> {
    Allow,
    AllowIfReadOnlyTool(&'a str),
    Forbid,
    ForbidTool(&'a str),
}

#[derive(Debug, Clone)]
enum HealthState {
    Healthy,
    Unavailable { attempts: usize, last_error: String },
    ShutDown,
}

struct TransportSlot {
    generation: u64,
    transport: Arc<PluginTransport>,
    health: HealthState,
}

struct HandshakeState {
    manifest: Arc<PluginManifest>,
    negotiated: NegotiatedProtocol,
}

/// Long-lived bidirectional NDJSON JSON-RPC 2.0 client for a single plugin subprocess.
pub struct PluginClient {
    handshake: StdMutex<HandshakeState>,
    timeout: Option<Duration>,
    next_id: AtomicU64,
    spawn_source: Option<SpawnSource>,
    restart_backoffs: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS],
    lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    slot: StdMutex<TransportSlot>,
    restart_lock: TokioMutex<()>,
    shutdown: CancellationToken,
}

impl fmt::Debug for PluginClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (manifest, negotiated) = {
            let state = crate::lock_unpoisoned(&self.handshake);
            (Arc::clone(&state.manifest), state.negotiated.clone())
        };
        f.debug_struct("PluginClient")
            .field("manifest", &manifest)
            .field("negotiated", &negotiated)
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
        let transport = PluginTransport::spawn(config, Arc::clone(&callback))?;
        Self::from_transport(
            transport,
            Some(SpawnSource {
                config: config.clone(),
                callback,
            }),
            PluginInitOptions {
                plugin_config: config.config.clone(),
                timeout: config.timeout(),
                startup_timeout: config.startup_timeout(),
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
        let timeout = timeout.into();
        let transport = PluginTransport::from_io(reader, writer, callback);
        Self::from_transport(
            transport,
            None,
            PluginInitOptions {
                plugin_config,
                timeout,
                startup_timeout: Some(lifecycle_timeout(timeout)),
            },
        )
        .await
    }

    async fn from_transport(
        transport: PluginTransport,
        spawn_source: Option<SpawnSource>,
        options: PluginInitOptions,
    ) -> Result<Self, PluginError> {
        let (manifest, negotiated) = initialize_transport(&transport, &options, None).await?;

        Ok(Self {
            handshake: StdMutex::new(HandshakeState {
                manifest: Arc::new(manifest),
                negotiated,
            }),
            timeout: options.timeout,
            next_id: AtomicU64::new(2),
            spawn_source,
            restart_backoffs: DEFAULT_RESTART_BACKOFFS,
            lifecycle_tx: None,
            slot: StdMutex::new(TransportSlot {
                generation: 0,
                transport: Arc::new(transport),
                health: HealthState::Healthy,
            }),
            restart_lock: TokioMutex::new(()),
            shutdown: CancellationToken::new(),
        })
    }

    /// Overrides the exponential backoff delays used for automatic restarts after crashes.
    #[must_use]
    pub const fn with_restart_backoffs(
        mut self,
        backoffs: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS],
    ) -> Self {
        self.restart_backoffs = backoffs;
        self
    }

    /// Attaches an observer channel receiving [`PluginLifecycleEvent`] notifications on restart
    /// attempts, recovery, and unavailability.
    #[must_use]
    pub fn with_lifecycle_sender(
        mut self,
        tx: mpsc::UnboundedSender<PluginLifecycleEvent>,
    ) -> Self {
        self.lifecycle_tx = Some(tx);
        self
    }

    fn emit_lifecycle(&self, event: PluginLifecycleEvent) {
        if let Some(tx) = &self.lifecycle_tx {
            _ = tx.send(event);
        }
    }

    /// Returns the latest [`PluginManifest`] snapshot advertised by the plugin.
    pub fn manifest(&self) -> Arc<PluginManifest> {
        Arc::clone(&crate::lock_unpoisoned(&self.handshake).manifest)
    }

    fn manifest_name(&self) -> String {
        crate::lock_unpoisoned(&self.handshake)
            .manifest
            .name
            .clone()
    }

    fn replace_handshake(&self, manifest: PluginManifest, negotiated: NegotiatedProtocol) {
        *crate::lock_unpoisoned(&self.handshake) = HandshakeState {
            manifest: Arc::new(manifest),
            negotiated,
        };
    }

    /// Returns the protocol version and capabilities negotiated during the latest `initialize`.
    pub fn negotiated_protocol(&self) -> NegotiatedProtocol {
        crate::lock_unpoisoned(&self.handshake).negotiated.clone()
    }

    /// Returns `true` if the plugin has been marked unavailable after repeated restart failures.
    pub fn is_unavailable(&self) -> bool {
        matches!(
            crate::lock_unpoisoned(&self.slot).health,
            HealthState::Unavailable { .. }
        )
    }

    #[cfg(test)]
    pub(crate) fn mark_unavailable_for_test(&self, reason: impl Into<String>) {
        crate::lock_unpoisoned(&self.slot).health = HealthState::Unavailable {
            attempts: MAX_PLUGIN_RESTART_ATTEMPTS,
            last_error: reason.into(),
        };
    }

    /// Returns the last restart failure reason if this plugin is currently marked unavailable.
    pub fn unavailable_reason(&self) -> Option<String> {
        match &crate::lock_unpoisoned(&self.slot).health {
            HealthState::Unavailable { last_error, .. } => Some(last_error.clone()),
            HealthState::Healthy | HealthState::ShutDown => None,
        }
    }

    /// Immediately restarts a subprocess-backed plugin without waiting for backoff delays,
    /// clearing any unavailable state on success.
    pub async fn reload(&self) -> Result<(), PluginError> {
        let Some(source) = &self.spawn_source else {
            return Err(PluginError::Protocol(
                "cannot reload stream-backed plugin without a spawn command".into(),
            ));
        };

        let _restart_guard = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(PluginError::Closed),
            guard = self.restart_lock.lock() => guard,
        };
        let old_transport = {
            let slot = crate::lock_unpoisoned(&self.slot);
            if matches!(slot.health, HealthState::ShutDown) {
                return Err(PluginError::Closed);
            }
            Arc::clone(&slot.transport)
        };
        _ = old_transport.shutdown_child().await;

        match self.spawn_and_init(source, Some(&self.shutdown)).await {
            Ok((new_transport, new_manifest, new_negotiated)) => {
                _ = self.install_restarted_transport(new_transport).await?;
                self.replace_handshake(new_manifest, new_negotiated);
                self.emit_lifecycle(PluginLifecycleEvent::Restarted {
                    plugin: self.manifest_name(),
                });
                Ok(())
            }

            Err(err) => {
                let attempts = match &crate::lock_unpoisoned(&self.slot).health {
                    HealthState::Unavailable { attempts, .. } => *attempts,
                    HealthState::Healthy | HealthState::ShutDown => 1,
                };
                _ = self.mark_unavailable(attempts, err.to_string());
                Err(err)
            }
        }
    }

    /// Sends an arbitrary JSON-RPC request to the plugin with an optional per-call timeout
    /// override.
    pub async fn call_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        let transport = Arc::clone(&crate::lock_unpoisoned(&self.slot).transport);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        transport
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
        let transport = Arc::clone(&crate::lock_unpoisoned(&self.slot).transport);
        transport.send_notification(method, params)
    }

    /// Invokes a plugin tool via `tool/call` with optional working directory, caller metadata, and
    /// cancellation controls.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        options: ToolCallOptions<'_>,
    ) -> Result<ToolOutput, PluginError> {
        let params = serde_json::to_value(ToolCallParams {
            name: name.to_owned(),
            arguments,
            cwd: options.cwd.map(Path::to_path_buf),
            trusted: options.trusted,
            session_id: options.session_id.map(str::to_owned),
            agent_id: options.agent_id.map(str::to_owned),
        })?;

        let replay = if self.is_read_only_tool(name) {
            CrashReplay::AllowIfReadOnlyTool(name)
        } else {
            CrashReplay::ForbidTool(name)
        };
        let result = self
            .request_with_cancel("tool/call", params, options.cancel, replay)
            .await?;
        let parsed: ToolCallResult = serde_json::from_value(result)?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
            display: parsed.display,
        })
    }

    fn with_tool_definition<T>(
        &self,
        name: &str,
        f: impl FnOnce(&ToolDefinition) -> T,
    ) -> Option<T> {
        crate::lock_unpoisoned(&self.handshake)
            .manifest
            .tools
            .iter()
            .rfind(|tool| tool.name == name)
            .map(f)
    }

    /// Returns the current [`ToolDefinition`] advertised by the plugin's live manifest for `name`,
    /// or `None` if the tool is not advertised (for example after a restart removed it).
    #[must_use]
    pub fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        self.with_tool_definition(name, Clone::clone)
    }

    /// Returns `true` if `name` is currently advertised in the plugin's live manifest.
    #[must_use]
    pub fn has_tool(&self, name: &str) -> bool {
        self.with_tool_definition(name, |_| ()).is_some()
    }

    fn is_read_only_tool(&self, name: &str) -> bool {
        self.with_tool_definition(name, |tool| tool.read_only)
            .unwrap_or(false)
    }

    fn allows_crash_replay(&self, replay: CrashReplay<'_>) -> bool {
        match replay {
            CrashReplay::Allow => true,
            CrashReplay::AllowIfReadOnlyTool(name) => self.is_read_only_tool(name),
            CrashReplay::Forbid | CrashReplay::ForbidTool(_) => false,
        }
    }

    fn validate_post_restart(&self, replay: CrashReplay<'_>) -> Result<(), PluginError> {
        match replay {
            CrashReplay::Allow | CrashReplay::Forbid => Ok(()),
            CrashReplay::AllowIfReadOnlyTool(name) => {
                if !self.has_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` was removed after restart"
                    )));
                }
                if !self.is_read_only_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` is no longer read-only after restart"
                    )));
                }
                Ok(())
            }
            CrashReplay::ForbidTool(name) => {
                if !self.has_tool(name) {
                    return Err(PluginError::Protocol(format!(
                        "plugin tool `{name}` was removed after restart"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Queries the plugin's current slash commands via optional `command/list`.
    ///
    /// If the plugin does not implement `command/list` (returns `-32601`), falls back to the static
    /// commands advertised in [`PluginManifest::commands`].
    pub async fn list_commands(&self) -> Result<Vec<PluginCommand>, PluginError> {
        match self
            .request("command/list", json!({}), CrashReplay::Allow)
            .await
        {
            Ok(result) => {
                let parsed: CommandListResult = serde_json::from_value(result)?;
                Ok(parsed.commands)
            }

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(self.manifest().commands.clone()),

            Err(err) => Err(err),
        }
    }

    /// Invokes a plugin slash command with raw arguments, runtime context, and optional workspace
    /// trust state via `command/invoke`.
    pub async fn invoke_command(
        &self,
        name: &str,
        args: &str,
        context: &PluginCommandContext,
        trusted: Option<bool>,
    ) -> Result<PluginCommandOutput, PluginError> {
        let params = serde_json::to_value(CommandInvokeParams {
            name: name.to_owned(),
            args: args.to_owned(),
            context: context.clone(),
            trusted,
        })?;
        let result = self
            .request("command/invoke", params, CrashReplay::Forbid)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Invokes a subscribed lifecycle hook via `hook/invoke`.
    pub async fn invoke_hook(&self, input: &HookInput) -> Result<PluginHookResult, PluginError> {
        let params = serde_json::to_value(input)?;
        let result = self
            .request("hook/invoke", params, CrashReplay::Forbid)
            .await?;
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
        match self
            .request("prompt/sections", raw_params, CrashReplay::Allow)
            .await
        {
            Ok(result) => {
                let parsed: PromptSectionsResult = serde_json::from_value(result)?;
                Ok(parsed.sections)
            }

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(self.manifest().prompt_sections.clone()),

            Err(err) => Err(err),
        }
    }

    /// Converts an attachment into one or more [`ContentBlock`]s via `attachment/convert`.
    pub async fn convert_attachment(
        &self,
        params: &AttachmentConvertParams,
    ) -> Result<Vec<ContentBlock>, PluginError> {
        let raw_params = serde_json::to_value(params)?;
        let result = self
            .request("attachment/convert", raw_params, CrashReplay::Allow)
            .await?;
        let parsed: AttachmentConvertResult<ContentBlock> = serde_json::from_value(result)?;
        Ok(parsed.blocks)
    }

    /// Requests a custom conversation compaction summary via `compaction/compact`.
    pub async fn compact(
        &self,
        params: &CompactionRpcParams,
    ) -> Result<CompactionRpcResult, PluginError> {
        let raw_params = serde_json::to_value(params)?;
        let result = self
            .request("compaction/compact", raw_params, CrashReplay::Forbid)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Requests cancellation of an active background task via `task/cancel`.
    pub async fn cancel_task(&self, task_id: &str) -> Result<TaskCancelResult, PluginError> {
        let params = serde_json::to_value(TaskCancelParams {
            task_id: task_id.to_owned(),
        })?;
        let result = self
            .request(METHOD_TASK_CANCEL, params, CrashReplay::Forbid)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Requests restarting a single managed sub-service via `service/restart` and refreshes the
    /// cached [`PluginManifest`] snapshot on success.
    pub async fn restart_service(
        &self,
        service: &str,
    ) -> Result<ServiceRestartResult, PluginError> {
        let params = serde_json::to_value(ServiceRestartParams {
            name: service.to_owned(),
        })?;
        let result = self
            .request(METHOD_SERVICE_RESTART, params, CrashReplay::Forbid)
            .await?;
        let parsed: ServiceRestartResult = serde_json::from_value(result)?;
        {
            let mut guard = crate::lock_unpoisoned(&self.handshake);
            if let Some(refreshed) = &parsed.manifest {
                guard.manifest = Arc::new(refreshed.clone());
            } else {
                let mut updated = (*guard.manifest).clone();
                if let Some(existing) = updated
                    .services
                    .iter_mut()
                    .find(|entry| entry.name == parsed.service.name)
                {
                    *existing = parsed.service.clone();
                } else {
                    updated.services.push(parsed.service.clone());
                }
                guard.manifest = Arc::new(updated);
            }
        }
        Ok(parsed)
    }

    /// Sends a graceful `shutdown` request to the plugin, closes stdin, and escalates to
    /// process-group termination if the child does not exit within the grace period.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        {
            let mut slot = crate::lock_unpoisoned(&self.slot);
            slot.health = HealthState::ShutDown;
        }
        self.shutdown.cancel();

        let _restart_guard = self.restart_lock.lock().await;
        let transport = Arc::clone(&crate::lock_unpoisoned(&self.slot).transport);
        if transport.is_closed() {
            let exit_status = transport.shutdown_child().await;
            log_nonzero_shutdown_exit(&self.manifest_name(), exit_status, &transport);
            return Ok(());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let result = transport
            .send_request(RpcCall {
                id,
                method: "shutdown",
                params: json!({}),
                timeout: Some(lifecycle_timeout(self.timeout)),
                cancel: None,
            })
            .await;
        let exit_status = transport.shutdown_child().await;
        log_nonzero_shutdown_exit(&self.manifest_name(), exit_status, &transport);
        match result {
            Ok(_) | Err(PluginError::Closed) => Ok(()),
            Err(PluginError::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        replay: CrashReplay<'_>,
    ) -> Result<Value, PluginError> {
        self.request_with_cancel(method, params, None, replay).await
    }

    async fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        cancel: Option<&CancellationToken>,
        replay: CrashReplay<'_>,
    ) -> Result<Value, PluginError> {
        let (generation, transport) = {
            let slot = crate::lock_unpoisoned(&self.slot);
            match &slot.health {
                HealthState::Healthy => (slot.generation, Arc::clone(&slot.transport)),
                HealthState::Unavailable {
                    attempts,
                    last_error,
                } => {
                    return Err(PluginError::Unavailable {
                        plugin: self.manifest_name(),
                        attempts: *attempts,
                        last_error: last_error.clone(),
                    });
                }
                HealthState::ShutDown => return Err(PluginError::Closed),
            }
        };

        if transport.is_closed() {
            if self.spawn_source.is_none() {
                return Err(PluginError::Closed);
            }
            let new_transport = self.ensure_restarted(generation, cancel).await?;
            self.validate_post_restart(replay)?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            return new_transport
                .send_request(RpcCall {
                    id,
                    method,
                    params,
                    timeout: self.timeout,
                    cancel,
                })
                .await;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match transport
            .send_request_tracked(RpcCall {
                id,
                method,
                params: params.clone(),
                timeout: self.timeout,
                cancel,
            })
            .await
        {
            Ok(value) => Ok(value),
            Err(failure)
                if is_restartable_transport_error(&failure.error) && transport.is_closed() =>
            {
                if self.spawn_source.is_none() {
                    return Err(failure.error);
                }
                let new_transport = self.ensure_restarted(generation, cancel).await?;
                self.validate_post_restart(replay)?;
                if failure.sent && !self.allows_crash_replay(replay) {
                    return Err(failure.error);
                }
                let retry_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                new_transport
                    .send_request(RpcCall {
                        id: retry_id,
                        method,
                        params,
                        timeout: self.timeout,
                        cancel,
                    })
                    .await
            }
            Err(failure) => Err(failure.error),
        }
    }

    async fn ensure_restarted(
        &self,
        failed_generation: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Arc<PluginTransport>, PluginError> {
        let _restart_guard = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(PluginError::Closed),
            () = crate::cancelled_or_pending(cancel) => return Err(PluginError::Cancelled),
            guard = self.restart_lock.lock() => guard,
        };

        let old_transport = {
            let slot = crate::lock_unpoisoned(&self.slot);
            match &slot.health {
                HealthState::ShutDown => return Err(PluginError::Closed),
                HealthState::Unavailable {
                    attempts,
                    last_error,
                } => {
                    return Err(PluginError::Unavailable {
                        plugin: self.manifest_name(),
                        attempts: *attempts,
                        last_error: last_error.clone(),
                    });
                }
                HealthState::Healthy => {
                    if slot.generation != failed_generation && !slot.transport.is_closed() {
                        return Ok(Arc::clone(&slot.transport));
                    }
                    Arc::clone(&slot.transport)
                }
            }
        };

        let Some(source) = &self.spawn_source else {
            return Err(PluginError::Closed);
        };

        let exit_status = old_transport.shutdown_child().await;
        log_unexpected_plugin_exit(&self.manifest_name(), exit_status, &old_transport);

        let mut last_error = String::new();
        let max_attempts = self.restart_backoffs.len();
        let mut lifecycle_guard = RestartLifecycleGuard::new(self);
        for (idx, delay) in self.restart_backoffs.iter().copied().enumerate() {
            if self.shutdown.is_cancelled() {
                return Err(PluginError::Closed);
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(PluginError::Cancelled);
            }

            let attempt = idx + 1;
            let plugin_name = self.manifest_name();
            self.emit_lifecycle(PluginLifecycleEvent::Restarting {
                plugin: plugin_name.clone(),
                attempt,
                max_attempts,
            });
            lifecycle_guard.arm();
            tracing::warn!(
                plugin = %plugin_name,
                attempt,
                max_attempts,
                delay_ms = delay.as_millis(),
                "restarting crashed plugin"
            );

            self.wait_restart_backoff(delay, cancel).await?;

            match self.spawn_and_init_cancellable(source, cancel).await {
                Ok((new_transport, new_manifest, new_negotiated)) => {
                    return self
                        .finish_restart_success(
                            new_transport,
                            new_manifest,
                            new_negotiated,
                            attempt,
                            &mut lifecycle_guard,
                        )
                        .await;
                }
                Err(PluginError::Closed) if self.shutdown.is_cancelled() => {
                    return Err(PluginError::Closed);
                }
                Err(PluginError::Cancelled) => {
                    return Err(PluginError::Cancelled);
                }
                Err(err) => {
                    tracing::warn!(
                        plugin = %plugin_name,
                        attempt,
                        max_attempts,
                        error = %err,
                        "plugin restart attempt failed"
                    );
                    last_error = err.to_string();
                }
            }
        }

        if self.mark_unavailable(max_attempts, last_error.clone()) {
            lifecycle_guard.disarm();
        }

        Err(PluginError::Unavailable {
            plugin: self.manifest_name(),
            attempts: max_attempts,
            last_error,
        })
    }

    async fn wait_restart_backoff(
        &self,
        delay: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), PluginError> {
        if !delay.is_zero() {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => Err(PluginError::Closed),
                () = crate::cancelled_or_pending(cancel) => Err(PluginError::Cancelled),
                () = tokio::time::sleep(delay) => Ok(()),
            }
        } else if self.shutdown.is_cancelled() {
            Err(PluginError::Closed)
        } else if cancel.is_some_and(CancellationToken::is_cancelled) {
            Err(PluginError::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn spawn_and_init_cancellable(
        &self,
        source: &SpawnSource,
        cancel: Option<&CancellationToken>,
    ) -> Result<(PluginTransport, PluginManifest, NegotiatedProtocol), PluginError> {
        let attempt_cancel = self.shutdown.child_token();
        let _forward_guard = cancel.map(|caller| {
            let caller = caller.clone();
            let target = attempt_cancel.clone();
            AbortOnDrop(tokio::spawn(async move {
                caller.cancelled().await;
                target.cancel();
            }))
        });
        self.spawn_and_init(source, Some(&attempt_cancel)).await
    }

    async fn spawn_and_init(
        &self,
        source: &SpawnSource,
        cancel: Option<&CancellationToken>,
    ) -> Result<(PluginTransport, PluginManifest, NegotiatedProtocol), PluginError> {
        let transport = PluginTransport::spawn(&source.config, Arc::clone(&source.callback))?;
        let options = PluginInitOptions {
            plugin_config: source.config.config.clone(),
            timeout: self.timeout,
            startup_timeout: source.config.startup_timeout(),
        };
        match initialize_transport(&transport, &options, cancel).await {
            Ok((manifest, negotiated)) => Ok((transport, manifest, negotiated)),
            Err(PluginError::Cancelled) if self.shutdown.is_cancelled() => Err(PluginError::Closed),
            Err(err) => Err(err),
        }
    }

    async fn finish_restart_success(
        &self,
        new_transport: PluginTransport,
        new_manifest: PluginManifest,
        new_negotiated: NegotiatedProtocol,
        attempt: usize,
        lifecycle_guard: &mut RestartLifecycleGuard<'_>,
    ) -> Result<Arc<PluginTransport>, PluginError> {
        let installed = self.install_restarted_transport(new_transport).await?;
        self.replace_handshake(new_manifest, new_negotiated);
        let updated_name = self.manifest_name();
        lifecycle_guard.disarm();
        self.emit_lifecycle(PluginLifecycleEvent::Restarted {
            plugin: updated_name.clone(),
        });
        tracing::info!(
            plugin = %updated_name,
            attempt,
            "plugin restarted successfully"
        );
        Ok(installed)
    }

    async fn install_restarted_transport(
        &self,
        new_transport: PluginTransport,
    ) -> Result<Arc<PluginTransport>, PluginError> {
        let new_transport = Arc::new(new_transport);
        let shut_down = {
            let mut slot = crate::lock_unpoisoned(&self.slot);
            if matches!(slot.health, HealthState::ShutDown) {
                true
            } else {
                slot.generation += 1;
                slot.transport = Arc::clone(&new_transport);
                slot.health = HealthState::Healthy;
                false
            }
        };
        if shut_down {
            _ = new_transport.shutdown_child().await;
            return Err(PluginError::Closed);
        }
        Ok(new_transport)
    }

    fn mark_unavailable(&self, attempts: usize, reason: String) -> bool {
        let marked = {
            let mut slot = crate::lock_unpoisoned(&self.slot);
            if matches!(slot.health, HealthState::ShutDown) {
                false
            } else {
                slot.health = HealthState::Unavailable {
                    attempts,
                    last_error: reason.clone(),
                };
                true
            }
        };
        if marked {
            self.emit_lifecycle(PluginLifecycleEvent::Unavailable {
                plugin: self.manifest_name(),
                reason,
            });
        }
        marked
    }
}

struct RestartLifecycleGuard<'a> {
    client: &'a PluginClient,
    active: bool,
}

impl<'a> RestartLifecycleGuard<'a> {
    const fn new(client: &'a PluginClient) -> Self {
        Self {
            client,
            active: false,
        }
    }

    const fn arm(&mut self) {
        self.active = true;
    }

    const fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for RestartLifecycleGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.client
                .emit_lifecycle(PluginLifecycleEvent::RestartCancelled {
                    plugin: self.client.manifest_name(),
                });
        }
    }
}

async fn initialize_transport(
    transport: &PluginTransport,
    options: &PluginInitOptions,
    cancel: Option<&CancellationToken>,
) -> Result<(PluginManifest, NegotiatedProtocol), PluginError> {
    let plugin_config = if options.plugin_config.is_null() {
        json!({})
    } else {
        options.plugin_config.clone()
    };

    let init_params = serde_json::to_value(InitializeParams {
        protocol_version: PROTOCOL_VERSION,
        supported_protocol_versions: SUPPORTED_PROTOCOL_VERSIONS.to_vec(),
        capabilities: HostCapabilities::v1_default(),
        config: plugin_config,
    })?;

    let init_result = match transport
        .send_request(RpcCall {
            id: 1,
            method: "initialize",
            params: init_params,
            timeout: options.startup_timeout,
            cancel,
        })
        .await
    {
        Ok(res) => res,
        Err(err) => {
            let exit_status = transport.shutdown_child().await;
            log_plugin_init_failure(transport, exit_status, &err);
            return Err(err);
        }
    };
    let manifest: PluginManifest = match serde_json::from_value(init_result) {
        Ok(manifest) => manifest,
        Err(err) => {
            let plugin_err = PluginError::Serialize(err);
            let exit_status = transport.shutdown_child().await;
            log_plugin_init_failure(transport, exit_status, &plugin_err);
            return Err(plugin_err);
        }
    };
    let negotiated = match negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, &manifest) {
        Ok(negotiated) => negotiated,
        Err(err) => {
            let plugin_err = PluginError::IncompatibleProtocol(err);
            let exit_status = transport.shutdown_child().await;
            log_plugin_init_failure(transport, exit_status, &plugin_err);
            return Err(plugin_err);
        }
    };
    Ok((manifest, negotiated))
}

fn log_plugin_init_failure(
    transport: &PluginTransport,
    exit_status: Option<ExitStatus>,
    err: &PluginError,
) {
    if matches!(err, PluginError::Cancelled) {
        return;
    }
    let Some(plugin) = transport.plugin_name() else {
        return;
    };
    let stderr_tail = transport.stderr_tail();
    tracing::error!(
        plugin = %plugin,
        exit_status = exit_status.map(tracing::field::display),
        error = %err,
        stderr_tail = stderr_tail.as_deref(),
        "plugin failed to initialize"
    );
}

fn log_unexpected_plugin_exit(
    plugin: &str,
    exit_status: Option<ExitStatus>,
    transport: &PluginTransport,
) {
    let stderr_tail = transport.stderr_tail();
    if stderr_tail.is_none() && exit_status.is_none_or(|status| status.success()) {
        return;
    }
    tracing::warn!(
        plugin = %plugin,
        exit_status = exit_status.map(tracing::field::display),
        stderr_tail = stderr_tail.as_deref(),
        "plugin process exited unexpectedly"
    );
}

fn log_nonzero_shutdown_exit(
    plugin: &str,
    exit_status: Option<ExitStatus>,
    transport: &PluginTransport,
) {
    let Some(status) = exit_status else {
        return;
    };
    if status.success() {
        return;
    }
    let stderr_tail = transport.stderr_tail();
    tracing::warn!(
        plugin = %plugin,
        exit_status = %status,
        stderr_tail = stderr_tail.as_deref(),
        "plugin exited with non-zero status during shutdown"
    );
}

const fn is_restartable_transport_error(err: &PluginError) -> bool {
    matches!(
        err,
        PluginError::Closed
            | PluginError::Io(_)
            | PluginError::Serialize(_)
            | PluginError::Protocol(_)
    )
}

fn lifecycle_timeout(timeout: Option<Duration>) -> Duration {
    timeout.unwrap_or(Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS))
}

/// [`Tool`] adapter backed by a remote tool hosted in a [`PluginClient`].
pub struct PluginTool {
    client: Arc<PluginClient>,
    fallback_spec: ToolDefinition,
}

impl PluginTool {
    /// Creates a new [`PluginTool`] delegating `spec` to `client`.
    pub fn new(client: Arc<PluginClient>, spec: ToolDefinition) -> Self {
        Self {
            client,
            fallback_spec: spec,
        }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn spec(&self) -> ToolSpec {
        self.client
            .tool_definition(&self.fallback_spec.name)
            .unwrap_or_else(|| {
                let mut removed = self.fallback_spec.clone();
                removed.read_only = false;
                removed
            })
    }

    fn is_available(&self) -> bool {
        self.client.has_tool(&self.fallback_spec.name)
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        if !self.client.has_tool(&self.fallback_spec.name) {
            return Err(ToolError::NotFound(self.fallback_spec.name.clone()));
        }

        let options = ToolCallOptions {
            cwd: Some(ctx.cwd.as_path()),
            trusted: ctx.trusted,
            cancel: Some(&ctx.cancel),
            session_id: ctx.session_id.as_deref(),
            agent_id: ctx.agent_id.as_deref(),
        };

        match self
            .client
            .call_tool(&self.fallback_spec.name, args, options)
            .await
        {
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
        let names: Vec<String> = self
            .plugins
            .iter()
            .map(|p| p.manifest().name.clone())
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

    /// Returns the number of registered plugins currently marked unavailable.
    #[must_use]
    pub fn unavailable_count(&self) -> usize {
        self.plugins.iter().filter(|p| p.is_unavailable()).count()
    }

    /// Returns the manifest names of registered plugins currently marked unavailable, in
    /// registration order.
    #[must_use]
    pub fn unavailable_plugins(&self) -> Vec<String> {
        self.plugins
            .iter()
            .filter(|p| p.is_unavailable())
            .map(|p| p.manifest().name.clone())
            .collect()
    }

    /// Returns the first registered plugin advertising `compaction = true` in its manifest.
    pub fn find_compactor(&self) -> Option<&Arc<PluginClient>> {
        self.plugins.iter().find(|p| p.manifest().compaction)
    }

    /// Requests cancellation of `task_id` on the registered plugin named `plugin_name`.
    ///
    /// Returns `Ok(TaskCancelResult { cancelled: false })` if no plugin with `plugin_name` is
    /// registered.
    pub async fn cancel_task(
        &self,
        plugin_name: &str,
        task_id: &str,
    ) -> Result<TaskCancelResult, PluginError> {
        let Some(client) = self.get(plugin_name) else {
            return Ok(TaskCancelResult { cancelled: false });
        };
        client.cancel_task(task_id).await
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

#[cfg(test)]
mod tests;
