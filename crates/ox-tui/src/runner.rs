//! Async terminal runner driving [`App`] with Crossterm events and [`Agent`].

mod actions;
mod recap;
mod statusline;
mod terminal;

pub use terminal::restore_terminal_on_panic;

use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use crossterm::event::{Event, EventStream, KeyEventKind, MouseEventKind};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::{FutureExt as _, Stream, StreamExt as _};
use ox_core::agent::{
    Agent, AgentEvent, AgentEventStream, CancellationToken, PreparedCompaction, RunOptions,
    SteeringOrigin, SteeringReceiver, SteeringSender,
};
use ox_core::client::ReasoningEffort;
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::config::MODEL_SWITCHING_UNAVAILABLE_MESSAGE;
use ox_core::context::compute_agent_context_metadata;
use ox_core::hooks::{HookEvent, HookInput, HookOutcome, HookRunner, PromptWaitKind};
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginClient, PluginCommandOutput, PluginError, PluginHint, PluginTaskEvent,
};
use ox_core::prompt::PromptSection;
use ox_core::session::ForkPoint;
use ox_core::subagent::{
    AgentSpawner, ConfigModelResolver, ForkedSession, ResolvedModelTarget, SpawnContext,
    SpawnLifecycle, SpawnPersistence, SpawnRun, SpawnSpec, TeamEvent,
};
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

#[cfg(test)]
use self::actions::{
    MAX_SHELL_OUTPUT_BYTES, apply_compact_result, apply_plugin_reload_outcome, copy_and_report_to,
    format_shell_output, handle_fork_session, handle_switch_session, run_local_shell_command,
    run_local_shell_command_with_cancel, spawn_clipboard_paste_with, spawn_plugin_command,
    write_file_and_report,
};
use self::actions::{
    apply_clipboard_paste_outcome, apply_compact_outcome, apply_plugin_command_outcome,
    apply_plugin_load_outcome, apply_recap_outcome, apply_service_restart_outcome,
    apply_single_plugin_task_outcome, cancel_active_recap, handle_app_action,
    persist_agent_turn_messages, rewind_agent_session, set_agent_reasoning_effort,
    spawn_diff_refresh, spawn_idle_compact, spawn_plugin_load, spawn_recap, start_mailbox_turn,
    switch_agent_model, switch_agent_session,
};
use self::statusline::StatuslineRefresher;
use self::terminal::{TerminalGuard, resume_terminal, suspend_and_edit, suspend_and_resume};
use crate::app::{App, AppAction, FullscreenMode, PluginLoadKind, with_session_store};
use crate::diff::DiffSnapshot;
use crate::doctor::{DoctorReport, DoctorRunner};
use crate::render::plugin_view_types::CachedPluginView;
use crate::render::ui::{WIDE_SPLIT_MIN_WIDTH, render};

const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(100);
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const PLUGIN_VIEW_RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);
const MAX_DRAIN_AGENT_EVENTS: usize = 256;

trait SyncOutputBackend: Backend {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: io::Write> SyncOutputBackend for CrosstermBackend<W> {
    fn begin_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::queue!(self, BeginSynchronizedUpdate)
    }

    fn end_synchronized_update(&mut self) -> io::Result<()> {
        crossterm::execute!(self, EndSynchronizedUpdate)
    }
}

#[cfg(test)]
impl SyncOutputBackend for ratatui::backend::TestBackend {}

fn draw_synchronized<B: SyncOutputBackend>(terminal: &mut Terminal<B>, app: &mut App) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    terminal.backend_mut().begin_synchronized_update()?;
    let draw_result = terminal.draw(|frame| render(app, frame)).map(|_| ());
    let end_result = terminal.backend_mut().end_synchronized_update();
    draw_result?;
    end_result?;
    Ok(())
}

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
    pub guard_rules: Option<Vec<String>>,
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

/// Two-phase plugin reloader: `prepare` runs off the TUI event loop without borrowing [`Agent`],
/// and `apply` swaps the prepared plugins onto [`Agent`] synchronously.
#[async_trait]
pub trait PluginReloader: Send + Sync {
    async fn prepare(&self) -> Result<PreparedPlugins>;

    fn apply(&self, agent: &mut Agent, prepared: PreparedPlugins) -> PluginReloadOutcome;

    /// Discovers, spawns, and queries a single plugin matching `name` off the TUI event loop.
    async fn prepare_one(&self, _name: &str) -> Result<PreparedPlugins> {
        self.prepare().await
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
}

type CompactResult = std::result::Result<(Vec<Message>, CompactionOutcome), CompactionError>;

pub(super) enum CompactPrepared {
    Agent(PreparedCompaction),
    #[cfg(test)]
    Mock {
        original_messages: Vec<Message>,
        next_messages: Vec<Message>,
        outcome: CompactionOutcome,
    },
}

impl CompactPrepared {
    pub(super) fn matches_history(&self, messages: &[Message]) -> bool {
        match self {
            Self::Agent(prepared) => prepared.matches_history(messages),
            #[cfg(test)]
            Self::Mock {
                original_messages, ..
            } => original_messages.as_slice() == messages,
        }
    }
}

type DetachedCompactFuture = Pin<
    Box<
        dyn Future<Output = Option<std::result::Result<CompactPrepared, CompactionError>>>
            + Send
            + 'static,
    >,
>;

type CompleteFuture = Pin<
    Box<
        dyn Future<Output = Option<std::result::Result<HostCompleteResult, String>>>
            + Send
            + 'static,
    >,
>;

pub(super) struct ModelSwitchOutcome {
    pub(super) target: ResolvedModelTarget,
    pub(super) active_model_key: Option<String>,
    pub(super) requested_effort: Option<ReasoningEffort>,
}

trait RunnerHost<B: Backend> {
    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
        cancel: CancellationToken,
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
    ) -> std::result::Result<SpawnRun, String>;

