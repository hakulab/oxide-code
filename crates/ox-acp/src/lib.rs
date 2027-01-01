//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

mod capability_router;
mod client_router;
mod client_rpc;
mod commands;
mod config;
mod event_bus;
mod host;
mod permissions;
mod prompt;
mod proxy_fs;
mod proxy_terminal;
mod server;
mod session_worker;
mod updates;
mod writer;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_core::agent::{Agent, PermissionHandler};
use ox_core::diagnostics::format_internal_bug_hint;
use ox_core::doctor::DoctorRunner;
use ox_core::elicitation::ElicitationHandler;
use ox_core::plugin::PluginLifecycleEvent;
use ox_core::prompt::PromptSection;
use ox_core::session::SessionStore;
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget, TeamEvent, TeamHandle};
use ox_core::tools::{Tool, ToolOutput};
use ox_jsonrpc::RpcError;
use ox_protocol::display::ToolDisplay;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

pub use capability_router::CapabilityRouter;
pub use client_router::{AttachMode, DetachedPermissionPolicy, SessionActivityState};
pub use config::{
    AcpConfig, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL,
};
pub use event_bus::{
    ClientId, DEFAULT_EVENT_RING_MAX_BYTES, DEFAULT_EVENT_RING_MAX_FRAMES, ReplayMode,
    SessionEventBus,
};
pub use host::{
    AttachOutcome, ConnectionContext, ExtraMethodHandler, ExtraMethodOutcome, LiveSessionSummary,
    SessionFactory, SessionHost, SessionHostConfig,
};
pub use session_worker::encode_user_attachment_content;
pub use writer::{
    OutboundWriter, TrySendStatus, WriteStatus, parse_optional_params, parse_required_params,
};

pub(crate) const ACP_CANCEL_REQUEST_METHOD: &str = "$/cancel_request";

pub(crate) fn attach_display(output: ToolOutput, display: &ToolDisplay) -> ToolOutput {
    match serde_json::to_value(display) {
        Ok(value) => output.with_display(value),
        Err(_) => output,
    }
}

/// Configuration for the ACP JSON-RPC 2.0 stdio server.
pub struct AcpServerConfig {
    /// Maximum decoded byte size allowed for inline or file-backed prompt attachments.
    pub attachment_max_bytes: usize,
    /// When `true` (default), route `fs/*` and `terminal/*` tools through client capabilities
    /// advertised during `initialize`.
    pub proxy_client_capabilities: bool,
    /// Optional SQLite session store enabling persisted sessions and `session/list`,
    /// `session/load`, `session/resume`, and `session/fork`.
    pub session_store: Option<Arc<Mutex<SessionStore>>>,
    /// Optional receiver of plugin lifecycle events used to refresh and re-emit
    /// `available_commands_update` after plugin restarts.
    pub plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
}

impl AcpServerConfig {
    /// Creates an ephemeral server configuration with no persistent [`SessionStore`].
    #[must_use]
    pub const fn new(attachment_max_bytes: usize) -> Self {
        Self {
            attachment_max_bytes,
            proxy_client_capabilities: true,
            session_store: None,
            plugin_lifecycle_rx: None,
        }
    }

    /// Enables or disables client-first proxying for `fs/*` and `terminal/*` capabilities.
    #[must_use]
    pub const fn with_proxy_client_capabilities(mut self, enabled: bool) -> Self {
        self.proxy_client_capabilities = enabled;
        self
    }

    /// Attaches a persistent [`SessionStore`], enabling `loadSession` and `session/list`,
    /// `session/load`, `session/resume`, and `session/fork`.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Attaches a [`PluginLifecycleEvent`] receiver so restarted plugins trigger command catalog
    /// refreshes across live sessions.
    #[must_use]
    pub fn with_plugin_lifecycle_rx(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    ) -> Self {
        self.plugin_lifecycle_rx = Some(rx);
        self
    }
}

