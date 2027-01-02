use std::any::Any;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use ox_core::agent::{
    Agent, AgentEventStream, CancellationToken, DetachHandle, PreparedCompaction, RunOptions,
    SteeringOrigin, SteeringReceiver,
};
use ox_core::client::{ReasoningEffort, ResolvedAuthProvider};
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::config::{AgentProfile, MODEL_SWITCHING_UNAVAILABLE_MESSAGE};
use ox_core::context::compute_agent_context_metadata;
use ox_core::doctor::DoctorRunner;
use ox_core::hooks::{HookEvent, HookInput, HookOutcome, HookRunner};
use ox_core::message::Message;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{AuthLoginResult, PluginClient};
use ox_core::prompt::PromptSection;
use ox_core::session::{ForkPoint, SessionStore};
use ox_core::subagent::{
    AgentSpawner, ConfigModelResolver, ForkedSession, ResolvedModelTarget, SpawnContext,
    SpawnLifecycle, SpawnPersistence, SpawnRun, SpawnSpec,
};
use ox_core::tools::ToolRegistry;
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use serde_json::Value;

use super::actions::{
    copy_to_system_clipboard, ensure_agent_session, persist_agent_turn_messages,
    rewind_agent_session, set_agent_reasoning_effort, switch_agent_model, switch_agent_profile,
    switch_agent_session,
};
use super::daemon_host::DaemonHostEvent;
use super::state::BackgroundEvent;
use super::terminal::{
    resume_terminal, set_terminal_mouse_capture, suspend_and_edit, suspend_and_resume,
};
use crate::app::{App, PROFILE_SWITCH_UNAVAILABLE_MESSAGE};
use crate::clipboard::CopySummary;

/// Opaque payload handed from [`PluginReloader::prepare`] to [`PluginReloader::apply`].
pub struct PreparedPlugins(Box<dyn Any + Send>);

impl PreparedPlugins {
    #[must_use]
    pub fn new<T: Any + Send + 'static>(payload: T) -> Self {
        Self(Box::new(payload))
    }

    pub fn downcast<T: Any + Send + 'static>(self) -> std::result::Result<T, Self> {
        self.0.downcast::<T>().map(|boxed| *boxed).map_err(Self)
    }
}

impl fmt::Debug for PreparedPlugins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PreparedPlugins(..)")
    }
}

#[derive(Debug, Default)]
pub struct PluginReloadOutcome {
    pub plugins: Vec<Arc<PluginClient>>,
    /// `(plugin_name, error_message)` pairs.
    pub failed: Vec<(String, String)>,
}

/// Result of reloading a single plugin in place.
#[derive(Debug)]
pub enum SinglePluginReloadOutcome {
    /// Replaced or removed only the targeted plugin.
    Single {
        client: Option<Arc<PluginClient>>,
        error: Option<String>,
    },
    /// Host fell back to reloading all configured plugins.
    Full(PluginReloadOutcome),
}

impl Default for SinglePluginReloadOutcome {
    fn default() -> Self {
        Self::Single {
            client: None,
            error: None,
        }
    }
}

/// Request parameters for an interactive TUI `/login` flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthLoginRequest {
    /// Use the headless device-code flow instead of the local browser callback.
    pub device: bool,
    /// Do not automatically open a local browser window.
    pub no_browser: bool,
}

/// Async executor that runs interactive provider authentication for TUI `/login` in both
/// standalone and daemon-attached sessions.
#[async_trait]
pub trait AuthLoginExecutor: Send + Sync {
    /// Resolves which configured provider and auth plugin should handle `/login`.
    fn resolve_target(
        &self,
        active_model_key: Option<&str>,
        requested_provider: Option<&str>,
    ) -> std::result::Result<ResolvedAuthProvider, String>;

