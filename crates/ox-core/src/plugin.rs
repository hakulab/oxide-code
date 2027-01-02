//! Long-lived stdio JSON-RPC 2.0 plugin host and tool bridge.

mod lifecycle;
mod manager;
mod protocol;
mod transport;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio_util::sync::CancellationToken;

use self::lifecycle::{
    CrashReplay, HealthState, initialize_transport, is_restartable_transport_error,
    lifecycle_timeout, log_nonzero_shutdown_exit,
};
use self::transport::{PluginTransport, RpcCall, RpcDetach};
use crate::attachments::decoded_base64_len;
use crate::hooks::HookInput;
use crate::message::{AttachmentSource, ContentBlock, Message, Role, format_server_tool_result};
use crate::prompt::PromptSection;
use crate::tools::ToolOutput;

pub use ox_jsonrpc::{
    INVALID_PARAMS as RPC_INVALID_PARAMS, METHOD_NOT_FOUND as RPC_METHOD_NOT_FOUND, RpcError,
};
pub use ox_protocol::plugin::{
    AUTH_REQUIRED_ERROR_CODE, AttachmentConvertParams, AttachmentConvertResult, AuthAccountParams,
    AuthChallengeParams, AuthLoginParams, AuthLoginResult, AuthLogoutResult, AuthResolveParams,
    AuthResolveResult, AuthStatusResult, CANCEL_REQUEST_METHOD, CancelRequestParams,
    CommandInvokeParams, CommandListResult, CompactionRpcParams, CompactionRpcResult,
    DEFAULT_PLUGIN_TIMEOUT_MS, EnqueueDelivery, FileChangeSnapshot, HOST_METHOD_ASK_PERMISSION,
    HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT, HOST_METHOD_ENQUEUE_PROMPT,
    HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_COMMANDS, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
    HOST_METHOD_NOTICE, HOST_METHOD_SELECT, HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE,
    HostActionInfo, HostAskPermissionParams, HostAskPermissionResult, HostCapabilities,
    HostCommandInfo, HostCompleteParams, HostCompleteResult, HostEmitHintResult,
    HostEnqueuePromptParams, HostEnqueuePromptResult, HostInvokeToolParams, HostInvokeToolResult,
    HostListCommandsParams, HostListCommandsResult, HostListPeersParams, HostListPeersResult,
    HostLogLevel, HostLogParams, HostNoticeParams, HostRequest, HostSelectItem, HostSelectParams,
    HostSelectResult, HostSendMessageParams, HostSendMessageResult, HostStandingStateParams,
    InitializeParams, METHOD_AUTH_CHALLENGE, METHOD_AUTH_LOGIN, METHOD_AUTH_LOGOUT,
    METHOD_AUTH_RESOLVE, METHOD_AUTH_STATUS, METHOD_PROMPT_SUGGEST, METHOD_SERVICE_RESTART,
    METHOD_STATS_SUMMARY, METHOD_TASK_CANCEL, METHOD_TASK_DETACH, METHOD_TASK_FINISHED,
    METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, NegotiatedProtocol, PROTOCOL_VERSION, PeerSessionInfo,
    PluginCapabilities, PluginCommand, PluginCommandArg, PluginCommandContext, PluginCommandOutput,
    PluginCommandOutputMode, PluginConfig, PluginDiagnostic, PluginDiagnosticStatus, PluginHint,
    PluginHookResult, PluginHookSubscription, PluginManifest, PluginNoticeSeverity,
    PluginServiceState, PluginServiceStatus, PromptSectionsParams, PromptSectionsResult,
    PromptSuggestParams, PromptSuggestResult, ProtocolVersionMismatch, ProviderWireHints,
    REQUEST_CANCELLED, ReasoningEffort, SUPPORTED_PROTOCOL_VERSIONS, ServiceRestartParams,
    ServiceRestartResult, SessionContextSnapshot, StatsSummaryParams, StatsSummaryResult,
    StatsWindow, TaskCancelParams, TaskCancelResult, TaskDetachParams, TaskDetachResult,
    TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams,
    ToolCallParams, ToolCallResult, ToolDefinition, WireAttachmentSource, WireContentBlock,
    WireMessage, WireRole, negotiate_protocol,
};