    fn persist_turn_messages(
        &mut self,
        messages: &[Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> std::result::Result<(), String>;

    fn persist_side_messages(
        &mut self,
        session_id: Option<&str>,
        messages: &[Message],
        prefix_len: usize,
        compacted: bool,
    ) -> std::result::Result<(), String>;

    fn on_rewind(&mut self, turn_index: usize) -> std::result::Result<(), String>;

    fn reset_context_fill(&mut self) {}

    fn open_editor(&mut self, terminal: &mut Terminal<B>, initial: &str) -> Result<EditorOutcome>;

    fn fork_session(
        &mut self,
        source_id: Option<&str>,
        at: ForkPoint,
        title: Option<&str>,
    ) -> Result<Option<ForkedSession>>;

    fn switch_session(&mut self, session_id: &str) -> Result<(Vec<Message>, bool)>;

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

    fn commit_compact(
        &mut self,
        _prepared: CompactPrepared,
        _messages: &mut Vec<Message>,
    ) -> std::result::Result<CompactionOutcome, CompactionError> {
        Err(CompactionError::NothingToCompact)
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

    fn set_reasoning_effort(
        &mut self,
        requested: ReasoningEffort,
        _active_model_key: Option<&str>,
    ) -> Option<ReasoningEffort> {
        Some(requested)
    }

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

    fn set_session_mode(&mut self, _mode: SessionMode) {}

    fn on_auto_compacted(&mut self, _app: &mut App) {}

    fn on_suspend(&mut self, terminal: &mut Terminal<B>) -> Result<()>;

    fn on_resume(&mut self, terminal: &mut Terminal<B>) -> Result<()>;

    fn on_prompt_wait(&mut self, input: HookInput);
}

struct AgentHost {
    agent: Agent,
    model_resolver: Option<Arc<ConfigModelResolver>>,
    plugin_reloader: Option<Arc<dyn PluginReloader>>,
    doctor_runner: Option<Arc<dyn DoctorRunner>>,
    cwd: PathBuf,
    mouse_capture: bool,
    keyboard_enhancement: bool,
}

impl RunnerHost<CrosstermBackend<io::Stdout>> for AgentHost {
    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        steering: SteeringReceiver,
        cancel: CancellationToken,
    ) -> AgentEventStream {
        self.agent.run(
            messages,
            RunOptions::default()
                .with_steering(steering)
                .with_cancel(cancel),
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
    ) -> std::result::Result<SpawnRun, String> {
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
        AgentSpawner::from_agent(&self.agent)
            .spawn_stream(spec, RunOptions::default().with_cancel(cancel))
            .map_err(|err| err.to_string())
    }

    fn persist_turn_messages(
        &mut self,
        messages: &[Message],
        persisted_prefix_len: usize,
        compacted: bool,
    ) -> std::result::Result<(), String> {
        persist_agent_turn_messages(&self.agent, messages, persisted_prefix_len, compacted)
    }

    fn persist_side_messages(
        &mut self,
        session_id: Option<&str>,
        messages: &[Message],
        prefix_len: usize,
        compacted: bool,
    ) -> std::result::Result<(), String> {
        AgentSpawner::from_agent(&self.agent)
            .persist_spawn_messages_with_compaction(session_id, messages, prefix_len, compacted)
            .map_err(|err| err.to_string())
    }

    fn on_rewind(&mut self, turn_index: usize) -> std::result::Result<(), String> {
        rewind_agent_session(&mut self.agent, turn_index)
    }

    fn reset_context_fill(&mut self) {
        self.agent.reset_context_fill();
    }

    fn open_editor(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
        initial: &str,
    ) -> Result<EditorOutcome> {
        suspend_and_edit(
            terminal,
            initial,
            self.mouse_capture,
            self.keyboard_enhancement,
        )
    }

    fn fork_session(
        &mut self,
        source_id: Option<&str>,
        at: ForkPoint,
        title: Option<&str>,
    ) -> Result<Option<ForkedSession>> {
        let Some((_, active_id)) = self.agent.session() else {
            return Ok(None);
        };
        let source_id = source_id.unwrap_or(active_id);
        let forked = AgentSpawner::from_agent(&self.agent).fork_session(source_id, at, title)?;
        Ok(Some(forked))
    }

    fn switch_session(&mut self, session_id: &str) -> Result<(Vec<Message>, bool)> {
        switch_agent_session(&mut self.agent, session_id)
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
            fut.await.map(|result| result.map(CompactPrepared::Agent))
        }))
    }

    fn commit_compact(
        &mut self,
        prepared: CompactPrepared,
        messages: &mut Vec<Message>,
    ) -> std::result::Result<CompactionOutcome, CompactionError> {
        match prepared {
            CompactPrepared::Agent(prepared) => self.agent.commit_compaction(prepared, messages),
            #[cfg(test)]
            CompactPrepared::Mock {
                next_messages,
                outcome,
                ..
            } => {
                *messages = next_messages;
                Ok(outcome)
            }
        }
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

    fn set_session_mode(&mut self, mode: SessionMode) {
        self.agent.set_session_mode(mode);
    }

    fn on_auto_compacted(&mut self, app: &mut App) {
        self.agent.refresh_system_prompt();
        sync_agent_context_metadata(&self.agent, app);
    }

    fn on_suspend(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        suspend_and_resume(terminal, self.mouse_capture, self.keyboard_enhancement)
    }

    fn on_resume(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        resume_terminal(terminal, self.mouse_capture, self.keyboard_enhancement)
    }

    fn on_prompt_wait(&mut self, input: HookInput) {
        spawn_prompt_wait_hooks(self.agent.hooks(), input);
    }
}

async fn reload_plugins_in_place(plugins: Vec<Arc<PluginClient>>) -> PluginReloadOutcome {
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
        guard_rules: None,
    }
}