    /// Runs `auth/login` for `target`, forwarding `auth/challenge` notifications to the TUI
    /// notice channel and honoring `cancel`.
    async fn login(
        &self,
        target: ResolvedAuthProvider,
        request: AuthLoginRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<AuthLoginResult, String>;
}

/// Two-phase plugin reloader: `prepare` runs off the TUI event loop without borrowing [`Agent`],
/// and `apply` swaps the prepared plugins onto [`Agent`] synchronously.
#[async_trait]
pub trait PluginReloader: Send + Sync {
    async fn prepare(&self, reload_config: bool) -> Result<PreparedPlugins>;

    fn apply(&self, agent: &mut Agent, prepared: PreparedPlugins) -> PluginReloadOutcome;

    /// Discovers, spawns, and queries a single plugin matching `name` off the TUI event loop.
    async fn prepare_one(&self, _name: &str) -> Result<PreparedPlugins> {
        self.prepare(true).await
    }

    /// Synchronously swaps a single prepared plugin onto `agent`.
    fn apply_one(
        &self,
        agent: &mut Agent,
        _name: &str,
        prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        SinglePluginReloadOutcome::Full(self.apply(agent, prepared))
    }

    /// Rebuilds agent tools, hooks, attachments, and system prompt synchronously after a plugin
    /// refreshed its cached manifest via `service/restart`.
    fn apply_service_restart(
        &self,
        _agent: &mut Agent,
        _plugin_name: &str,
        _refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
    }

    /// Rewires workspace plugins, prompt sections, and tools onto `agent` for `profile_name`
    /// (`None` clears back to base config).
    ///
    /// Returning `Ok(true)` indicates the reloader handled workspace rewiring, while `Ok(false)`
    /// delegates to the default [`Agent`]-only fallback.
    async fn rewire_for_profile(
        &self,
        _agent: &mut Agent,
        _profile_name: Option<&str>,
        _profile: Option<&AgentProfile>,
    ) -> std::result::Result<bool, String> {
        Ok(false)
    }
}

pub(super) type CompactResult =
    std::result::Result<(Vec<Message>, CompactionOutcome), CompactionError>;

pub(super) enum CompactPrepared {
    Agent(Box<PreparedCompaction>),
    Daemon,
    #[cfg(test)]
    Mock {
        original_messages: Vec<Message>,
        next_messages: Vec<Message>,
        outcome: Box<CompactionOutcome>,
    },
}

impl CompactPrepared {
    pub(super) fn matches_history(&self, messages: &[Message]) -> bool {
        match self {
            Self::Agent(prepared) => prepared.matches_history(messages),
            Self::Daemon => true,
            #[cfg(test)]
            Self::Mock {
                original_messages, ..
            } => original_messages.as_slice() == messages,
        }
    }
}

pub(super) type DetachedCompactFuture = Pin<
    Box<
        dyn Future<Output = Option<std::result::Result<CompactPrepared, CompactionError>>>
            + Send
            + 'static,
    >,
>;

pub(super) type CompleteFuture = Pin<
    Box<
        dyn Future<Output = Option<std::result::Result<HostCompleteResult, String>>>
            + Send
            + 'static,
    >,
>;

pub(super) type StartSideTurnFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<SpawnRun, String>> + 'a>>;

pub(super) type PersistMessagesFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<(), String>> + 'a>>;

pub(super) type EnsureSessionFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<Option<String>, String>> + 'a>>;

pub(super) type CommitCompactFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<CompactionOutcome, CompactionError>> + 'a>>;

pub(super) type RewindFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<(), String>> + 'a>>;

pub(super) type ForkSessionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<ForkedSession>>> + 'a>>;

pub(super) type SwitchSessionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(Vec<Message>, bool)>> + 'a>>;

pub(super) type SwitchProfileFuture<'a> =
    Pin<Box<dyn Future<Output = std::result::Result<ProfileSwitchOutcome, String>> + 'a>>;

/// Result of a runtime `/profile` switch applied to the active [`Agent`].
pub(super) struct ProfileSwitchOutcome {
    /// Newly active profile name, or `None` when cleared to base configuration.
    pub(super) profile_name: Option<String>,
    /// Resolved model target after applying profile or base config fallback.
    pub(super) target: ResolvedModelTarget,
    /// Configured `[models.<key>]` for `target`, when applicable.
    pub(super) active_model_key: Option<String>,
    /// Whether the switch invalidated the provider's prompt-prefix cache.
    pub(super) cache_invalidated: bool,
}

pub(super) struct ModelSwitchOutcome {
    pub(super) target: ResolvedModelTarget,
    pub(super) active_model_key: Option<String>,
    pub(super) requested_effort: Option<ReasoningEffort>,
}

pub(super) enum EditorOutcome {
    Updated(String),
    Failed(anyhow::Error),
}

pub(super) struct DaemonPluginCommandRequest {
    pub(super) plugin: String,
    pub(super) command: String,
    pub(super) args: String,
    pub(super) render: Option<Value>,
    pub(super) viewport: (u16, u16),
    pub(super) resize_generation: Option<u64>,
    pub(super) recursion_depth: u8,
}

pub(super) trait RunnerHost<B: Backend> {
    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
        cancel: CancellationToken,
        detach: DetachHandle,
        prompt_origin: SteeringOrigin,
    ) -> AgentEventStream;