/// Validated session-scoped MCP server entry supplied by an ACP client in `session/new`,
/// `session/load`, `session/resume`, or `session/fork`.
#[derive(Clone, PartialEq, Eq)]
pub enum AcpMcpServer {
    /// Local stdio MCP server spawned as a child process.
    Stdio {
        /// Unique MCP server namespace name.
        name: String,
        /// Executable path or command name.
        command: String,
        /// Command-line arguments passed to `command`.
        args: Vec<String>,
        /// Extra environment variables passed to the server (redacted in [`fmt::Debug`]).
        env: BTreeMap<String, String>,
    },
    /// Streamable HTTP MCP server endpoint.
    Http {
        /// Unique MCP server namespace name.
        name: String,
        /// HTTP(S) endpoint URL.
        url: String,
        /// Extra HTTP headers attached to requests (redacted in [`fmt::Debug`]).
        headers: BTreeMap<String, String>,
    },
}

impl AcpMcpServer {
    /// Returns the validated MCP server namespace name.
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } => name,
        }
    }
}

impl fmt::Debug for AcpMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let redacted_env: BTreeMap<&str, &str> =
                    env.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Stdio")
                    .field("name", name)
                    .field("command", command)
                    .field("args", args)
                    .field("env", &redacted_env)
                    .finish()
            }
            Self::Http { name, url, headers } => {
                let redacted_headers: BTreeMap<&str, &str> =
                    headers.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Http")
                    .field("name", name)
                    .field("url", url)
                    .field("headers", &redacted_headers)
                    .finish()
            }
        }
    }
}

/// Inputs supplied to the `session/new`, `session/load`, `session/resume`, and `session/fork`
/// factory callback.
pub struct AcpSessionRequest {
    /// ACP session identifier being created or loaded.
    pub session_id: String,
    /// Optional working directory override supplied by the ACP client.
    pub cwd: Option<PathBuf>,
    /// Permission handler bridging root agent tool approval requests back over ACP stdio.
    pub permission_handler: Arc<dyn PermissionHandler>,
    /// Permission handler bridging background subagent tool approval requests back over ACP stdio
    /// with session-scoped lifetime.
    pub subagent_permission_handler: Arc<dyn PermissionHandler>,
    /// Session-scoped tool overrides layered ahead of workspace plugins.
    pub tool_overrides: Vec<Arc<dyn Tool>>,
    /// Optional frontend elicitation handler bridging `elicitation/create` to the ACP client.
    pub elicitation_handler: Option<Arc<dyn ElicitationHandler>>,
    /// Validated session-scoped MCP servers supplied by the ACP client.
    pub mcp_servers: Vec<AcpMcpServer>,
    /// Per-session dynamic client capability router (`fs/*`, `terminal/*`). Factories can register
    /// workspace fallback tools on this router so tool calls fall back to `ox-plugin-tools` when
    /// no capable client is attached.
    pub capability_router: Arc<CapabilityRouter>,
    /// When `true`, restrict the session's tool registry and subagent spawner to read-only tools.
    pub read_only: bool,
    /// When `true`, force the session to treat its workspace as untrusted even if the host was
    /// started with `--trust` or the workspace is listed in `trusted.toml`.
    pub untrusted: bool,
}

type ModelChangeCallback = Box<dyn FnMut(&ResolvedModelTarget) + Send>;
type PluginManifestRefreshCallback =
    Box<dyn FnMut(&mut Agent, &str, Option<Vec<PromptSection>>) + Send>;
type ShutdownCallback = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;
type DropCallback = Box<dyn FnOnce() + Send>;

/// Cached per-session [`Agent`], optional model resolver, and lifecycle callbacks.
pub struct AcpSession {
    agent: Agent,
    model_resolver: Option<Arc<ConfigModelResolver>>,
    active_model_key: Option<String>,
    provider: Option<String>,
    doctor_runner: Option<Arc<dyn DoctorRunner>>,
    team: Option<Arc<TeamHandle>>,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    on_model_change: Option<ModelChangeCallback>,
    on_plugin_manifest_refresh: Option<PluginManifestRefreshCallback>,
    on_shutdown: Vec<ShutdownCallback>,
    on_drop: Option<DropCallback>,
    read_only: bool,
}