fn spawn_prompt_wait_hooks(hooks: &HookRunner, input: HookInput) {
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

pub async fn run_tui(agent: Agent, mut app: App) -> Result<()> {
    if app.session_store().is_none()
        && let Some((store, _)) = agent.session()
    {
        app.set_session_store(Arc::clone(store));
    }
    sync_agent_context_metadata(&agent, &mut app);
    let mouse_capture = app.mouse_capture();
    let mut guard = TerminalGuard::enter(mouse_capture)?;
    let keyboard_enhancement = guard.keyboard_enhancement();
    let mut events = EventStream::new();
    let mut signals = unix_signal_stream()?;
    let model_resolver = app.model_resolver();
    let plugin_reloader = app.take_plugin_reloader();
    let doctor_runner = app.take_doctor_runner();
    let host = AgentHost {
        agent,
        model_resolver,
        plugin_reloader,
        doctor_runner,
        cwd: prompt_wait_cwd(&app),
        mouse_capture,
        keyboard_enhancement,
    };
    let result = run_loop(
        guard.terminal_mut(),
        &mut app,
        &mut events,
        &mut signals,
        host,
    )
    .await;
    if let Some(team) = app.take_team() {
        _ = team.shutdown_all().await;
    }
    if let Some(handle) = app.take_peer_handle() {
        handle.shutdown().await;
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalEvent {
    Terminate,
    Continue,
}

fn unix_signal_stream() -> Result<impl Stream<Item = SignalEvent> + Unpin> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigcont = signal(SignalKind::from_raw(rustix::process::Signal::CONT.as_raw()))?;
    Ok(futures_util::stream::poll_fn(move |cx| {
        poll_unix_signals(
            sigterm.poll_recv(cx),
            sighup.poll_recv(cx),
            sigcont.poll_recv(cx),
        )
    }))
}

const fn poll_unix_signals(
    sigterm: Poll<Option<()>>,
    sighup: Poll<Option<()>>,
    sigcont: Poll<Option<()>>,
) -> Poll<Option<SignalEvent>> {
    if matches!(sigterm, Poll::Ready(Some(()))) || matches!(sighup, Poll::Ready(Some(()))) {
        return Poll::Ready(Some(SignalEvent::Terminate));
    }
    if matches!(sigcont, Poll::Ready(Some(()))) {
        return Poll::Ready(Some(SignalEvent::Continue));
    }
    Poll::Pending
}

enum EditorOutcome {
    Updated(String),
    Failed(anyhow::Error),
}

struct PluginCommandOutcome {
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: Option<u64>,
    parsed_view: Option<CachedPluginView>,
    result: Result<PluginCommandOutput, PluginError>,
}

enum LoopControl {
    Continue,
    Break,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TurnPersistence {
    persisted_prefix_len: usize,
    unsaved_turn_compacted: Option<bool>,
}

impl TurnPersistence {
    const fn new(persisted_prefix_len: usize) -> Self {
        Self {
            persisted_prefix_len,
            unsaved_turn_compacted: None,
        }
    }

    const fn prefix_len(self) -> usize {
        self.persisted_prefix_len
    }

    const fn unsaved_compacted(self) -> Option<bool> {
        self.unsaved_turn_compacted
    }

    const fn has_unsaved_turn(self) -> bool {
        self.unsaved_turn_compacted.is_some()
    }

    const fn reset(&mut self, prefix_len: usize) {
        self.persisted_prefix_len = prefix_len;
        self.unsaved_turn_compacted = None;
    }

    fn clamp_to(&mut self, message_len: usize) {
        self.persisted_prefix_len = self.persisted_prefix_len.min(message_len);
        if self.persisted_prefix_len >= message_len {
            self.unsaved_turn_compacted = None;
        }
    }

    fn mark_unsaved(&mut self, compacted: bool) {
        self.unsaved_turn_compacted =
            Some(self.unsaved_turn_compacted.unwrap_or(false) || compacted);
    }
}

#[derive(Default)]
struct ActiveTurn {
    stream: Option<AgentEventStream>,
    steering: Option<SteeringSender>,
    cancel: Option<CancellationToken>,
    active_tool_calls: HashSet<String>,
    model_turn_started_at: Option<Instant>,
    peer_steering_injected: usize,
    compacted: bool,
}

impl ActiveTurn {
    fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.stream = None;
        self.steering = None;
        self.clear_turn_metrics();
    }

    fn clear_turn_metrics(&mut self) {
        self.active_tool_calls.clear();
        self.model_turn_started_at = None;
        self.peer_steering_injected = 0;
        self.compacted = false;
    }

    fn reset_model_turn(&mut self) {
        self.model_turn_started_at = Some(Instant::now());
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
struct ActiveBtw {
    stream: Option<AgentEventStream>,
    cancel: Option<CancellationToken>,
}

impl ActiveBtw {
    fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.stream = None;
    }
}

impl Drop for ActiveBtw {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
struct ActiveSideTurn {
    stream: Option<AgentEventStream>,
    cancel: Option<CancellationToken>,
    session_id: Option<String>,
    prefix_len: usize,
    compacted: bool,
}

impl ActiveSideTurn {
    fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.stream = None;
        self.session_id = None;
        self.prefix_len = 0;
        self.compacted = false;
    }
}

impl Drop for ActiveSideTurn {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
pub(super) struct ActivePluginLoad {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ActivePluginLoad {
    fn set(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.abort_and_clear();
        self.task = Some(handle);
    }

    fn clear(&mut self) {
        self.task = None;
    }

    fn abort_and_clear(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for ActivePluginLoad {
    fn drop(&mut self) {
        self.abort_and_clear();
    }
}

struct ShellCommandOutcome {
    command: String,
    output: String,
    exit_code: Option<i32>,
    inject: bool,
}

enum PreparedPluginPayload {
    Prepared(Result<PreparedPlugins>),
    InPlace(PluginReloadOutcome),
}

struct PluginLoadOutcome {
    kind: PluginLoadKind,
    payload: PreparedPluginPayload,
}

enum SinglePluginPayload {
    Prepared(Result<PreparedPlugins>),
    InPlace(std::result::Result<Arc<PluginClient>, String>),
}

struct SinglePluginTaskOutcome {
    target: String,
    payload: SinglePluginPayload,
}

enum ServiceRestartOutcome {
    Completed(std::result::Result<Option<Vec<PromptSection>>, String>),
    FallbackToPluginReload,
}

struct ServiceRestartTaskOutcome {
    plugin: String,
    service: String,
    outcome: ServiceRestartOutcome,
}

type ClipboardPasteOutcome = std::result::Result<crate::clipboard::ClipboardContent, String>;

struct DiffRefreshOutcome {
    generation: u64,
    manual: bool,
    result: std::result::Result<DiffSnapshot, String>,
}

struct DoctorRunOutcome {
    generation: u64,
    result: std::result::Result<DoctorReport, String>,
}

#[derive(Default)]
pub(super) struct ActiveBackgroundOp {
    cancel: Option<CancellationToken>,
    generation: u64,
}

impl ActiveBackgroundOp {
    pub(super) const fn is_active(&self) -> bool {
        self.cancel.is_some()
    }

    pub(super) fn start(&mut self) -> (u64, CancellationToken) {
        self.cancel_and_clear();
        self.generation = self.generation.wrapping_add(1);
        let token = CancellationToken::new();
        self.cancel = Some(token.clone());
        (self.generation, token)
    }

    pub(super) fn take_if_matching(&mut self, generation: u64) -> bool {
        if self.cancel.is_some() && self.generation == generation {
            self.cancel = None;
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl Drop for ActiveBackgroundOp {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

struct CompactOutcome {
    generation: u64,
    manual: bool,
    result: std::result::Result<CompactPrepared, CompactionError>,
}

struct RecapOutcome {
    generation: u64,
    manual: bool,
    result: std::result::Result<HostCompleteResult, String>,
}

enum BackgroundEvent {
    PluginCommand(Box<PluginCommandOutcome>),
    PluginLoad(PluginLoadOutcome),
    SinglePluginTask(SinglePluginTaskOutcome),
    ServiceRestart(ServiceRestartTaskOutcome),
    ShellCommand(ShellCommandOutcome),
    ClipboardPaste(ClipboardPasteOutcome),
    TaskCancelNotice(String),
    DiffRefresh(DiffRefreshOutcome),
    Doctor(DoctorRunOutcome),
    Compact(CompactOutcome),
    Recap(RecapOutcome),
}

struct CancelOnDrop(CancellationToken);

impl CancelOnDrop {
    fn new() -> Self {
        Self(CancellationToken::new())
    }

    fn child_token(&self) -> CancellationToken {
        self.0.child_token()
    }

    fn cancel(&self) {
        self.0.cancel();
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct LoopContext<'ctx, B: Backend, H: RunnerHost<B>> {
    terminal: &'ctx mut Terminal<B>,
    terminal_size: &'ctx mut (u16, u16),
    plugin_view_resize_deadline: &'ctx mut Option<Instant>,
    app: &'ctx mut App,
    turn_persistence: &'ctx mut TurnPersistence,
    active_turn: &'ctx mut ActiveTurn,
    active_btw: &'ctx mut ActiveBtw,
    active_side: &'ctx mut ActiveSideTurn,
    active_plugin_load: &'ctx mut ActivePluginLoad,
    active_manual_compact: &'ctx mut ActiveBackgroundOp,
    active_idle_compact: &'ctx mut ActiveBackgroundOp,
    active_recap: &'ctx mut ActiveBackgroundOp,
    host: &'ctx mut H,
    background_tx: &'ctx mpsc::UnboundedSender<BackgroundEvent>,
    shell_cancel: &'ctx CancelOnDrop,
}

impl<B: Backend, H: RunnerHost<B>> LoopContext<'_, B, H> {
    pub(super) fn cancel_all_active(&mut self) {
        self.active_turn.cancel_and_clear();
        self.active_btw.cancel_and_clear();
        self.active_side.cancel_and_clear();
        self.active_plugin_load.abort_and_clear();
        self.active_manual_compact.cancel_and_clear();
        self.active_idle_compact.cancel_and_clear();
        cancel_active_recap(self.app, self.active_recap);
        self.shell_cancel.cancel();
    }
}

struct LoopState {
    terminal_size: (u16, u16),
    plugin_view_resize_deadline: Option<Instant>,
    turn_persistence: TurnPersistence,
    active_turn: ActiveTurn,
    active_btw: ActiveBtw,
    active_side: ActiveSideTurn,
    active_plugin_load: ActivePluginLoad,
    active_manual_compact: ActiveBackgroundOp,
    active_idle_compact: ActiveBackgroundOp,
    active_recap: ActiveBackgroundOp,
    shell_cancel: CancelOnDrop,
    refresher: StatuslineRefresher,
    background_tx: mpsc::UnboundedSender<BackgroundEvent>,
    background_rx: mpsc::UnboundedReceiver<BackgroundEvent>,
    plugin_hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<ox_core::plugin::PluginLifecycleEvent>>,
    plugin_task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    permission_rx: Option<crate::permissions::PermissionRequestReceiver>,
    mailbox_notify: Option<Arc<Notify>>,
    prompt_wait: PromptWaitTracker,
    spinner_tick: Option<tokio::time::Interval>,
    signals_closed: bool,
    redraw: RedrawState,
}

impl LoopState {
    fn new<B: Backend, H: RunnerHost<B>>(
        initial_size: (u16, u16),
        app: &mut App,
        host: &H,
    ) -> Self {
        let (background_tx, background_rx) = mpsc::unbounded_channel();
        let mut active_plugin_load = ActivePluginLoad::default();

        if app.tui_config().layout.diff_pane
            && initial_size.0 >= WIDE_SPLIT_MIN_WIDTH
            && app.active_side_pane().is_none()
            && let AppAction::RefreshDiff {
                scope,
                generation,
                manual,
            } = app.open_diff_pane(false)
        {
            spawn_diff_refresh(app, scope, generation, manual, &background_tx);
        }

        if app.take_startup_plugin_load() {
            _ = spawn_plugin_load(
                app,
                host,
                &background_tx,
                &mut active_plugin_load,
                PluginLoadKind::Startup,
            );
        }

        app.record_activity(Instant::now().into_std());

        Self {
            terminal_size: initial_size,
            plugin_view_resize_deadline: None,
            turn_persistence: TurnPersistence::new(app.messages().len()),
            active_turn: ActiveTurn::default(),
            active_btw: ActiveBtw::default(),
            active_side: ActiveSideTurn::default(),
            active_plugin_load,
            active_manual_compact: ActiveBackgroundOp::default(),
            active_idle_compact: ActiveBackgroundOp::default(),
            active_recap: ActiveBackgroundOp::default(),
            shell_cancel: CancelOnDrop::new(),
            refresher: StatuslineRefresher::new(),
            background_tx,
            background_rx,
            plugin_hint_rx: app.take_plugin_hint_receiver(),
            plugin_lifecycle_rx: app.take_plugin_lifecycle_receiver(),
            plugin_task_event_rx: app.take_plugin_task_event_receiver(),
            team_event_rx: app.take_team_event_receiver(),
            permission_rx: app.take_permission_receiver(),
            mailbox_notify: app.take_mailbox_notify(),
            prompt_wait: PromptWaitTracker::new(app),
            spinner_tick: None,
            signals_closed: false,
            redraw: RedrawState::default(),
        }
    }

    fn context<'a, B: Backend, H: RunnerHost<B>>(
        &'a mut self,
        terminal: &'a mut Terminal<B>,
        app: &'a mut App,
        host: &'a mut H,
    ) -> LoopContext<'a, B, H> {
        LoopContext {
            terminal,
            terminal_size: &mut self.terminal_size,
            plugin_view_resize_deadline: &mut self.plugin_view_resize_deadline,
            app,
            turn_persistence: &mut self.turn_persistence,
            active_turn: &mut self.active_turn,
            active_btw: &mut self.active_btw,
            active_side: &mut self.active_side,
            active_plugin_load: &mut self.active_plugin_load,
            active_manual_compact: &mut self.active_manual_compact,
            active_idle_compact: &mut self.active_idle_compact,
            active_recap: &mut self.active_recap,
            host,
            background_tx: &self.background_tx,
            shell_cancel: &self.shell_cancel,
        }
    }
}

async fn run_loop<B, S, Sig, H>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut S,
    signals: &mut Sig,
    mut host: H,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    S: Stream<Item = io::Result<Event>> + Unpin,
    Sig: Stream<Item = SignalEvent> + Unpin,
    H: RunnerHost<B>,
{
    let size = terminal.size()?;
    let mut state = LoopState::new((size.width, size.height), app, &host);
    let redraw_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(redraw_timer);

    loop {
        prepare_and_render(
            terminal,
            app,
            &mut state.refresher,
            state.terminal_size.0,
            &mut state.spinner_tick,
            &mut state.redraw,
        )?;
        if app.should_quit() {
            break;
        }
        state.prompt_wait.sync(app, &mut host);

        let statusline_debounce = state.refresher.debounce_deadline();
        let notice_deadline = notice_expiry_deadline(app);
        let idle_compact_deadline = idle_compaction_deadline(app, &state, &host);
        tokio::select! {
            maybe_signal = signals.next(), if !state.signals_closed => {
                if matches!(handle_signal_event(maybe_signal, terminal, app, &mut state, &mut host)?, LoopControl::Break) {
                    break;
                }
            }

            maybe_event = events.next() => {
                if matches!(handle_terminal_select(maybe_event, terminal, app, &mut state, &mut host).await?, LoopControl::Break) {
                    break;
                }
            }

            maybe_agent = next_agent_event(&mut state.active_turn.stream), if state.active_turn.stream.is_some() => {
                handle_agent_select(maybe_agent, terminal, app, &mut state, &mut host, redraw_timer.as_mut()).await?;
            }

            maybe_btw = next_agent_event(&mut state.active_btw.stream), if state.active_btw.stream.is_some() => {
                let immediate = drain_btw_events(maybe_btw, app, &mut state.active_btw);
                schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer.as_mut());
            }

            maybe_side = next_agent_event(&mut state.active_side.stream), if state.active_side.stream.is_some() => {
                let immediate = drain_side_events(maybe_side, app, &mut state.active_side, &mut host);
                schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer.as_mut());
            }

            () = &mut redraw_timer, if state.redraw.redraw_pending => {
                state.redraw.redraw_pending = false;
                state.redraw.needs_redraw = true;
            }

            () = next_spinner_tick(&mut state.spinner_tick), if state.spinner_tick.is_some() => {
                app.tick_spinner();
                state.redraw.needs_redraw = true;
            }

            Some(event) = state.background_rx.recv() => {
                handle_background_event(event, app, &mut state, &mut host);
                state.redraw.needs_redraw = true;
            }

            maybe_hint = next_from_rx(&mut state.plugin_hint_rx), if state.plugin_hint_rx.is_some() => {
                handle_plugin_hint_event(maybe_hint, app, &mut state.plugin_hint_rx);
                state.redraw.needs_redraw = true;
            }

            maybe_lifecycle = next_from_rx(&mut state.plugin_lifecycle_rx), if state.plugin_lifecycle_rx.is_some() => {
                handle_optional_event(maybe_lifecycle, &mut state.plugin_lifecycle_rx, &mut state.redraw, |e| app.apply_plugin_lifecycle_event(e));
            }

            maybe_task = next_from_rx(&mut state.plugin_task_event_rx), if state.plugin_task_event_rx.is_some() => {
                handle_plugin_task_select(maybe_task, app, &mut state, redraw_timer.as_mut());
            }

            maybe_team = next_from_rx(&mut state.team_event_rx), if state.team_event_rx.is_some() => {
                handle_team_select(maybe_team, app, &mut state, redraw_timer.as_mut());
            }

            maybe_permission = next_from_rx(&mut state.permission_rx), if state.permission_rx.is_some() => {
                handle_optional_event(maybe_permission, &mut state.permission_rx, &mut state.redraw, |req| app.enqueue_permission_request(req));
            }

            () = wait_for_mailbox_notify(state.mailbox_notify.as_deref()), if state.mailbox_notify.is_some() && state.active_turn.stream.is_none() && !state.active_manual_compact.is_active() && !app.is_loading_plugins() => {
                handle_mailbox_notify(app, &mut state.active_turn, &mut state.active_idle_compact, &mut host, &mut state.redraw);
            }

            Some(lines) = state.refresher.result_rx.recv(), if state.refresher.in_flight => {
                state.redraw.needs_redraw |= apply_statusline_result(app, &mut state.refresher, lines);
            }

            () = sleep_until_optional(statusline_debounce), if statusline_debounce.is_some() => {
                state.refresher.flush_resize_debounce();
            }

            () = sleep_until_optional(state.plugin_view_resize_deadline), if state.plugin_view_resize_deadline.is_some() => {
                state.plugin_view_resize_deadline = None;
                flush_plugin_view_resize_debounce(app, state.terminal_size, &state.background_tx);
            }

            () = sleep_until_optional(notice_deadline.map(|(at, _)| at)), if notice_deadline.is_some() => {
                handle_notice_expiry(app, notice_deadline, &mut state.redraw);
            }

            () = sleep_until_optional(idle_compact_deadline), if idle_compact_deadline.is_some() => {
                spawn_idle_compact(app, &mut state.active_idle_compact, &mut host, &state.background_tx);
            }
        }
    }

    app.cancel_pending_permissions();
    app.clear_permission_cache();
    Ok(())
}

async fn handle_terminal_select<B, H>(
    maybe_event: Option<io::Result<Event>>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> Result<LoopControl>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let control = {
        let mut ctx = state.context(terminal, app, host);
        handle_terminal_event(maybe_event, &mut ctx).await?
    };
    if matches!(control, LoopControl::Break) {
        if state.redraw.redraw_pending {
            draw_synchronized(terminal, app)?;
        }
        return Ok(LoopControl::Break);
    }
    state.redraw.needs_redraw = true;
    Ok(LoopControl::Continue)
}

async fn handle_agent_select<B, H>(
    maybe_agent: Option<AgentEvent>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) -> Result<()>
where
    B: SyncOutputBackend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let immediate = drain_agent_events(
        maybe_agent,
        app,
        &mut state.turn_persistence,
        &mut state.active_turn,
        host,
        &state.background_tx,
    );
    if !app.is_busy()
        && state.active_turn.stream.is_none()
        && let Some(pending) = app.take_pending_compact()
    {
        draw_synchronized(terminal, app)?;
        let mut ctx = state.context(terminal, app, host);
        _ = handle_app_action(AppAction::Compact(pending.focus), &mut ctx).await?;
        state.redraw.needs_redraw = true;
    } else {
        schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
    }
    Ok(())
}

fn handle_plugin_task_select(
    maybe_task: Option<PluginTaskEvent>,
    app: &mut App,
    state: &mut LoopState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if let Some(immediate) = drain_unbounded_events(
        maybe_task,
        &mut state.plugin_task_event_rx,
        is_immediate_plugin_task_event,
        |event| app.apply_plugin_task_event(event),
    ) {
        schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
    }
}

fn handle_team_select(
    maybe_team: Option<TeamEvent>,
    app: &mut App,
    state: &mut LoopState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if let Some(immediate) = drain_unbounded_events(
        maybe_team,
        &mut state.team_event_rx,
        is_immediate_team_event,
        |event| app.apply_team_event(event),
    ) {
        schedule_agent_redraw(immediate, &mut state.redraw, redraw_timer);
    }
}

fn handle_signal_event<B: Backend, H: RunnerHost<B>>(
    maybe_signal: Option<SignalEvent>,
    terminal: &mut Terminal<B>,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) -> Result<LoopControl>
where
    B::Error: Send + Sync + 'static,
{
    match maybe_signal {
        Some(SignalEvent::Terminate) => {
            state.context(terminal, app, host).cancel_all_active();
            Ok(LoopControl::Break)
        }
        Some(SignalEvent::Continue) => {
            host.on_resume(terminal)?;
            let size = terminal.size()?;
            state.terminal_size = (size.width, size.height);
            state.redraw.needs_redraw = true;
            Ok(LoopControl::Continue)
        }
        None => {
            state.signals_closed = true;
            Ok(LoopControl::Continue)
        }
    }
}

fn handle_background_event<B: Backend, H: RunnerHost<B>>(
    event: BackgroundEvent,
    app: &mut App,
    state: &mut LoopState,
    host: &mut H,
) {
    match event {
        BackgroundEvent::PluginCommand(outcome) => {
            if !app.is_busy()
                && matches!(
                    &outcome.result,
                    Ok(out) if out.mode == ox_core::plugin::PluginCommandOutputMode::Prompt
                )
            {
                state.active_idle_compact.cancel_and_clear();
            }
            let applied_view =
                apply_plugin_command_outcome(*outcome, app, &mut state.active_turn, host);
            if applied_view && state.plugin_view_resize_deadline.is_none() {
                flush_plugin_view_resize_debounce(app, state.terminal_size, &state.background_tx);
            }
        }
        BackgroundEvent::PluginLoad(outcome) => {
            state.active_plugin_load.clear();
            apply_plugin_load_outcome(outcome, app, &mut state.active_turn, host);
        }
        BackgroundEvent::SinglePluginTask(outcome) => {
            apply_single_plugin_task_outcome(outcome, app, host);
        }
        BackgroundEvent::ServiceRestart(outcome) => {
            apply_service_restart_outcome(outcome, app, host, &state.background_tx);
        }
        BackgroundEvent::ShellCommand(outcome) => {
            if outcome.inject {
                state.active_idle_compact.cancel_and_clear();
            }
            apply_shell_command_outcome(app, outcome);
            if app.is_diff_pane_open()
                && let AppAction::RefreshDiff {
                    scope,
                    generation,
                    manual,
                } = app.request_diff_refresh(false)
            {
                spawn_diff_refresh(app, scope, generation, manual, &state.background_tx);
            }
        }
        BackgroundEvent::ClipboardPaste(outcome) => {
            apply_clipboard_paste_outcome(app, outcome);
        }
        BackgroundEvent::TaskCancelNotice(notice) => {
            app.report_task_cancel_error(notice);
        }
        BackgroundEvent::DiffRefresh(outcome) => {
            app.apply_diff_refresh_result(outcome.generation, outcome.manual, outcome.result);
        }
        BackgroundEvent::Doctor(outcome) => {
            app.apply_doctor_result(outcome.generation, outcome.result);
        }
        BackgroundEvent::Compact(outcome) => {
            apply_compact_outcome(
                outcome,
                app,
                &mut state.turn_persistence,
                &mut state.active_turn,
                &mut state.active_manual_compact,
                &mut state.active_idle_compact,
                host,
            );
        }
        BackgroundEvent::Recap(outcome) => {
            apply_recap_outcome(outcome, app, &mut state.active_recap);
        }
    }
}

fn handle_optional_event<T>(
    maybe_event: Option<T>,
    rx: &mut Option<mpsc::UnboundedReceiver<T>>,
    redraw: &mut RedrawState,
    apply: impl FnOnce(T),
) {
    match maybe_event {
        Some(event) => {
            apply(event);
            redraw.needs_redraw = true;
        }
        None => {
            *rx = None;
        }
    }
}

fn handle_mailbox_notify<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_turn: &mut ActiveTurn,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    redraw: &mut RedrawState,
) {
    if let Some(mailbox) = app.mailbox().cloned() {
        let pending = mailbox.drain_inbox(ROOT_PEER_ID);
        if !pending.is_empty() {
            active_idle_compact.cancel_and_clear();
            start_mailbox_turn(app, &pending, active_turn, host);
            redraw.needs_redraw = true;
        }
    }
}

fn handle_notice_expiry(
    app: &mut App,
    notice_deadline: Option<(Instant, std::time::Instant)>,
    redraw: &mut RedrawState,
) {
    let prune_at = notice_deadline.map_or_else(std::time::Instant::now, |(_, expires_at)| {
        std::time::Instant::now().max(expires_at)
    });
    app.expire_pending_quit(prune_at);
    app.prune_expired_notices(prune_at);
    app.expire_copied_code_block(prune_at);
    redraw.needs_redraw = true;
}

struct PromptWaitTracker {
    was_busy: bool,
    last_permission_id: Option<u64>,
}

impl PromptWaitTracker {
    const fn new(app: &App) -> Self {
        Self {
            was_busy: app.is_busy(),
            last_permission_id: None,
        }
    }

    fn sync<B: Backend, H: RunnerHost<B>>(&mut self, app: &App, host: &mut H) {
        let is_busy = app.is_busy();
        if self.was_busy && !is_busy {
            host.on_prompt_wait(
                HookInput::prompt_wait(
                    prompt_wait_cwd(app),
                    app.session_id().map(str::to_owned),
                    PromptWaitKind::IdlePrompt,
                )
                .with_trusted(app.workspace_trusted()),
            );
        }
        self.was_busy = is_busy;

        if let Some((id, tool_name, arguments, reason)) = app.active_permission_prompt() {
            if self.last_permission_id != Some(id) {
                self.last_permission_id = Some(id);
                host.on_prompt_wait(
                    HookInput::prompt_wait_permission(
                        prompt_wait_cwd(app),
                        app.session_id().map(str::to_owned),
                        tool_name,
                        arguments.clone(),
                        reason.map(str::to_owned),
                    )
                    .with_trusted(app.workspace_trusted()),
                );
            }
        } else {
            self.last_permission_id = None;
        }
    }
}

fn prompt_wait_cwd(app: &App) -> PathBuf {
    app.cwd()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default()
}

struct RedrawState {
    needs_redraw: bool,
    redraw_pending: bool,
    last_draw: Option<Instant>,
}

impl Default for RedrawState {
    fn default() -> Self {
        Self {
            needs_redraw: true,
            redraw_pending: false,
            last_draw: None,
        }
    }
}

fn prepare_and_render<B: SyncOutputBackend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    refresher: &mut StatuslineRefresher,
    terminal_width: u16,
    spinner_tick: &mut Option<tokio::time::Interval>,
    redraw: &mut RedrawState,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let now = std::time::Instant::now();
    let expired_quit = app.expire_pending_quit(now);
    let expired_notices = app.prune_expired_notices(now);
    let expired_copied = app.expire_copied_code_block(now);
    if expired_quit || expired_notices || expired_copied {
        redraw.needs_redraw = true;
    }
    sync_spinner_interval(app.needs_spinner(), spinner_tick);
    if redraw.needs_redraw {
        refresher.poll_refresh(app, terminal_width);
        draw_synchronized(terminal, app)?;
        redraw.needs_redraw = false;
        redraw.redraw_pending = false;
        redraw.last_draw = Some(Instant::now());
    }
    Ok(())
}

fn flush_plugin_view_resize_debounce(
    app: &mut App,
    terminal_size: (u16, u16),
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    let Some((plugin, command, args, generation)) = app.begin_plugin_view_resize(terminal_size)
    else {
        return;
    };
    actions::spawn_plugin_view_resize_refresh(
        app,
        tx,
        plugin,
        command,
        args,
        terminal_size,
        generation,
    );
}

fn notice_expiry_deadline(app: &App) -> Option<(Instant, std::time::Instant)> {
    let now = std::time::Instant::now();
    let expires_at = [
        app.next_notice_expiry(),
        app.quit_confirm_remaining(now)
            .map(|remaining| now + remaining),
        app.copied_code_block_expiry(),
    ]
    .into_iter()
    .flatten()
    .min()?;
    let remaining = expires_at.saturating_duration_since(now);
    Some((Instant::now() + remaining, expires_at))
}

fn apply_shell_command_outcome(app: &mut App, outcome: ShellCommandOutcome) {
    app.record_shell_result(
        outcome.command,
        outcome.output,
        outcome.exit_code,
        outcome.inject,
    );
}

fn apply_statusline_result(
    app: &mut App,
    refresher: &mut StatuslineRefresher,
    lines: Vec<ratatui::text::Line<'static>>,
) -> bool {
    let changed = app.statusline_lines() != lines.as_slice();
    if changed {
        app.set_statusline_lines(lines);
    }
    refresher.complete_in_flight();
    changed
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    if let Some(at) = deadline {
        tokio::time::sleep_until(at).await;
    }
}

async fn handle_terminal_event<B, H>(
    maybe_event: Option<io::Result<Event>>,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let Some(event_result) = maybe_event else {
        return Ok(LoopControl::Break);
    };
    match event_result? {
        Event::Key(key) => handle_key_event(key, ctx).await,

        Event::Mouse(mouse) => {
            if !matches!(mouse.kind, MouseEventKind::Moved) {
                let now = Instant::now().into_std();
                ctx.active_idle_compact.cancel_and_clear();
                ctx.app.record_activity(now);
            }
            let Some(action) = ctx.app.handle_mouse(mouse) else {
                return Ok(LoopControl::Continue);
            };
            handle_app_action(action, ctx).await
        }

        Event::Paste(text) => {
            let now = Instant::now().into_std();
            ctx.active_idle_compact.cancel_and_clear();
            if !ctx.active_recap.is_active() && ctx.app.is_return_recap_due(now) {
                ctx.app.mark_recapped_this_window();
                spawn_recap(
                    ctx.app,
                    ctx.active_recap,
                    ctx.host,
                    ctx.background_tx,
                    false,
                );
            }
            ctx.app.record_activity(now);
            ctx.app.handle_paste(text);
            Ok(LoopControl::Continue)
        }

        Event::FocusGained => {
            let now = Instant::now().into_std();
            if !ctx.active_recap.is_active() && ctx.app.is_return_recap_due(now) {
                ctx.app.mark_recapped_this_window();
                spawn_recap(
                    ctx.app,
                    ctx.active_recap,
                    ctx.host,
                    ctx.background_tx,
                    false,
                );
            }
            Ok(LoopControl::Continue)
        }

        Event::Resize(width, height) => {
            *ctx.terminal_size = (width, height);
            if matches!(ctx.app.fullscreen(), Some(FullscreenMode::PluginView(_))) {
                *ctx.plugin_view_resize_deadline =
                    Some(Instant::now() + PLUGIN_VIEW_RESIZE_DEBOUNCE);
            }
            Ok(LoopControl::Continue)
        }

        Event::FocusLost => Ok(LoopControl::Continue),
    }
}

async fn handle_key_event<B, H>(
    key: crossterm::event::KeyEvent,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    let now = Instant::now().into_std();
    let is_press = key.kind == KeyEventKind::Press;
    let recap_due = is_press && !ctx.active_recap.is_active() && ctx.app.is_return_recap_due(now);
    if is_press {
        ctx.active_idle_compact.cancel_and_clear();
    }
    let action = ctx.app.handle_key(key);
    if is_press {
        if recap_due
            && !matches!(
                action,
                Some(
                    AppAction::Quit
                        | AppAction::Submit { .. }
                        | AppAction::RequestRecap { .. }
                        | AppAction::Clear
                        | AppAction::ArchiveSession
                        | AppAction::SwitchSession(_)
                        | AppAction::Fork { .. }
                        | AppAction::ForkSession { .. }
                        | AppAction::Rewind { .. }
                )
            )
        {
            ctx.app.mark_recapped_this_window();
            spawn_recap(
                ctx.app,
                ctx.active_recap,
                ctx.host,
                ctx.background_tx,
                false,
            );
        }
        ctx.app.record_activity(now);
    }
    let Some(action) = action else {
        return Ok(LoopControl::Continue);
    };
    handle_app_action(action, ctx).await
}

async fn next_agent_event(stream: &mut Option<AgentEventStream>) -> Option<AgentEvent> {
    match stream {
        Some(inner) => inner.next().await,
        None => None,
    }
}

/// Returns `true` if any drained event requires an immediate redraw.
fn drain_agent_events<B: Backend, H: RunnerHost<B>>(
    first: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
    background_tx: &mpsc::UnboundedSender<BackgroundEvent>,
) -> bool {
    let mut compacted = matches!(first, Some(AgentEvent::Compacted { .. }));
    let mut diff_mutated = is_diff_mutating_event(first.as_ref());
    let (mut immediate, mut pending_mail) =
        handle_agent_event(first, app, turn_persistence, active_turn, host);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        if !pending_mail.is_empty() {
            break;
        }
        let Some(stream) = active_turn.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if matches!(next, Some(AgentEvent::Compacted { .. })) {
            compacted = true;
        }
        if is_diff_mutating_event(next.as_ref()) {
            diff_mutated = true;
        }
        let (next_immediate, next_mail) =
            handle_agent_event(next, app, turn_persistence, active_turn, host);
        if next_immediate {
            immediate = true;
        }
        if !next_mail.is_empty() {
            pending_mail = next_mail;
            break;
        }
    }
    if compacted {
        host.on_auto_compacted(app);
    }
    if diff_mutated
        && app.is_diff_pane_open()
        && let AppAction::RefreshDiff {
            scope,
            generation,
            manual,
        } = app.request_diff_refresh(false)
    {
        spawn_diff_refresh(app, scope, generation, manual, background_tx);
    }
    if !pending_mail.is_empty() {
        start_mailbox_turn(app, &pending_mail, active_turn, host);
        immediate = true;
    }
    immediate
}

fn is_diff_mutating_event(event: Option<&AgentEvent>) -> bool {
    matches!(
        event,
        Some(AgentEvent::ToolResult { name, .. })
            if matches!(name.as_str(), "write" | "edit" | "bash")
    )
}

fn drain_btw_events(first: Option<AgentEvent>, app: &mut App, active_btw: &mut ActiveBtw) -> bool {
    let mut immediate = handle_btw_event(first, app, active_btw);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(stream) = active_btw.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if handle_btw_event(next, app, active_btw) {
            immediate = true;
        }
    }
    immediate
}

fn handle_btw_event(
    maybe_event: Option<AgentEvent>,
    app: &mut App,
    active_btw: &mut ActiveBtw,
) -> bool {
    if !app.has_side_question_overlay() {
        active_btw.cancel_and_clear();
        return false;
    }
    match maybe_event {
        None | Some(AgentEvent::Done { .. }) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(None);
            true
        }

        Some(AgentEvent::TextDelta(text)) => {
            app.append_side_question_delta(&text);
            false
        }

        Some(AgentEvent::PromptRejected { reason }) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(Some(&format!("Blocked by hook: {reason}")));
            true
        }

        Some(AgentEvent::Error(err)) => {
            active_btw.stream = None;
            active_btw.cancel = None;
            app.finish_side_question(Some(&err));
            true
        }

        Some(_) => false,
    }
}