    fn start_ephemeral_fork(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        cancel: CancellationToken,
    ) -> std::result::Result<AgentEventStream, String>;

    fn start_side_turn(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        session_id: Option<String>,
        cancel: CancellationToken,
    ) -> StartSideTurnFuture<'_>;

    fn persist_turn_messages<'a>(
        &'a mut self,
        messages: &'a [Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> PersistMessagesFuture<'a>;

    fn persist_side_messages<'a>(
        &'a mut self,
        session_id: Option<&'a str>,
        messages: &'a [Message],
        prefix_len: usize,
        compacted: bool,
    ) -> PersistMessagesFuture<'a>;

    fn on_rewind(&mut self, turn_index: usize) -> RewindFuture<'_>;

    fn is_daemon_mode(&self) -> bool {
        false
    }

    /// Sends a user message to subagent `to`.
    fn send_subagent_message(&mut self, app: &mut App, to: &str, body: &str) {
        super::actions::handle_send_subagent_message(app, to, body);
    }

    /// Detaches cleanly from an `ox daemon` session without cancelling running turns or tasks.
    /// Returns `true` when running in daemon mode and `false` in standalone mode.
    fn detach_from_daemon(&mut self) -> bool {
        false
    }

    /// Quits an `ox daemon` session, closing it if this client is the last attached client or
    /// detaching when other clients remain attached (or when attached as a read-only observer).
    /// Returns `true` when running in daemon mode and `false` in standalone mode.
    fn quit_daemon_session(&mut self) -> bool {
        false
    }

    /// Sends steering directly to a daemon-hosted turn. Returns `true` if handled by the host.
    fn send_daemon_steering(
        &mut self,
        _message: ox_core::agent::SteeringMessage,
        _mode: ox_core::agent::SteeringMode,
    ) -> bool {
        false
    }

    /// Pops the most recently queued user steering message from a daemon-hosted turn.
    fn recall_daemon_steering(&mut self) {}

    /// Promotes queued user steering messages to interrupt mode on a daemon-hosted turn.
    fn promote_daemon_steering(&mut self) {}

    /// Requests cancellation of an in-progress turn on the host when no local turn cancellation
    /// token is active (for example after attaching to or resuming a busy daemon session).
    fn cancel_active_turn(&mut self) {}

    /// Requests foreground-to-background task detachment on a daemon-hosted turn.
    fn detach_daemon_task(&mut self) -> bool {
        false
    }

    /// Sends a model switch to the daemon via `session/set_config_option`.
    fn switch_daemon_model(&mut self, _target: &str) -> Option<std::result::Result<(), String>> {
        None
    }

    /// Appends a user context message (such as `!cmd` shell output) to an idle daemon session via
    /// `_session/inject_context`.
    fn inject_daemon_context(
        &mut self,
        _content: String,
    ) -> Option<std::result::Result<(), String>> {
        None
    }

    /// Invokes a plugin slash command on the daemon via `_session/invoke_plugin_command`.
    /// Returns `true` when handled by the daemon host and `false` in standalone mode.
    fn invoke_daemon_plugin_command(
        &mut self,
        _req: DaemonPluginCommandRequest,
        _tx: &tokio::sync::mpsc::UnboundedSender<BackgroundEvent>,
    ) -> bool {
        false
    }

    fn take_daemon_event_rx(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<DaemonHostEvent>> {
        None
    }

    fn fetch_daemon_sessions(
        &self,
        _cwd: Option<PathBuf>,
        _tx: &tokio::sync::mpsc::UnboundedSender<BackgroundEvent>,
    ) {
    }

    fn reset_context_fill(&mut self) {}

    fn reset_session_state(&mut self) {}

    fn ensure_session<'a>(
        &'a mut self,
        _title: &'a str,
        _model: &'a str,
        _working_dir: &'a str,
    ) -> EnsureSessionFuture<'a> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn detach_session(&mut self) {}

    /// Closes a daemon-backed side-chat session if this client is the last attached client.
    fn close_side_session(&mut self, _session_id: Option<&str>) {}

    fn open_editor(&mut self, terminal: &mut Terminal<B>, initial: &str) -> Result<EditorOutcome>;

    fn fork_session<'a>(
        &'a mut self,
        source_id: Option<&'a str>,
        at: ForkPoint,
        title: Option<&'a str>,
        read_only: bool,
    ) -> ForkSessionFuture<'a>;

    fn switch_session<'a>(&'a mut self, session_id: &'a str) -> SwitchSessionFuture<'a>;

    fn idle_compaction_config(&self) -> Option<(Duration, u64)> {
        None
    }

    fn compaction_keep_recent_tokens(&self) -> u64 {
        0
    }

    fn start_compact(
        &mut self,
        _messages: Vec<Message>,
        _trigger: CompactionTrigger,
        _focus: Option<String>,
        _cancel: CancellationToken,
    ) -> Option<DetachedCompactFuture> {
        None
    }

    fn commit_compact<'a>(
        &'a mut self,
        _prepared: CompactPrepared,
        _messages: &'a mut Vec<Message>,
    ) -> CommitCompactFuture<'a> {
        Box::pin(std::future::ready(Err(CompactionError::NothingToCompact)))
    }

    fn start_complete(
        &mut self,
        _params: HostCompleteParams,
        _cancel: CancellationToken,
    ) -> Option<CompleteFuture> {
        None
    }

    fn switch_model(
        &mut self,
        _target: &str,
        _current_effort: Option<ReasoningEffort>,
    ) -> std::result::Result<ModelSwitchOutcome, String> {
        Err(MODEL_SWITCHING_UNAVAILABLE_MESSAGE.to_owned())
    }

    fn switch_profile<'a>(
        &'a mut self,
        _target: Option<&'a str>,
        _has_history: bool,
    ) -> SwitchProfileFuture<'a> {
        Box::pin(async { Err(PROFILE_SWITCH_UNAVAILABLE_MESSAGE.to_owned()) })
    }

    fn set_reasoning_effort(
        &mut self,
        requested: ReasoningEffort,
        _active_model_key: Option<&str>,
    ) -> Option<ReasoningEffort> {
        Some(requested)
    }

    fn set_max_parallel_tool_calls(&mut self, _limit: Option<usize>) {}

    fn plugin_reloader(&self) -> Option<Arc<dyn PluginReloader>> {
        None
    }

    fn doctor_runner(&self) -> Option<Arc<dyn DoctorRunner>> {
        None
    }

    fn apply_prepared_plugins(&mut self, _prepared: PreparedPlugins) -> PluginReloadOutcome {
        PluginReloadOutcome::default()
    }

    fn apply_prepared_single_plugin(
        &mut self,
        _name: &str,
        _prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        SinglePluginReloadOutcome::default()
    }

    fn apply_service_restart(
        &mut self,
        _plugin_name: &str,
        _refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
    }

    fn sync_context_metadata(&self, _app: &mut App) {}

    fn has_permission_classifier(&self) -> bool {
        false
    }

    fn set_session_mode(&mut self, _mode: SessionMode) {}

    fn set_mouse_capture(&mut self, _terminal: &mut Terminal<B>, _enabled: bool) -> Result<()> {
        Ok(())
    }

    fn copy_to_clipboard(&mut self, text: &str) -> io::Result<CopySummary>;

    fn on_auto_compacted(&mut self, _app: &mut App) {}

    fn on_suspend(&mut self, terminal: &mut Terminal<B>) -> Result<()>;

    fn on_resume(&mut self, terminal: &mut Terminal<B>) -> Result<()>;

    fn on_prompt_wait(&mut self, input: HookInput);
}