impl AcpSession {
    /// Creates an `agent` session with no model resolver, active model key, or lifecycle callbacks.
    pub fn new(agent: Agent) -> Self {
        Self {
            agent,
            model_resolver: None,
            active_model_key: None,
            provider: None,
            doctor_runner: None,
            team: None,
            team_event_rx: None,
            on_model_change: None,
            on_plugin_manifest_refresh: None,
            on_shutdown: Vec::new(),
            on_drop: None,
            read_only: false,
        }
    }

    /// Restricts this session's tool registry to read-only tools and preserves the restriction
    /// across subsequent plugin manifest refreshes.
    pub fn restrict_to_read_only(&mut self) {
        self.read_only = true;
        let filtered = Arc::new(self.agent.tools().filtered_read_only());
        self.agent.set_tools(filtered);
        self.agent.refresh_system_prompt();
    }

    /// Attaches a per-session [`TeamHandle`] and live [`TeamEvent`] receiver for background
    /// subagent orchestration and status streaming.
    #[must_use]
    pub fn with_team(
        mut self,
        team: Arc<TeamHandle>,
        event_rx: mpsc::UnboundedReceiver<TeamEvent>,
    ) -> Self {
        self.team = Some(team);
        self.team_event_rx = Some(event_rx);
        self
    }

    /// Attaches a [`DoctorRunner`], advertising and enabling the headless `/doctor` command.
    #[must_use]
    pub fn with_doctor_runner(mut self, runner: Arc<dyn DoctorRunner>) -> Self {
        self.doctor_runner = Some(runner);
        self
    }

    /// Sets the active provider name passed to plugin command contexts.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// Attaches a [`ConfigModelResolver`] enabling model enumeration, switching, and catalog-backed
    /// reasoning effort clamping via `configOptions`.
    #[must_use]
    pub fn with_model_resolver(mut self, resolver: Arc<ConfigModelResolver>) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    /// Sets the configured `[models.<key>]` identifier currently active for this session.
    #[must_use]
    pub fn with_active_model_key(mut self, key: impl Into<String>) -> Self {
        self.active_model_key = Some(key.into());
        self
    }

    /// Sets a callback invoked after `session/set_config_option` switches the active model.
    #[must_use]
    pub fn with_on_model_change<F>(mut self, on_model_change: F) -> Self
    where
        F: FnMut(&ResolvedModelTarget) + Send + 'static,
    {
        self.on_model_change = Some(Box::new(on_model_change));
        self
    }

    /// Sets a callback invoked after a plugin command returns an updated manifest snapshot.
    #[must_use]
    pub fn with_on_plugin_manifest_refresh<F>(mut self, on_plugin_manifest_refresh: F) -> Self
    where
        F: FnMut(&mut Agent, &str, Option<Vec<PromptSection>>) + Send + 'static,
    {
        self.on_plugin_manifest_refresh = Some(Box::new(on_plugin_manifest_refresh));
        self
    }

    /// Registers an asynchronous teardown hook invoked when this session closes or shuts down.
    #[must_use]
    pub fn with_on_shutdown<F, Fut>(mut self, on_shutdown: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.push_on_shutdown(on_shutdown);
        self
    }

    /// Sets a callback invoked when this session is dropped.
    #[must_use]
    pub fn with_on_drop<F>(mut self, on_drop: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        self.on_drop = Some(Box::new(on_drop));
        self
    }

    pub(crate) fn push_on_shutdown<F, Fut>(&mut self, on_shutdown: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_shutdown
            .push(Box::new(move || Box::pin(on_shutdown())));
    }

    pub(crate) async fn run_shutdown(&mut self) {
        let callbacks = std::mem::take(&mut self.on_shutdown);
        for callback in callbacks {
            callback().await;
        }
    }

    pub(crate) fn notify_model_change(&mut self, target: &ResolvedModelTarget) {
        if let Some(hook) = &mut self.on_model_change {
            hook(target);
        }
    }