fn drain_side_events<B: Backend, H: RunnerHost<B>>(
    first: Option<AgentEvent>,
    app: &mut App,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) -> bool {
    let mut immediate = handle_side_event(first, app, active_side, host);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(stream) = active_side.stream.as_mut() else {
            break;
        };
        let Some(next) = stream.next().now_or_never() else {
            break;
        };
        if handle_side_event(next, app, active_side, host) {
            immediate = true;
        }
    }
    immediate
}

fn handle_side_event<B: Backend, H: RunnerHost<B>>(
    maybe_event: Option<AgentEvent>,
    app: &mut App,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) -> bool {
    if app.side_chat().is_none() {
        active_side.cancel_and_clear();
        return false;
    }
    let Some(event) = maybe_event else {
        active_side.stream = None;
        active_side.cancel = None;
        active_side.session_id = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
        if app.side_chat().is_some_and(|side| side.streaming) {
            app.apply_side_chat_event(AgentEvent::Error(
                "side chat stream ended unexpectedly".into(),
            ));
        }
        return true;
    };

    if matches!(event, AgentEvent::Compacted { .. }) {
        active_side.compacted = true;
    }
    let is_done = matches!(event, AgentEvent::Done { .. });
    let is_error = matches!(
        event,
        AgentEvent::Error(_) | AgentEvent::PromptRejected { .. }
    );
    let immediate = is_done || is_error || matches!(event, AgentEvent::SteeringRejected { .. });
    app.apply_side_chat_event(event);

    if is_done {
        let session_id = active_side.session_id.take();
        let prefix_len = active_side.prefix_len;
        let compacted = active_side.compacted;
        active_side.stream = None;
        active_side.cancel = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
        if let Some(side) = app.side_chat()
            && let Err(err) = host.persist_side_messages(
                session_id.as_deref(),
                &side.messages,
                prefix_len,
                compacted,
            )
        {
            app.push_side_system_message(format!("failed to persist side chat: {err}"));
        }
    } else if is_error {
        active_side.stream = None;
        active_side.cancel = None;
        active_side.session_id = None;
        active_side.prefix_len = 0;
        active_side.compacted = false;
    }

    immediate
}