/// Stable `host/notice` key used when forwarding `auth/challenge` notifications.
pub const AUTH_CHALLENGE_NOTICE_KEY: &str = "auth.challenge";

pub use self::lifecycle::{
    DEFAULT_RESTART_BACKOFFS, HEALTHY_RESTART_RESET_DURATION, MAX_PLUGIN_RESTART_ATTEMPTS,
    PluginLifecycleEvent,
};
pub use self::manager::{
    PluginManager, PluginTool, is_executable_file, register_plugin_tools, resolve_plugin_binary,
    resolve_plugin_binary_in,
};
pub use self::protocol::PluginError;

/// Host-side handler for bidirectional JSON-RPC requests initiated by a plugin.
#[async_trait]
pub trait HostCallback: Send + Sync {
    /// Handles a plugin-initiated JSON-RPC request such as `host/log`, `host/ask_permission`,
    /// `host/invoke_tool`, `host/complete`, `host/emit_hint`, `host/notice`,
    /// `host/standing_state`, `host/enqueue_prompt`, `host/send_message`, `host/list_peers`,
    /// `host/select`, or `host/list_commands`.
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError>;

    /// Handles a plugin-initiated JSON-RPC request with a [`CancellationToken`] that fires when
    /// the plugin sends `$/cancelRequest` for the matching callback ID or disconnects.
    async fn handle_request_cancellable(
        &self,
        method: &str,
        params: Value,
        _cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        self.handle_request(method, params).await
    }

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
    /// Optional detach token that sends `task/detach` while awaiting `tool/call`.
    pub detach: Option<&'a CancellationToken>,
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

    /// Sets the detach token for the in-flight `tool/call` request.
    #[must_use]
    pub const fn with_detach(mut self, detach: &'a CancellationToken) -> Self {
        self.detach = Some(detach);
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

/// Plugin notice update or clear emitted via `host/notice`, attributed to its owning plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginNoticeEvent {
    /// Host-attributed plugin name.
    pub plugin_name: String,
    /// Notice parameters from the `host/notice` notification or request.
    pub params: HostNoticeParams,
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
    workdir: Option<PathBuf>,
    callback: Arc<dyn HostCallback>,
}

struct ClientState {
    generation: u64,
    transport: Arc<PluginTransport>,
    health: HealthState,
    healthy_since: tokio::time::Instant,
    consecutive_restart_failures: usize,
    manifest: Arc<PluginManifest>,
    negotiated: NegotiatedProtocol,
}

/// Long-lived bidirectional NDJSON JSON-RPC 2.0 client for a single plugin subprocess.
pub struct PluginClient {
    state: StdMutex<ClientState>,
    timeout: Option<Duration>,
    next_id: AtomicU64,
    spawn_source: Option<SpawnSource>,
    restart_backoffs: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS],
    lifecycle_tx: Option<mpsc::UnboundedSender<PluginLifecycleEvent>>,
    restart_lock: TokioMutex<()>,
    shutdown: CancellationToken,
}