pub(super) struct AgentHost {
    pub(super) agent: Agent,
    pub(super) base_tools: Arc<ToolRegistry>,
    pub(super) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(super) model_resolver: Option<Arc<ConfigModelResolver>>,
    pub(super) plugin_reloader: Option<Arc<dyn PluginReloader>>,
    pub(super) doctor_runner: Option<Arc<dyn DoctorRunner>>,
    pub(super) cwd: PathBuf,
    pub(super) keyboard_enhancement: bool,
}

impl AgentHost {
    fn spawner(&self) -> AgentSpawner {
        let spawner = AgentSpawner::from_agent(&self.agent);
        match &self.session_store {
            Some(store) => spawner.with_session_store(Arc::clone(store)),
            None => spawner,
        }
    }
}

impl RunnerHost<CrosstermBackend<io::Stdout>> for AgentHost {
    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
        cancel: CancellationToken,
        detach: DetachHandle,
        prompt_origin: SteeringOrigin,
    ) -> AgentEventStream {
        self.agent.run(
            messages,
            RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel)
                .with_detach(detach)
                .with_prompt_origin(prompt_origin),
        )
    }

    fn start_ephemeral_fork(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        cancel: CancellationToken,
    ) -> std::result::Result<AgentEventStream, String> {
        let spec = SpawnSpec::ephemeral_fork(prompt, self.cwd.clone(), history);
        AgentSpawner::from_agent(&self.agent)
            .spawn_stream(spec, RunOptions::default().with_cancel(cancel))
            .map(|run| run.stream)
            .map_err(|err| err.to_string())
    }

    fn start_side_turn(
        &mut self,
        history: Vec<Message>,
        prompt: String,
        session_id: Option<String>,
        cancel: CancellationToken,
    ) -> StartSideTurnFuture<'_> {
        Box::pin(async move {
            let persistence =
                session_id.map_or(SpawnPersistence::Ephemeral, SpawnPersistence::AttachSession);
            let spec = SpawnSpec {
                context: SpawnContext::Fork(history),
                lifecycle: SpawnLifecycle::Persistent,
                persistence,
                read_only: true,
                fire_hooks: false,
                ..SpawnSpec::new(prompt, self.cwd.clone())
            };
            self.spawner()
                .spawn_stream_async(spec, RunOptions::default().with_cancel(cancel))
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn persist_turn_messages<'a>(
        &'a mut self,
        messages: &'a [Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> PersistMessagesFuture<'a> {
        Box::pin(persist_agent_turn_messages(
            &self.agent,
            messages,
            persisted_prefix_len,
            compacted,
        ))
    }

    fn persist_side_messages<'a>(
        &'a mut self,
        session_id: Option<&'a str>,
        messages: &'a [Message],
        prefix_len: usize,
        compacted: bool,
    ) -> PersistMessagesFuture<'a> {
        Box::pin(async move {
            self.spawner()
                .persist_spawn_messages_with_compaction_async(
                    session_id, messages, prefix_len, compacted,
                )
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn on_rewind(&mut self, turn_index: usize) -> RewindFuture<'_> {
        Box::pin(rewind_agent_session(&mut self.agent, turn_index))
    }

    fn reset_context_fill(&mut self) {
        self.agent.reset_context_fill();
    }

    fn reset_session_state(&mut self) {
        self.agent.reset_session_state();
    }

    fn ensure_session<'a>(
        &'a mut self,
        title: &'a str,
        model: &'a str,
        working_dir: &'a str,
    ) -> EnsureSessionFuture<'a> {
        Box::pin(ensure_agent_session(
            &mut self.agent,
            self.session_store.as_ref(),
            title,
            model,
            working_dir,
        ))
    }

    fn detach_session(&mut self) {
        self.agent.clear_session();
    }

    fn open_editor(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
        initial: &str,
    ) -> Result<EditorOutcome> {
        suspend_and_edit(terminal, initial, self.keyboard_enhancement)
    }

    fn fork_session<'a>(
        &'a mut self,
        source_id: Option<&'a str>,
        at: ForkPoint,
        title: Option<&'a str>,
        _read_only: bool,
    ) -> ForkSessionFuture<'a> {
        Box::pin(async move {
            if self.session_store.is_none() {
                return Ok(None);
            }
            let Some(source_id) = source_id
                .map(str::to_owned)
                .or_else(|| self.agent.session().map(|(_, id)| id.to_owned()))
            else {
                return Err(anyhow!("nothing to fork yet, send a message first"));
            };
            let forked = self
                .spawner()
                .fork_session_async(&source_id, at, title)
                .await?;
            Ok(Some(forked))
        })
    }

    fn switch_session<'a>(&'a mut self, session_id: &'a str) -> SwitchSessionFuture<'a> {
        Box::pin(switch_agent_session(
            &mut self.agent,
            self.session_store.as_ref(),
            session_id,
        ))
    }

    fn idle_compaction_config(&self) -> Option<(Duration, u64)> {
        let compaction = &self.agent.config().compaction;
        compaction
            .effective_idle_timeout()
            .map(|timeout| (timeout, compaction.keep_recent_tokens))
    }

    fn compaction_keep_recent_tokens(&self) -> u64 {
        self.agent.config().compaction.keep_recent_tokens
    }

    fn start_compact(
        &mut self,
        messages: Vec<Message>,
        trigger: CompactionTrigger,
        focus: Option<String>,
        cancel: CancellationToken,
    ) -> Option<DetachedCompactFuture> {
        let fut = self
            .agent
            .compact_detached(messages, trigger, focus, cancel);
        Some(Box::pin(async move {
            fut.await
                .map(|result| result.map(|prepared| CompactPrepared::Agent(Box::new(prepared))))
        }))
    }

    fn commit_compact<'a>(
        &'a mut self,
        prepared: CompactPrepared,
        messages: &'a mut Vec<Message>,
    ) -> CommitCompactFuture<'a> {
        Box::pin(async move {
            match prepared {
                CompactPrepared::Agent(prepared) => {
                    self.agent
                        .commit_compaction_async(*prepared, messages)
                        .await
                }
                CompactPrepared::Daemon => Err(CompactionError::NothingToCompact),
                #[cfg(test)]
                CompactPrepared::Mock {
                    next_messages,
                    outcome,
                    ..
                } => {
                    *messages = next_messages;
                    Ok(*outcome)
                }
            }
        })
    }

    fn start_complete(
        &mut self,
        params: HostCompleteParams,
        cancel: CancellationToken,
    ) -> Option<CompleteFuture> {
        let resolver = self
            .model_resolver
            .as_deref()
            .map(|resolver| resolver as &dyn ox_core::subagent::ModelResolver);
        Some(Box::pin(
            self.agent.complete_detached(&params, resolver, cancel),
        ))
    }

    fn switch_model(
        &mut self,
        target: &str,
        current_effort: Option<ReasoningEffort>,
    ) -> std::result::Result<ModelSwitchOutcome, String> {
        switch_agent_model(
            &mut self.agent,
            self.model_resolver.as_deref(),
            target,
            current_effort,
        )
    }

    fn switch_profile<'a>(
        &'a mut self,
        target: Option<&'a str>,
        has_history: bool,
    ) -> SwitchProfileFuture<'a> {
        let reloader = self.plugin_reloader.clone();
        let base_tools = Arc::clone(&self.base_tools);
        Box::pin(async move {
            switch_agent_profile(
                &mut self.agent,
                &base_tools,
                self.model_resolver.as_deref(),
                reloader.as_deref(),
                target,
                has_history,
            )
            .await
        })
    }

    fn set_reasoning_effort(
        &mut self,
        requested: ReasoningEffort,
        active_model_key: Option<&str>,
    ) -> Option<ReasoningEffort> {
        set_agent_reasoning_effort(
            &mut self.agent,
            self.model_resolver.as_deref(),
            active_model_key,
            requested,
        )
    }

    fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        self.agent.set_max_parallel_tool_calls(limit);
    }

    fn plugin_reloader(&self) -> Option<Arc<dyn PluginReloader>> {
        self.plugin_reloader.clone()
    }

    fn doctor_runner(&self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.clone()
    }

    fn apply_prepared_plugins(&mut self, prepared: PreparedPlugins) -> PluginReloadOutcome {
        if let Some(reloader) = &self.plugin_reloader {
            return reloader.apply(&mut self.agent, prepared);
        }
        PluginReloadOutcome::default()
    }

    fn apply_prepared_single_plugin(
        &mut self,
        name: &str,
        prepared: PreparedPlugins,
    ) -> SinglePluginReloadOutcome {
        if let Some(reloader) = &self.plugin_reloader {
            return reloader.apply_one(&mut self.agent, name, prepared);
        }
        SinglePluginReloadOutcome::default()
    }

    fn apply_service_restart(
        &mut self,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) {
        if let Some(reloader) = &self.plugin_reloader {
            reloader.apply_service_restart(&mut self.agent, plugin_name, refreshed_prompt_sections);
        }
    }

    fn sync_context_metadata(&self, app: &mut App) {
        sync_agent_context_metadata(&self.agent, app);
    }

    fn has_permission_classifier(&self) -> bool {
        self.agent.hooks().has_permission_classifier()
    }

    fn set_session_mode(&mut self, mode: SessionMode) {
        self.agent.set_session_mode(mode);
    }

    fn set_mouse_capture(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
        enabled: bool,
    ) -> Result<()> {
        set_terminal_mouse_capture(terminal, enabled).map_err(Into::into)
    }

    fn copy_to_clipboard(&mut self, text: &str) -> io::Result<CopySummary> {
        copy_to_system_clipboard(text)
    }

    fn on_auto_compacted(&mut self, app: &mut App) {
        self.agent.refresh_system_prompt();
        sync_agent_context_metadata(&self.agent, app);
    }

    fn on_suspend(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        suspend_and_resume(terminal, self.keyboard_enhancement)
    }

    fn on_resume(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        resume_terminal(terminal, self.keyboard_enhancement)
    }

    fn on_prompt_wait(&mut self, input: HookInput) {
        spawn_prompt_wait_hooks(self.agent.hooks(), input);
    }
}

pub(super) async fn reload_plugins_in_place(
    plugins: Vec<Arc<PluginClient>>,
) -> PluginReloadOutcome {
    let mut retained = Vec::with_capacity(plugins.len());
    let mut failed = Vec::new();
    for client in plugins {
        if let Err(err) = client.reload().await {
            failed.push((client.manifest().name.clone(), err.to_string()));
        }
        retained.push(client);
    }
    PluginReloadOutcome {
        plugins: retained,
        failed,
    }
}

pub(super) fn spawn_prompt_wait_hooks(hooks: &HookRunner, input: HookInput) {
    if !hooks.has_hooks_for(HookEvent::PromptWait) {
        return;
    }
    let hooks = hooks.clone();
    tokio::spawn(async move {
        match hooks.run(&input).await {
            HookOutcome::Allow { .. } | HookOutcome::Block { .. } => {}
            HookOutcome::Error { message } => {
                tracing::warn!(error = %message, "PromptWait hook failed");
            }
        }
    });
}

pub(super) fn sync_agent_context_metadata(agent: &Agent, app: &mut App) {
    app.set_context_metadata(compute_agent_context_metadata(agent));
    app.set_permission_classifier(agent.hooks().has_permission_classifier());
}