fn idle_compaction_deadline<B: Backend, H: RunnerHost<B>>(
    app: &App,
    state: &LoopState,
    host: &H,
) -> Option<Instant> {
    if state.active_turn.stream.is_some()
        || state.active_manual_compact.is_active()
        || state.active_idle_compact.is_active()
    {
        return None;
    }
    let (timeout, keep_recent_tokens) = host.idle_compaction_config()?;
    let deadline_std = app.idle_compaction_deadline(timeout, keep_recent_tokens)?;
    Some(Instant::from_std(deadline_std))
}

fn drain_unbounded_events<T>(
    first: Option<T>,
    rx: &mut Option<mpsc::UnboundedReceiver<T>>,
    is_immediate: impl Fn(&T) -> bool,
    mut apply: impl FnMut(T),
) -> Option<bool> {
    let Some(first) = first else {
        *rx = None;
        return None;
    };
    let mut immediate = is_immediate(&first);
    apply(first);
    for _ in 0..MAX_DRAIN_AGENT_EVENTS {
        let Some(inner) = rx.as_mut() else {
            break;
        };
        match inner.try_recv() {
            Ok(next) => {
                immediate |= is_immediate(&next);
                apply(next);
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                *rx = None;
                break;
            }
        }
    }
    Some(immediate)
}