    pub(crate) fn notify_plugin_manifest_refresh(
        &mut self,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
        if let Some(mut hook) = self.on_plugin_manifest_refresh.take() {
            hook(&mut self.agent, plugin_name, refreshed_prompt_sections);
            self.on_plugin_manifest_refresh = Some(hook);
        }
        if self.read_only {
            let filtered = Arc::new(self.agent.tools().filtered_read_only());
            self.agent.set_tools(filtered);
            self.agent.refresh_system_prompt();
        }
    }

    /// Returns the attached [`TeamHandle`], if any.
    #[must_use]
    pub fn team(&self) -> Option<&Arc<TeamHandle>> {
        self.team.as_ref()
    }

    pub(crate) const fn agent(&self) -> &Agent {
        &self.agent
    }

    pub(crate) const fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }

    pub(crate) fn model_resolver(&self) -> Option<&ConfigModelResolver> {
        self.model_resolver.as_deref()
    }

    pub(crate) fn model_resolver_arc(&self) -> Option<Arc<ConfigModelResolver>> {
        self.model_resolver.clone()
    }

    pub(crate) fn active_model_key(&self) -> Option<&str> {
        self.active_model_key.as_deref()
    }

    pub(crate) fn set_active_model_key(&mut self, key: Option<String>) {
        self.active_model_key = key;
    }

    pub(crate) fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    pub(crate) fn set_provider(&mut self, provider: Option<String>) {
        self.provider = provider;
    }

    pub(crate) fn doctor_runner(&self) -> Option<&Arc<dyn DoctorRunner>> {
        self.doctor_runner.as_ref()
    }

    pub(crate) fn take_team(
        &mut self,
    ) -> (
        Option<Arc<TeamHandle>>,
        Option<mpsc::UnboundedReceiver<TeamEvent>>,
    ) {
        (self.team.take(), self.team_event_rx.take())
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

/// Runs the ACP JSON-RPC 2.0 server on process stdin and stdout.
///
/// The `factory` closure builds an [`AcpSession`] for each `session/new`, `session/load`,
/// `session/resume`, or `session/fork` request, receiving the session identifier, optional working
/// directory override, and ACP permission handler.
pub async fn run_stdio<F, Fut>(config: AcpServerConfig, factory: F) -> Result<()>
where
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    serve_stdio(tokio::io::stdin(), tokio::io::stdout(), config, factory).await
}

/// Runs the ACP JSON-RPC 2.0 server over arbitrary async streams.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses,
/// `session/request_permission` requests, and `session/update` notifications to `writer` until
/// `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F, Fut>(
    reader: R,
    writer: W,
    config: AcpServerConfig,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    server::serve_stdio(reader, writer, config, factory).await
}

pub(crate) fn internal_error(detail: impl fmt::Display) -> RpcError {
    let hint = format_internal_bug_hint(None);
    let detail = detail.to_string();
    let trimmed = detail.trim_end();
    let message = if trimmed.is_empty() {
        hint
    } else if trimmed.ends_with(['.', '!', '?']) {
        format!("{trimmed} {hint}")
    } else {
        format!("{trimmed}. {hint}")
    };
    RpcError::internal_error(message)
}

#[cfg(test)]
mod tests {
    use ox_core::diagnostics::format_internal_bug_hint;
    use ox_jsonrpc::INTERNAL_ERROR;

    use super::internal_error;

    #[test]
    fn internal_error_preserves_detail_and_appends_feedback_hint() {
        let hint = format_internal_bug_hint(None);

        let plain = internal_error("failed to create agent: boom");
        assert_eq!(plain.code, INTERNAL_ERROR);
        assert_eq!(
            plain.message,
            format!("failed to create agent: boom. {hint}")
        );

        let punctuated = internal_error("database locked!");
        assert_eq!(punctuated.code, INTERNAL_ERROR);
        assert_eq!(punctuated.message, format!("database locked! {hint}"));

        let empty = internal_error("   ");
        assert_eq!(empty.code, INTERNAL_ERROR);
        assert_eq!(empty.message, hint);
    }
}