impl fmt::Debug for PluginClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (manifest, negotiated) = {
            let state = lock_unpoisoned(&self.state);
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
        Self::spawn_in_dir_cancellable(config, None, callback, None).await
    }

    /// Spawns a plugin subprocess and completes `initialize` with optional cancellation.
    ///
    /// Returns [`PluginError::Cancelled`] without spawning if `cancel` is already triggered. When
    /// `cancel` fires mid-handshake, aborts `initialize`, shuts down and reaps the child process,
    /// and returns [`PluginError::Cancelled`].
    pub async fn spawn_cancellable(
        config: &PluginConfig,
        callback: Arc<dyn HostCallback>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self, PluginError> {
        Self::spawn_in_dir_cancellable(config, None, callback, cancel).await
    }

    /// Spawns a plugin subprocess in an optional working directory and completes `initialize`.
    ///
    /// When `workdir` is `Some(dir)` and `dir` exists as a directory, the subprocess runs with
    /// `dir` as its working directory and preserves that directory across automatic crash restarts
    /// and [`Self::reload`]. When `workdir` is `None` or does not exist as a directory, the child
    /// inherits the host process working directory.
    pub async fn spawn_in_dir(
        config: &PluginConfig,
        workdir: Option<&Path>,
        callback: Arc<dyn HostCallback>,
    ) -> Result<Self, PluginError> {
        Self::spawn_in_dir_cancellable(config, workdir, callback, None).await
    }

    /// Spawns a plugin subprocess in an optional working directory and completes `initialize` with
    /// optional cancellation.
    ///
    /// Combines the working-directory semantics of [`Self::spawn_in_dir`] with the cancellation
    /// semantics of [`Self::spawn_cancellable`].
    pub async fn spawn_in_dir_cancellable(
        config: &PluginConfig,
        workdir: Option<&Path>,
        callback: Arc<dyn HostCallback>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self, PluginError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(PluginError::Cancelled);
        }
        let transport = PluginTransport::spawn(config, workdir, Arc::clone(&callback))?;
        Self::from_transport(
            transport,
            Some(SpawnSource {
                config: config.clone(),
                workdir: workdir.map(Path::to_path_buf),
                callback,
            }),
            PluginInitOptions {
                plugin_config: config.config.clone(),
                timeout: config.timeout(),
                startup_timeout: config.startup_timeout(),
            },
            cancel,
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
            None,
        )
        .await
    }

    /// Overrides the exponential backoff delays used for automatic restarts after crashes.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_restart_backoffs(
        mut self,
        backoffs: [Duration; MAX_PLUGIN_RESTART_ATTEMPTS],
    ) -> Self {
        self.restart_backoffs = backoffs;
        self
    }

    /// Returns the plugin's current manifest name.
    pub fn name(&self) -> String {
        lock_unpoisoned(&self.state).manifest.name.clone()
    }

    /// Returns the latest [`PluginManifest`] snapshot advertised by the plugin.
    pub fn manifest(&self) -> Arc<PluginManifest> {
        Arc::clone(&lock_unpoisoned(&self.state).manifest)
    }

    /// Returns the protocol version and capabilities negotiated during the latest `initialize`.
    pub fn negotiated_protocol(&self) -> NegotiatedProtocol {
        lock_unpoisoned(&self.state).negotiated.clone()
    }

    /// Sends an arbitrary JSON-RPC request to the plugin with an optional per-call timeout
    /// override.
    pub async fn call_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        let transport = Arc::clone(&lock_unpoisoned(&self.state).transport);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        transport
            .send_request(RpcCall {
                id,
                method,
                params,
                timeout: timeout.or(self.timeout),
                cancel: None,
                detach: None,
            })
            .await
    }

    /// Sends an arbitrary JSON-RPC notification (no `id`, no reply expected) to the plugin.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), PluginError> {
        let transport = Arc::clone(&lock_unpoisoned(&self.state).transport);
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
        let params = ToolCallParams {
            name: name.to_owned(),
            arguments,
            cwd: options.cwd.map(Path::to_path_buf),
            trusted: options.trusted,
            session_id: options.session_id.map(str::to_owned),
            agent_id: options.agent_id.map(str::to_owned),
        };

        let replay = if self.is_read_only_tool(name) {
            CrashReplay::AllowIfReadOnlyTool(name)
        } else {
            CrashReplay::ForbidTool(name)
        };
        let parsed: ToolCallResult = self
            .request_typed_with_controls(
                "tool/call",
                &params,
                self.timeout,
                options.cancel,
                options.detach,
                replay,
            )
            .await?;
        Ok(ToolOutput {
            content: parsed.content,
            is_error: parsed.is_error,
            display: parsed.display,
            file_changes: parsed.file_changes,
            context_tags: parsed.context_tags,
        })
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

    /// Queries the plugin's current slash commands via optional `command/list`.
    ///
    /// If the plugin does not implement `command/list` (returns `-32601`), falls back to the static
    /// commands advertised in [`PluginManifest::commands`].
    pub async fn list_commands(&self) -> Result<Vec<PluginCommand>, PluginError> {
        match self
            .request_typed::<_, CommandListResult>("command/list", &json!({}), CrashReplay::Allow)
            .await
        {
            Ok(parsed) => Ok(parsed.commands),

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
        let params = CommandInvokeParams {
            name: name.to_owned(),
            args: args.to_owned(),
            context: context.clone(),
            trusted,
        };
        let output: PluginCommandOutput = self
            .request_typed("command/invoke", &params, CrashReplay::Forbid)
            .await?;
        if let Some(refreshed) = &output.manifest {
            self.apply_refreshed_manifest(refreshed)?;
        }
        Ok(output)
    }

    /// Invokes a subscribed lifecycle hook via `hook/invoke`.
    pub async fn invoke_hook(&self, input: &HookInput) -> Result<PluginHookResult, PluginError> {
        self.invoke_hook_cancellable(input, None).await
    }

    /// Invokes a subscribed lifecycle hook via `hook/invoke` with optional cancellation.
    ///
    /// When `cancel` fires before the plugin replies, sends `$/cancelRequest` for the in-flight
    /// hook request ID and returns [`PluginError::Cancelled`].
    pub async fn invoke_hook_cancellable(
        &self,
        input: &HookInput,
        cancel: Option<&CancellationToken>,
    ) -> Result<PluginHookResult, PluginError> {
        self.request_typed_with_controls(
            "hook/invoke",
            input,
            self.timeout,
            cancel,
            None,
            CrashReplay::Forbid,
        )
        .await
    }

    /// Queries the plugin's dynamic system prompt sections via optional `prompt/sections`.
    ///
    /// If the plugin does not implement `prompt/sections` (returns `-32601`), falls back to the
    /// static sections advertised in [`PluginManifest::prompt_sections`] with empty
    /// [`PromptSectionsResult::context_tags`].
    pub async fn prompt_sections(
        &self,
        params: &PromptSectionsParams,
    ) -> Result<PromptSectionsResult, PluginError> {
        match self
            .request_typed::<_, PromptSectionsResult>("prompt/sections", params, CrashReplay::Allow)
            .await
        {
            Ok(parsed) => Ok(parsed),

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(PromptSectionsResult {
                sections: self.manifest().prompt_sections.clone(),
                context_tags: Vec::new(),
            }),

            Err(err) => Err(err),
        }
    }

    /// Queries refreshed dynamic prompt sections after a manifest update or service restart.
    ///
    /// Returns `None` when the plugin does not advertise `dynamic_prompt_sections` (so callers
    /// fall back to the static manifest sections) or when `prompt/sections` fails (logging a
    /// warning so callers retain their previously cached sections).
    pub async fn refresh_dynamic_prompt_sections(
        &self,
        params: &PromptSectionsParams,
    ) -> Option<Vec<PromptSection>> {
        if !self
            .negotiated_protocol()
            .capabilities
            .dynamic_prompt_sections
        {
            return None;
        }
        match self.prompt_sections(params).await {
            Ok(result) => Some(result.sections),
            Err(err) => {
                let plugin = self.name();
                tracing::warn!(
                    plugin = %plugin,
                    error = %err,
                    "failed to refresh dynamic plugin prompt sections"
                );
                None
            }
        }
    }

    /// Requests an inline ghost-text suggestion via optional `prompt/suggest`.
    ///
    /// Returns `Ok(None)` immediately when the plugin did not advertise
    /// `capabilities.prompt_suggest` or when the plugin replies with `-32601`.
    pub async fn prompt_suggest(
        &self,
        params: &PromptSuggestParams,
    ) -> Result<Option<String>, PluginError> {
        if !self.negotiated_protocol().capabilities.prompt_suggest {
            return Ok(None);
        }
        match self
            .request_typed::<_, PromptSuggestResult>(
                METHOD_PROMPT_SUGGEST,
                params,
                CrashReplay::Allow,
            )
            .await
        {
            Ok(parsed) => Ok(parsed.suggestion),

            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => Ok(None),

            Err(err) => Err(err),
        }
    }

    /// Converts an attachment into one or more [`ContentBlock`]s via `attachment/convert`.
    pub async fn convert_attachment(
        &self,
        params: &AttachmentConvertParams,
    ) -> Result<Vec<ContentBlock>, PluginError> {
        let parsed: AttachmentConvertResult = self
            .request_typed("attachment/convert", params, CrashReplay::Allow)
            .await?;
        parsed
            .blocks
            .into_iter()
            .map(wire_block_to_content_block)
            .collect()
    }

    /// Requests a custom conversation compaction summary via `compaction/compact`.
    pub async fn compact(
        &self,
        params: &CompactionRpcParams,
    ) -> Result<CompactionRpcResult, PluginError> {
        self.request_typed("compaction/compact", params, CrashReplay::Forbid)
            .await
    }

    /// Requests cancellation of an active background task via `task/cancel`.
    pub async fn cancel_task(&self, task_id: &str) -> Result<TaskCancelResult, PluginError> {
        let params = TaskCancelParams {
            task_id: task_id.to_owned(),
            session_id: None,
        };
        self.request_typed(METHOD_TASK_CANCEL, &params, CrashReplay::Forbid)
            .await
    }

    /// Requests restarting a single managed sub-service via `service/restart` and refreshes the
    /// cached [`PluginManifest`] snapshot on success.
    pub async fn restart_service(
        &self,
        service: &str,
    ) -> Result<ServiceRestartResult, PluginError> {
        let params = ServiceRestartParams {
            name: service.to_owned(),
        };
        let parsed: ServiceRestartResult = self
            .request_typed(METHOD_SERVICE_RESTART, &params, CrashReplay::Forbid)
            .await?;
        if let Some(refreshed) = &parsed.manifest {
            self.apply_refreshed_manifest(refreshed)?;
        } else {
            let mut guard = lock_unpoisoned(&self.state);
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
        Ok(parsed)
    }

    /// Queries aggregated usage and spend totals via `stats/summary`.
    pub async fn stats_summary(
        &self,
        params: &StatsSummaryParams,
    ) -> Result<StatsSummaryResult, PluginError> {
        self.request_typed(METHOD_STATS_SUMMARY, params, CrashReplay::Allow)
            .await
    }

    /// Resolves provider credentials and transport overrides via `auth/resolve`.
    ///
    /// Forbids crash replay when `params.force_refresh` is `true` so rotating refresh tokens are
    /// never double-spent across an unexpected plugin restart.
    pub async fn auth_resolve(
        &self,
        params: &AuthResolveParams,
    ) -> Result<AuthResolveResult, PluginError> {
        let replay = if params.force_refresh {
            CrashReplay::Forbid
        } else {
            CrashReplay::Allow
        };
        self.request_typed(METHOD_AUTH_RESOLVE, params, replay)
            .await
    }

    /// Starts an interactive provider authentication flow via `auth/login` with optional
    /// cancellation and no per-RPC timeout so interactive login flows can wait for user action.
    pub async fn auth_login_cancellable(
        &self,
        params: &AuthLoginParams,
        cancel: Option<&CancellationToken>,
    ) -> Result<AuthLoginResult, PluginError> {
        self.request_typed_with_controls(
            METHOD_AUTH_LOGIN,
            params,
            None,
            cancel,
            None,
            CrashReplay::Forbid,
        )
        .await
    }

    /// Inspects stored provider authentication status via `auth/status`.
    pub async fn auth_status(
        &self,
        params: &AuthAccountParams,
    ) -> Result<AuthStatusResult, PluginError> {
        self.request_typed(METHOD_AUTH_STATUS, params, CrashReplay::Allow)
            .await
    }

    /// Clears stored provider credentials via `auth/logout`.
    pub async fn auth_logout(
        &self,
        params: &AuthAccountParams,
    ) -> Result<AuthLogoutResult, PluginError> {
        self.request_typed(METHOD_AUTH_LOGOUT, params, CrashReplay::Forbid)
            .await
    }

    /// Sends a graceful `shutdown` request to the plugin, closes stdin, and escalates to
    /// process-group termination if the child does not exit within the grace period.
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        {
            let mut state = lock_unpoisoned(&self.state);
            state.health = HealthState::ShutDown;
        }
        self.shutdown.cancel();

        let _restart_guard = self.restart_lock.lock().await;
        let transport = Arc::clone(&lock_unpoisoned(&self.state).transport);
        if transport.is_closed() {
            let exit_status = transport.shutdown_child().await;
            log_nonzero_shutdown_exit(&self.name(), exit_status, &transport);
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
                detach: None,
            })
            .await;
        let exit_status = transport.shutdown_child().await;
        log_nonzero_shutdown_exit(&self.name(), exit_status, &transport);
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

    fn apply_refreshed_manifest(&self, refreshed: &PluginManifest) -> Result<(), PluginError> {
        let negotiated = negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, refreshed)?;
        let mut guard = lock_unpoisoned(&self.state);
        guard.manifest = Arc::new(refreshed.clone());
        guard.negotiated = negotiated;
        Ok(())
    }

    async fn from_transport(
        transport: PluginTransport,
        spawn_source: Option<SpawnSource>,
        options: PluginInitOptions,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self, PluginError> {
        let (manifest, negotiated) = initialize_transport(&transport, &options, cancel).await?;

        Ok(Self {
            state: StdMutex::new(ClientState {
                generation: 0,
                transport: Arc::new(transport),
                health: HealthState::Healthy,
                healthy_since: tokio::time::Instant::now(),
                consecutive_restart_failures: 0,
                manifest: Arc::new(manifest),
                negotiated,
            }),
            timeout: options.timeout,
            next_id: AtomicU64::new(2),
            spawn_source,
            restart_backoffs: DEFAULT_RESTART_BACKOFFS,
            lifecycle_tx: None,
            restart_lock: TokioMutex::new(()),
            shutdown: CancellationToken::new(),
        })
    }

    fn is_read_only_tool(&self, name: &str) -> bool {
        self.with_tool_definition(name, |tool| tool.read_only)
            .unwrap_or(false)
    }

    fn with_tool_definition<T>(
        &self,
        name: &str,
        f: impl FnOnce(&ToolDefinition) -> T,
    ) -> Option<T> {
        lock_unpoisoned(&self.state)
            .manifest
            .tools
            .iter()
            .rfind(|tool| tool.name == name)
            .map(f)
    }

    async fn request_typed<P, R>(
        &self,
        method: &str,
        params: &P,
        replay: CrashReplay<'_>,
    ) -> Result<R, PluginError>
    where
        P: Serialize + Sync + ?Sized,
        R: DeserializeOwned,
    {
        self.request_typed_with_controls(method, params, self.timeout, None, None, replay)
            .await
    }

    async fn request_typed_with_controls<P, R>(
        &self,
        method: &str,
        params: &P,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
        detach: Option<&CancellationToken>,
        replay: CrashReplay<'_>,
    ) -> Result<R, PluginError>
    where
        P: Serialize + Sync + ?Sized,
        R: DeserializeOwned,
    {
        let raw_params = serde_json::to_value(params)?;
        let result = self
            .request_with_controls(method, raw_params, timeout, cancel, detach, replay)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    async fn request_with_controls(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
        detach: Option<&CancellationToken>,
        replay: CrashReplay<'_>,
    ) -> Result<Value, PluginError> {
        let detach = detach.map(|token| RpcDetach {
            token,
            next_id: &self.next_id,
        });
        let (generation, transport) = {
            let state = lock_unpoisoned(&self.state);
            match &state.health {
                HealthState::Healthy => (state.generation, Arc::clone(&state.transport)),
                HealthState::Unavailable {
                    attempts,
                    last_error,
                } => {
                    return Err(PluginError::Unavailable {
                        plugin: state.manifest.name.clone(),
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
            let new_transport = Box::pin(self.ensure_restarted(generation, cancel)).await?;
            self.validate_post_restart(replay)?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            return new_transport
                .send_request(RpcCall {
                    id,
                    method,
                    params,
                    timeout,
                    cancel,
                    detach,
                })
                .await;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match transport
            .send_request_tracked(RpcCall {
                id,
                method,
                params: params.clone(),
                timeout,
                cancel,
                detach,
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
                let new_transport = Box::pin(self.ensure_restarted(generation, cancel)).await?;
                self.validate_post_restart(replay)?;
                if failure.sent && !replay.allows_replay() {
                    return Err(failure.error);
                }
                let retry_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                new_transport
                    .send_request(RpcCall {
                        id: retry_id,
                        method,
                        params,
                        timeout,
                        cancel,
                        detach,
                    })
                    .await
            }
            Err(failure) => Err(failure.error),
        }
    }
}

fn wire_block_to_content_block(block: WireContentBlock) -> Result<ContentBlock, PluginError> {
    match block {
        WireContentBlock::Text { text } => Ok(ContentBlock::text(text)),

        WireContentBlock::Attachment {
            media_type,
            filename,
            source,
        } => {
            let source = match source {
                Some(WireAttachmentSource::Base64 { data }) => AttachmentSource::Base64 { data },
                Some(WireAttachmentSource::BlobRef { .. }) => {
                    return Err(PluginError::Protocol(
                        "attachment/convert returned attachment with unresolved blob_ref source"
                            .to_owned(),
                    ));
                }
                Some(WireAttachmentSource::Omitted { .. }) => {
                    return Err(PluginError::Protocol(
                        "attachment/convert returned attachment with omitted source".to_owned(),
                    ));
                }
                None => {
                    return Err(PluginError::Protocol(
                        "attachment/convert returned attachment missing source".to_owned(),
                    ));
                }
            };
            Ok(ContentBlock::Attachment {
                media_type,
                filename,
                source,
            })
        }

        WireContentBlock::Reasoning { .. } => Err(PluginError::Protocol(
            "attachment/convert returned disallowed `reasoning` block".to_owned(),
        )),

        WireContentBlock::RedactedReasoning { .. } => Err(PluginError::Protocol(
            "attachment/convert returned disallowed `redacted_reasoning` block".to_owned(),
        )),

        WireContentBlock::ToolCall { .. } => Err(PluginError::Protocol(
            "attachment/convert returned disallowed `tool_call` block".to_owned(),
        )),

        WireContentBlock::ToolResult { .. } => Err(PluginError::Protocol(
            "attachment/convert returned disallowed `tool_result` block".to_owned(),
        )),
    }
}

/// Attachment projection policy when converting core [`Message`] values into [`WireMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireAttachmentPolicy {
    /// Keep `BlobRef` references intact and replace inline `Base64` payloads with `Omitted`.
    PreserveBlobRefs,
    /// Replace every attachment source with `Omitted`, retaining only its decoded byte length.
    OmitAll,
}

/// Optional shared byte budget applied when projecting [`Message`] blocks into [`WireMessage`].
pub(crate) struct WireProjectionBudget {
    pub(crate) remaining_bytes: usize,
    pub(crate) tool_payload_max_bytes: usize,
    pub(crate) truncated_suffix: &'static str,
}

impl WireProjectionBudget {
    fn take_text(&mut self, text: &str, max_bytes: usize) -> String {
        let out = truncate_utf8_with_suffix(text, max_bytes, self.truncated_suffix);
        self.remaining_bytes = self.remaining_bytes.saturating_sub(out.len());
        out
    }

    fn take_json(&mut self, value: &Value) -> Value {
        let cap = self.remaining_bytes.min(self.tool_payload_max_bytes);
        let serialized = serde_json::to_string(value).unwrap_or_default();
        if serialized.len() <= cap {
            self.remaining_bytes = self.remaining_bytes.saturating_sub(serialized.len());
            value.clone()
        } else {
            Value::String(self.take_text(&serialized, cap))
        }
    }
}

/// Options controlling [`project_message_to_wire`].
pub(crate) struct WireProjectionOptions<'a> {
    pub(crate) attachment_policy: WireAttachmentPolicy,
    pub(crate) preserve_signatures: bool,
    pub(crate) budget: Option<&'a mut WireProjectionBudget>,
}

/// Projects a core [`Message`] into a protocol [`WireMessage`] according to `options`.
pub(crate) fn project_message_to_wire(
    message: &Message,
    options: &mut WireProjectionOptions<'_>,
) -> WireMessage {
    let role = match message.role {
        Role::User => WireRole::User,
        Role::Assistant => WireRole::Assistant,
    };
    let content = message
        .content
        .iter()
        .map(|block| project_block_to_wire(block, options))
        .collect();
    WireMessage { role, content }
}

fn project_block_to_wire(
    block: &ContentBlock,
    options: &mut WireProjectionOptions<'_>,
) -> WireContentBlock {
    match block {
        ContentBlock::Text { text, .. } => WireContentBlock::Text {
            text: project_text(text, options.budget.as_deref_mut(), false),
        },

        ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } => {
            let wire_source = match (options.attachment_policy, source) {
                (
                    WireAttachmentPolicy::PreserveBlobRefs,
                    AttachmentSource::BlobRef { sha256, size_bytes },
                ) => WireAttachmentSource::BlobRef {
                    sha256: sha256.clone(),
                    size_bytes: *size_bytes,
                },
                (_, AttachmentSource::Base64 { data }) => WireAttachmentSource::Omitted {
                    size_bytes: Some(u64::try_from(decoded_base64_len(data)).unwrap_or(u64::MAX)),
                },
                (WireAttachmentPolicy::OmitAll, AttachmentSource::BlobRef { size_bytes, .. }) => {
                    WireAttachmentSource::Omitted {
                        size_bytes: Some(*size_bytes),
                    }
                }
            };
            WireContentBlock::Attachment {
                media_type: media_type.clone(),
                filename: filename.clone(),
                source: Some(wire_source),
            }
        }

        ContentBlock::Reasoning {
            text, signature, ..
        } => WireContentBlock::Reasoning {
            text: project_text(text, options.budget.as_deref_mut(), false),
            signature: options
                .preserve_signatures
                .then(|| signature.clone())
                .flatten(),
        },

        ContentBlock::RedactedReasoning { data, .. } => WireContentBlock::RedactedReasoning {
            data: project_text(data, options.budget.as_deref_mut(), false),
        },

        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            thought_signature,
            ..
        } => WireContentBlock::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: project_json(arguments, options.budget.as_deref_mut()),
            thought_signature: options
                .preserve_signatures
                .then(|| thought_signature.clone())
                .flatten(),
        },

        ContentBlock::ToolResult {
            call_id,
            content,
            is_error,
        } => WireContentBlock::ToolResult {
            call_id: call_id.clone(),
            content: project_text(content, options.budget.as_deref_mut(), true),
            is_error: *is_error,
        },

        ContentBlock::ServerToolUse {
            id, name, input, ..
        } => WireContentBlock::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: project_json(input, options.budget.as_deref_mut()),
            thought_signature: None,
        },

        ContentBlock::ServerToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            let formatted = format_server_tool_result(content, *is_error);
            WireContentBlock::ToolResult {
                call_id: tool_use_id.clone(),
                content: project_text(&formatted, options.budget.as_deref_mut(), true),
                is_error: *is_error,
            }
        }
    }
}

fn project_text(
    text: &str,
    budget: Option<&mut WireProjectionBudget>,
    cap_to_tool_limit: bool,
) -> String {
    let Some(budget) = budget else {
        return text.to_owned();
    };
    let max_bytes = if cap_to_tool_limit {
        budget.remaining_bytes.min(budget.tool_payload_max_bytes)
    } else {
        budget.remaining_bytes
    };
    budget.take_text(text, max_bytes)
}

fn project_json(value: &Value, budget: Option<&mut WireProjectionBudget>) -> Value {
    match budget {
        Some(budget) => budget.take_json(value),
        None => value.clone(),
    }
}

fn truncate_utf8_with_suffix(text: &str, max_bytes: usize, suffix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= suffix.len() {
        return text[..text.floor_char_boundary(max_bytes)].to_owned();
    }
    let head_end = text.floor_char_boundary(max_bytes - suffix.len());
    let head = &text[..head_end];
    format!("{head}{suffix}")
}

#[cfg(test)]
mod tests;