const fn is_immediate_plugin_task_event(event: &PluginTaskEvent) -> bool {
    matches!(
        event,
        PluginTaskEvent::Started { .. } | PluginTaskEvent::Finished { .. }
    )
}

const fn is_immediate_team_event(event: &TeamEvent) -> bool {
    matches!(
        event,
        TeamEvent::Spawned(_) | TeamEvent::StateChanged { .. }
    )
}

fn sync_spinner_interval(active: bool, spinner_tick: &mut Option<tokio::time::Interval>) {
    if active && spinner_tick.is_none() {
        let mut interval = tokio::time::interval_at(
            Instant::now() + SPINNER_TICK_INTERVAL,
            SPINNER_TICK_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        *spinner_tick = Some(interval);
    } else if !active && spinner_tick.is_some() {
        *spinner_tick = None;
    }
}

fn schedule_agent_redraw(
    immediate: bool,
    redraw: &mut RedrawState,
    redraw_timer: Pin<&mut tokio::time::Sleep>,
) {
    if immediate {
        redraw.needs_redraw = true;
        return;
    }
    match redraw.last_draw {
        Some(prev) if prev.elapsed() < FRAME_INTERVAL => {
            if !redraw.redraw_pending {
                redraw_timer.reset(prev + FRAME_INTERVAL);
                redraw.redraw_pending = true;
            }
        }
        _ => {
            redraw.needs_redraw = true;
        }
    }
}

async fn next_spinner_tick(interval: &mut Option<tokio::time::Interval>) {
    if let Some(inner) = interval {
        _ = inner.tick().await;
    }
}

async fn wait_for_mailbox_notify(notify: Option<&Notify>) {
    if let Some(inner) = notify {
        inner.notified().await;
    }
}

fn prune_injected_peer_mail(app: &App, active_turn: &mut ActiveTurn) {
    let injected = std::mem::take(&mut active_turn.peer_steering_injected);
    if injected > 0
        && let Some(mailbox) = app.mailbox()
    {
        mailbox.prune_inbox_prefix(ROOT_PEER_ID, injected);
    }
}

fn finish_turn(app: &mut App, active_turn: &mut ActiveTurn) {
    prune_injected_peer_mail(app, active_turn);
    active_turn.stream = None;
    active_turn.steering = None;
    active_turn.cancel = None;
    active_turn.clear_turn_metrics();
    app.restore_pending_steering();
    app.record_activity(Instant::now().into_std());
}

fn handle_agent_event<B: Backend, H: RunnerHost<B>>(
    maybe_agent: Option<AgentEvent>,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) -> (bool, Vec<PeerMessage>) {
    let Some(event) = maybe_agent else {
        finish_turn(app, active_turn);
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
        if app.is_busy() {
            app.apply_agent_event(AgentEvent::Error("agent stream ended unexpectedly".into()));
        }
        return (true, Vec::new());
    };
    let immediate = matches!(
        event,
        AgentEvent::SteeringInjected { .. }
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::PromptRejected { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_)
            | AgentEvent::Done { .. }
            | AgentEvent::Error(_)
    );
    let mut pending_mail = Vec::new();
    let mut done_compacted = None;
    let mut reconcile_after_incomplete = false;
    match &event {
        AgentEvent::ToolCallStart { id, .. } => {
            active_turn.active_tool_calls.insert(id.clone());
        }

        AgentEvent::ToolResult { call_id, .. } => {
            active_turn.active_tool_calls.remove(call_id);
            if active_turn.active_tool_calls.is_empty() {
                active_turn.reset_model_turn();
            }
        }

        AgentEvent::TurnUsage(usage) => {
            let duration_ms = elapsed_model_turn_ms(active_turn.model_turn_started_at, app);
            app.record_turn_throughput(usage.output_tokens, duration_ms);
        }

        AgentEvent::SteeringInjected { origin, .. } => {
            if *origin == SteeringOrigin::PeerMail {
                active_turn.peer_steering_injected += 1;
            }
            active_turn.reset_model_turn();
        }

        AgentEvent::Compacted { messages, .. } => {
            active_turn.compacted = true;
            if !messages.is_empty() {
                turn_persistence.reset(messages.len());
            }
        }

        AgentEvent::TextDelta(_)
        | AgentEvent::ThinkingDelta(_)
        | AgentEvent::SteeringRejected { .. }
        | AgentEvent::Compacting { .. }
        | AgentEvent::CompactionFailed { .. }
        | AgentEvent::CompactionWarning(_)
        | AgentEvent::SessionModeChanged(_) => {}

        AgentEvent::Done { .. } => {
            done_compacted = Some(active_turn.compacted);
            finish_turn(app, active_turn);
            if let Some(mailbox) = app.mailbox() {
                pending_mail = mailbox.drain_inbox(ROOT_PEER_ID);
            }
        }

        AgentEvent::PromptRejected { .. } | AgentEvent::Error(_) => {
            reconcile_after_incomplete = true;
            finish_turn(app, active_turn);
        }
    }
    app.apply_agent_event(event);
    if reconcile_after_incomplete {
        reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
    }
    if let Some(compacted) = done_compacted {
        let persist_compacted = turn_persistence.unsaved_compacted().unwrap_or(false) || compacted;
        match host.persist_turn_messages(
            app.messages(),
            turn_persistence.prefix_len(),
            persist_compacted,
        ) {
            Ok(()) => {
                turn_persistence.reset(app.messages().len());
            }
            Err(err) => {
                turn_persistence.mark_unsaved(compacted);
                app.push_system_message(format!("failed to persist session: {err}"));
            }
        }
    }
    (immediate, pending_mail)
}

fn reconcile_persisted_history_after_incomplete_turn(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
) {
    let (Some(store), Some(session_id)) = (
        app.session_store().cloned(),
        app.session_id().map(str::to_owned),
    ) else {
        return;
    };
    match with_session_store(&store, |s| s.load_hydrated_active_messages(&session_id)) {
        Ok(persisted) if persisted.len() > turn_persistence.prefix_len() => {
            turn_persistence.reset(persisted.len());
            app.replace_messages(persisted);
        }
        Ok(_) => {}
        Err(err) => {
            app.push_system_message(format!("failed to reload session history: {err}"));
        }
    }
}

fn elapsed_model_turn_ms(model_turn_started_at: Option<Instant>, app: &App) -> Option<i64> {
    if let Some(started) = model_turn_started_at {
        return Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX));
    }
    app.turn_started_at()
        .map(|started| i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX))
}

fn sync_agent_context_metadata(agent: &Agent, app: &mut App) {
    let meta = compute_agent_context_metadata(agent);
    app.set_context_metadata(
        meta.prompt_breakdown.total_tokens,
        meta.tool_schema_tokens,
        meta.tool_count,
    );
    app.set_prompt_breakdown(meta.prompt_breakdown);
    app.set_auto_compact_threshold_pct(meta.auto_compact_threshold_pct);
    app.set_compaction_threshold_tokens(meta.compaction_threshold_tokens);
    let mut policy = app.mode_policy().clone();
    policy.hooks = summarize_hook_runner(agent.hooks());
    app.set_mode_policy(policy);
    app.set_permission_classifier(agent.hooks().has_permission_classifier());
}

fn summarize_hook_runner(hooks: &HookRunner) -> Vec<String> {
    let mut entries = Vec::new();
    for hook in hooks.command_hooks() {
        let matchers = if hook.matchers.is_empty() {
            "*".to_owned()
        } else {
            hook.matchers.join(", ")
        };
        entries.push(format!("{:?} [{matchers}]", hook.event));
    }
    for plugin in hooks.plugin_clients() {
        let manifest = plugin.manifest();
        for sub in &manifest.hooks {
            let matchers = if sub.matchers.is_empty() {
                "*".to_owned()
            } else {
                sub.matchers.join(", ")
            };
            entries.push(format!("{}: {:?} [{matchers}]", manifest.name, sub.event));
        }
    }
    entries
}

async fn next_from_rx<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}

fn handle_plugin_hint_event(
    maybe_hint: Option<(String, PluginHint)>,
    app: &mut App,
    plugin_hint_rx: &mut Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
) {
    match maybe_hint {
        Some((plugin_name, hint)) => {
            if let Err(reason) = app.push_plugin_hint(&plugin_name, &hint) {
                tracing::warn!(
                    plugin = %plugin_name,
                    hint_id = %hint.id,
                    reason,
                    "ignoring dynamic plugin hint"
                );
            } else {
                app.evaluate_hints();
            }
        }

        None => {
            *plugin_hint_rx = None;
        }
    }
}

#[cfg(test)]
mod tests;
