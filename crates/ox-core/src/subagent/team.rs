//! Unified background subagent and persistent teammate orchestration built on [`AgentSpawner`]
//! and [`AgentMailbox`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use futures_util::StreamExt as _;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    AgentSpawner, SpawnContext, SpawnError, SpawnLifecycle, SpawnPersistence, SpawnRun, SpawnSpec,
};
use crate::agent::{AgentEvent, RunOptions, steering_channel};
use crate::mailbox::{
    AgentMailbox, BROADCAST_RECIPIENT, LIST_PEERS_TOOL_NAME, ListPeersTool, PeerMessage,
    ROOT_PEER_ID, SEND_MESSAGE_TOOL_NAME, SESSION_PEER_PREFIX, SendMessageTool,
};
use crate::message::Message;

/// Lifecycle state of an agent managed by a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeammateState {
    /// Actively executing a model turn or tool batch.
    Running,
    /// Idle between turns, waiting for a peer message or team shutdown.
    Waiting,
    /// Finished cleanly after completing its task or on team shutdown.
    Completed,
    /// Cancelled before completion via per-agent cancellation or interrupted one-shot shutdown.
    Cancelled,
    /// Terminated due to an unrecoverable runtime or session error.
    Failed(String),
}

/// Point-in-time status snapshot for an agent in a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeammateSnapshot {
    /// Unique agent identifier registered in the shared [`AgentMailbox`].
    pub name: String,
    /// Short human-readable task description for status surfaces.
    pub description: String,
    /// Optional named profile used to spawn the agent.
    pub profile: Option<String>,
    /// Resolved human-friendly model display name (falling back to wire model identifier).
    pub model: String,
    /// Whether the teammate exits after one task or stays alive for follow-up messages.
    pub lifecycle: SpawnLifecycle,
    /// Current lifecycle state of the agent.
    pub state: TeammateState,
    /// Cumulative number of model turns executed across all wake-ups.
    pub turns: usize,
    /// Persisted session identifier when backed by a [`SessionStore`].
    ///
    /// [`SessionStore`]: crate::session::SessionStore
    pub session_id: Option<String>,
}

/// Live lifecycle and execution events emitted by a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamEvent {
    /// A new background subagent or teammate was spawned.
    Spawned(TeammateSnapshot),
    /// An agent's lifecycle state, turn count, or session identifier changed.
    StateChanged {
        /// Agent name.
        name: String,
        /// Updated lifecycle state.
        state: TeammateState,
        /// Cumulative model turns completed so far.
        turns: usize,
        /// Persisted session identifier, if any.
        session_id: Option<String>,
    },
    /// An incremental [`AgentEvent`] emitted by a running agent.
    AgentEvent {
        /// Agent name.
        name: String,
        /// Underlying agent event.
        event: AgentEvent,
    },
}

/// Options controlling how [`TeamHandle::spawn_agent`] registers and runs an agent.
#[derive(Default)]
pub struct TeamSpawnOptions {
    /// Explicit unique agent name. When `None`, a unique name (`<profile>-<N>` or `agent-<N>`)
    /// is generated automatically.
    pub name: Option<String>,
    /// Short task description surfaced in status snapshots and UI previews.
    pub description: Option<String>,
    /// Optional mailbox peer notified when a [`SpawnLifecycle::OneShot`] agent finishes.
    pub notify_peer: Option<String>,
    /// Optional [`AgentSpawner`] override used instead of the team's default spawner (for
    /// example, a depth-incremented, tool-filtered child spawner).
    pub spawner_override: Option<AgentSpawner>,
}

struct AgentEntry {
    snapshot: TeammateSnapshot,
    cancel: CancellationToken,
    cancelled_individually: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl AgentEntry {
    fn is_active(&self) -> bool {
        matches!(
            self.snapshot.state,
            TeammateState::Running | TeammateState::Waiting
        )
    }
}

/// Coordinator managing background one-shot subagents and persistent peer teammates communicating
/// through a shared [`AgentMailbox`].
pub struct TeamHandle {
    mailbox: Arc<AgentMailbox>,
    spawner: Arc<RwLock<AgentSpawner>>,
    cancel: CancellationToken,
    agents: Arc<Mutex<BTreeMap<String, AgentEntry>>>,
    retired_tasks: Mutex<Vec<JoinHandle<()>>>,
    event_tx: Option<mpsc::UnboundedSender<TeamEvent>>,
    next_agent_id: AtomicU64,
}

impl Drop for TeamHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TeamHandle {
    /// Creates a new [`TeamHandle`] backed by `spawner` and an existing shared [`AgentMailbox`].
    #[must_use]
    pub fn with_mailbox(spawner: AgentSpawner, mailbox: Arc<AgentMailbox>) -> Self {
        Self {
            mailbox,
            spawner: Arc::new(RwLock::new(spawner)),
            cancel: CancellationToken::new(),
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            retired_tasks: Mutex::new(Vec::new()),
            event_tx: None,
            next_agent_id: AtomicU64::new(1),
        }
    }

    /// Creates a new [`TeamHandle`] backed by `spawner` and a fresh shared [`AgentMailbox`].
    #[must_use]
    pub fn new(spawner: AgentSpawner) -> Self {
        Self::with_mailbox(spawner, Arc::new(AgentMailbox::new()))
    }

    /// Attaches an unbounded channel receiving live [`TeamEvent`] updates for spawned agents.
    #[must_use]
    pub fn with_event_sender(mut self, tx: mpsc::UnboundedSender<TeamEvent>) -> Self {
        self.event_tx = Some(tx);
        self
    }

    /// Replaces the default [`AgentSpawner`] for future spawns.
    pub fn set_spawner(&self, spawner: AgentSpawner) {
        *crate::write_unpoisoned(&self.spawner) = spawner;
    }

    /// Returns the shared [`AgentMailbox`] connecting all agents in this team.
    #[must_use]
    pub fn mailbox(&self) -> &Arc<AgentMailbox> {
        &self.mailbox
    }

    /// Spawns a background one-shot subagent or persistent teammate according to `options` and
    /// `spec.lifecycle`, returning its assigned unique name.
    pub fn spawn_agent(
        &self,
        options: TeamSpawnOptions,
        mut spec: SpawnSpec,
    ) -> Result<String, SpawnError> {
        let lifecycle = spec.lifecycle;
        let agent_cancel = self.cancel.child_token();
        let cancelled_individually = Arc::new(AtomicBool::new(false));

        let (name, previous_entry) = self.reserve_agent_slot(
            options.name,
            options.description.as_deref(),
            &spec,
            agent_cancel.clone(),
            Arc::clone(&cancelled_individually),
        )?;

        spec.agent_id = Some(match lifecycle {
            SpawnLifecycle::OneShot => format!("subagent:{name}"),
            SpawnLifecycle::Persistent => format!("teammate:{name}"),
        });
        if lifecycle == SpawnLifecycle::Persistent {
            ensure_mailbox_tools_allowed(&mut spec.allowed_tools);
        }

        let base_spawner = options
            .spawner_override
            .unwrap_or_else(|| crate::read_unpoisoned(&self.spawner).clone());
        let agent_spawner = match lifecycle {
            SpawnLifecycle::OneShot => {
                rebind_send_message_spawner(&base_spawner, &self.mailbox, &name)
            }
            SpawnLifecycle::Persistent => {
                build_teammate_spawner(&base_spawner, &self.mailbox, &name)
            }
        };
        let initial_prefix_len = match &spec.context {
            SpawnContext::Fresh => 0,
            SpawnContext::Fork(history) => history.len(),
        };

        let (steering_tx, steering_rx) = steering_channel();
        let notify = self.mailbox.register(name.clone(), steering_tx);

        let initial_spec = spec.clone();
        spec.prompt.clear();
        spec.context = SpawnContext::Fresh;

        let run_options = RunOptions::default()
            .with_steering(steering_rx)
            .with_cancel(agent_cancel.clone());
        let initial_run = match agent_spawner.spawn_stream(initial_spec, run_options) {
            Ok(run) => run,
            Err(err) => {
                self.mailbox.unregister(&name);
                let mut agents = crate::lock_unpoisoned(&self.agents);
                if let Some(prev) = previous_entry {
                    agents.insert(name, prev);
                } else {
                    agents.remove(&name);
                }
                return Err(err);
            }
        };

        let context = AgentTaskContext {
            name: name.clone(),
            base_spec: spec,
            spawner: agent_spawner,
            mailbox: Arc::clone(&self.mailbox),
            cancel: agent_cancel,
            cancelled_individually,
            agents: Arc::clone(&self.agents),
            notify,
            event_tx: self.event_tx.clone(),
            notify_peer: options.notify_peer,
        };

        // Re-check cancellation while holding `agents` so a concurrent `shutdown_all` cannot miss
        // the newly spawned task handle.
        {
            let mut agents = crate::lock_unpoisoned(&self.agents);
            if self.cancel.is_cancelled() {
                self.mailbox.unregister(&name);
                if let Some(prev) = previous_entry {
                    agents.insert(name, prev);
                } else {
                    agents.remove(&name);
                }
                return Err(SpawnError::AgentError("team is shutting down".to_owned()));
            }

            if let Some(entry) = agents.get_mut(&name) {
                entry
                    .snapshot
                    .session_id
                    .clone_from(&initial_run.session_id);
                entry.snapshot.model.clone_from(&initial_run.model);
                emit_event(
                    self.event_tx.as_ref(),
                    TeamEvent::Spawned(entry.snapshot.clone()),
                );
                let handle = tokio::spawn(run_agent_loop(context, initial_run, initial_prefix_len));
                entry.task = Some(handle);
            } else {
                let handle = tokio::spawn(run_agent_loop(context, initial_run, initial_prefix_len));
                crate::lock_unpoisoned(&self.retired_tasks).push(handle);
            }
        }

        if let Some(prev) = previous_entry
            && let Some(old_task) = prev.task
        {
            crate::lock_unpoisoned(&self.retired_tasks).push(old_task);
        }

        Ok(name)
    }

    fn reserve_agent_slot(
        &self,
        explicit_name: Option<String>,
        description: Option<&str>,
        spec: &SpawnSpec,
        cancel: CancellationToken,
        cancelled_individually: Arc<AtomicBool>,
    ) -> Result<(String, Option<AgentEntry>), SpawnError> {
        let description = description
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map_or_else(|| super::derive_spawn_title(&spec.prompt), str::to_owned);
        let profile = spec.profile.clone();

        // Reserve the slot up front to prevent duplicate concurrent spawns.
        let mut agents = crate::lock_unpoisoned(&self.agents);
        if self.cancel.is_cancelled() {
            return Err(SpawnError::AgentError("team is shutting down".to_owned()));
        }
        let name = if let Some(raw_name) = explicit_name {
            let trimmed = raw_name.trim();
            if trimmed.is_empty()
                || trimmed == ROOT_PEER_ID
                || trimmed == BROADCAST_RECIPIENT
                || trimmed.starts_with(SESSION_PEER_PREFIX)
            {
                return Err(SpawnError::InvalidTeammateName(raw_name));
            }
            let name = trimmed.to_owned();
            if agents.get(&name).is_some_and(AgentEntry::is_active) {
                return Err(SpawnError::DuplicateTeammate(name));
            }
            name
        } else {
            let prefix = profile
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty() && !p.starts_with(SESSION_PEER_PREFIX))
                .unwrap_or("agent");
            loop {
                let id = self.next_agent_id.fetch_add(1, Ordering::Relaxed);
                let candidate = format!("{prefix}-{id}");
                if !agents.contains_key(&candidate) {
                    break candidate;
                }
            }
        };

        let snapshot = TeammateSnapshot {
            name: name.clone(),
            description,
            profile,
            model: String::new(),
            lifecycle: spec.lifecycle,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        };
        let prev = agents.insert(
            name.clone(),
            AgentEntry {
                snapshot,
                cancel,
                cancelled_individually,
                task: None,
            },
        );
        Ok((name, prev))
    }

    /// Cancels a single active agent by `name`. Returns `true` if the agent existed and was
    /// transitioned to cancelling, or `false` if unknown or already finished.
    pub fn cancel_agent(&self, name: &str) -> bool {
        let agents = crate::lock_unpoisoned(&self.agents);
        let Some(entry) = agents.get(name) else {
            return false;
        };
        if !entry.is_active() || entry.cancel.is_cancelled() {
            return false;
        }
        entry.cancelled_individually.store(true, Ordering::Release);
        entry.cancel.cancel();
        true
    }

    /// Returns `true` if at least one [`SpawnLifecycle::OneShot`] agent is still active.
    #[must_use]
    pub fn has_active_oneshot(&self) -> bool {
        crate::lock_unpoisoned(&self.agents)
            .values()
            .any(|entry| entry.snapshot.lifecycle == SpawnLifecycle::OneShot && entry.is_active())
    }

    /// Returns a point-in-time snapshot of all agents in deterministic name order.
    #[must_use]
    pub fn snapshots(&self) -> Vec<TeammateSnapshot> {
        crate::lock_unpoisoned(&self.agents)
            .values()
            .map(|entry| entry.snapshot.clone())
            .collect()
    }

    /// Cancels all agents, awaits clean task completion, and returns their final snapshots.
    pub async fn shutdown_all(&self) -> Vec<TeammateSnapshot> {
        self.cancel.cancel();
        let mut handles = std::mem::take(&mut *crate::lock_unpoisoned(&self.retired_tasks));
        {
            let mut agents = crate::lock_unpoisoned(&self.agents);
            for entry in agents.values_mut() {
                if let Some(handle) = entry.task.take() {
                    handles.push(handle);
                }
            }
        }
        for handle in handles {
            _ = handle.await;
        }
        self.snapshots()
    }

    /// Cancels all agents, awaits clean task completion, and returns their final snapshots.
    pub async fn shutdown(self) -> Vec<TeammateSnapshot> {
        self.shutdown_all().await
    }
}

struct AgentTaskContext {
    name: String,
    base_spec: SpawnSpec,
    spawner: AgentSpawner,
    mailbox: Arc<AgentMailbox>,
    cancel: CancellationToken,
    cancelled_individually: Arc<AtomicBool>,
    agents: Arc<Mutex<BTreeMap<String, AgentEntry>>>,
    notify: Arc<Notify>,
    event_tx: Option<mpsc::UnboundedSender<TeamEvent>>,
    notify_peer: Option<String>,
}

struct TeammateTeardownGuard<'a> {
    ctx: &'a AgentTaskContext,
    armed: bool,
}

impl<'a> TeammateTeardownGuard<'a> {
    fn new(ctx: &'a AgentTaskContext) -> Self {
        Self { ctx, armed: true }
    }

    fn finish(mut self, final_state: TeammateState) {
        self.armed = false;
        finish_teammate(self.ctx, final_state);
    }
}

impl Drop for TeammateTeardownGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            finish_teammate(
                self.ctx,
                TeammateState::Failed("teammate task panicked".to_owned()),
            );
        }
    }
}

enum TurnOutcome {
    Done {
        turns: usize,
        messages: Vec<Message>,
        compacted: bool,
        fallback_text: String,
    },
    Cancelled,
    Failed(String),
}

fn ensure_mailbox_tools_allowed(allowed_tools: &mut Option<Vec<String>>) {
    let Some(list) = allowed_tools.as_mut() else {
        return;
    };
    for required in [SEND_MESSAGE_TOOL_NAME, LIST_PEERS_TOOL_NAME] {
        if !list.iter().any(|name| name == required) {
            list.push(required.to_owned());
        }
    }
}

fn rebind_send_message_spawner(
    base: &AgentSpawner,
    mailbox: &Arc<AgentMailbox>,
    name: &str,
) -> AgentSpawner {
    let mut tools = (*base.tools).clone();
    tools.register_read_only_exempt(Arc::new(SendMessageTool::new(Arc::clone(mailbox), name)));

    let mut spawner = base.clone();
    spawner.tools = Arc::new(tools);
    spawner.send_message_rebound = true;
    spawner
}

fn build_teammate_spawner(
    base: &AgentSpawner,
    mailbox: &Arc<AgentMailbox>,
    name: &str,
) -> AgentSpawner {
    let mut tools = (*base.tools).clone();
    tools.register_read_only_exempt(Arc::new(SendMessageTool::new(Arc::clone(mailbox), name)));
    tools.register(Arc::new(ListPeersTool::new(Arc::clone(mailbox))));

    let mut spawner = base.clone();
    spawner.tools = Arc::new(tools);
    spawner
}

async fn run_agent_loop(ctx: AgentTaskContext, mut current_run: SpawnRun, mut prefix_len: usize) {
    let guard = TeammateTeardownGuard::new(&ctx);
    let session_id = current_run.session_id.clone();
    let mut last_assistant_message: Option<String> = None;

    let (final_state, oneshot_notification) = loop {
        let (outcome, steering_injected) =
            drive_turn_stream(current_run, &ctx.name, &ctx.cancel, ctx.event_tx.as_ref()).await;
        ctx.mailbox.prune_inbox_prefix(&ctx.name, steering_injected);

        let (messages, turn_text) = match outcome {
            TurnOutcome::Done {
                turns,
                messages,
                compacted,
                fallback_text,
            } => {
                if let Err(err) = ctx.spawner.persist_spawn_messages_with_compaction(
                    session_id.as_deref(),
                    &messages,
                    prefix_len,
                    compacted,
                ) {
                    let msg = err.to_string();
                    break (TeammateState::Failed(msg.clone()), Some(Err(msg)));
                }
                add_turns(&ctx.agents, &ctx.name, turns);
                let text = super::extract_final_assistant_text(&messages).unwrap_or(fallback_text);
                if !text.is_empty() {
                    last_assistant_message = Some(text.clone());
                }
                (messages, text)
            }
            TurnOutcome::Cancelled => break (cancelled_state(&ctx), None),
            TurnOutcome::Failed(err) => {
                break (TeammateState::Failed(err.clone()), Some(Err(err)));
            }
        };

        if ctx.base_spec.lifecycle == SpawnLifecycle::OneShot {
            break (TeammateState::Completed, Some(Ok(turn_text)));
        }

        if ctx.cancel.is_cancelled() {
            break (cancelled_state(&ctx), None);
        }

        match next_persistent_run(&ctx, messages, session_id.as_deref()).await {
            Ok(Some((run, next_prefix))) => {
                current_run = run;
                prefix_len = next_prefix;
            }
            Ok(None) => break (cancelled_state(&ctx), None),
            Err(err) => {
                let msg = err.to_string();
                break (TeammateState::Failed(msg.clone()), Some(Err(msg)));
            }
        }
    };

    finalize_agent(
        &ctx,
        guard,
        final_state,
        session_id.as_deref(),
        last_assistant_message,
        oneshot_notification,
    )
    .await;
}

async fn drive_turn_stream(
    mut run: SpawnRun,
    name: &str,
    cancel: &CancellationToken,
    event_tx: Option<&mpsc::UnboundedSender<TeamEvent>>,
) -> (TurnOutcome, usize) {
    let mut steering_injected = 0usize;
    let mut compacted = false;
    let mut fallback_text = String::new();

    while let Some(event) = run.stream.next().await {
        if let Some(tx) = event_tx {
            _ = tx.send(TeamEvent::AgentEvent {
                name: name.to_owned(),
                event: event.clone(),
            });
        }

        match event {
            AgentEvent::TextDelta(delta) => fallback_text.push_str(&delta),

            AgentEvent::SteeringInjected { .. } => steering_injected += 1,

            AgentEvent::Compacted { .. } => compacted = true,

            AgentEvent::Done {
                turns, messages, ..
            } => {
                return (
                    TurnOutcome::Done {
                        turns,
                        messages,
                        compacted,
                        fallback_text,
                    },
                    steering_injected,
                );
            }

            AgentEvent::PromptRejected { reason } => {
                let outcome = if cancel.is_cancelled() {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed(format!("Blocked by hook: {reason}"))
                };
                return (outcome, steering_injected);
            }

            AgentEvent::Error(err) => {
                let outcome = if cancel.is_cancelled() {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed(err)
                };
                return (outcome, steering_injected);
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCallStart { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::TurnUsage(_)
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_) => {}
        }
    }

    let outcome = if cancel.is_cancelled() {
        TurnOutcome::Cancelled
    } else {
        TurnOutcome::Failed(SpawnError::UnexpectedEnd.to_string())
    };
    (outcome, steering_injected)
}

fn add_turns(agents: &Mutex<BTreeMap<String, AgentEntry>>, name: &str, turns: usize) {
    if let Some(entry) = crate::lock_unpoisoned(agents).get_mut(name) {
        entry.snapshot.turns += turns;
    }
}

fn cancelled_state(ctx: &AgentTaskContext) -> TeammateState {
    if ctx.cancelled_individually.load(Ordering::Acquire)
        || ctx.base_spec.lifecycle == SpawnLifecycle::OneShot
    {
        TeammateState::Cancelled
    } else {
        TeammateState::Completed
    }
}

async fn next_persistent_run(
    ctx: &AgentTaskContext,
    messages: Vec<Message>,
    session_id: Option<&str>,
) -> Result<Option<(SpawnRun, usize)>, SpawnError> {
    let mut pending = ctx.mailbox.drain_inbox(&ctx.name);
    if pending.is_empty() {
        let Some(arrived) = wait_for_mail(ctx).await else {
            return Ok(None);
        };
        pending = arrived;
    }

    let (steering_tx, steering_rx) = steering_channel();
    ctx.mailbox.rebind_and_replay(&ctx.name, steering_tx);

    let prompt = PeerMessage::format_messages_for_agent(&pending);
    let prefix_len = messages.len();

    let mut next_spec = ctx.base_spec.clone();
    next_spec.prompt = prompt;
    next_spec.context = SpawnContext::Fork(messages);
    next_spec.lifecycle = SpawnLifecycle::Persistent;
    next_spec.persistence = session_id.map_or(SpawnPersistence::Ephemeral, |id| {
        SpawnPersistence::AttachSession(id.to_owned())
    });

    set_state(ctx, TeammateState::Running);

    let options = RunOptions::default()
        .with_steering(steering_rx)
        .with_cancel(ctx.cancel.clone());
    let run = ctx.spawner.spawn_stream(next_spec, options)?;
    Ok(Some((run, prefix_len)))
}

async fn wait_for_mail(ctx: &AgentTaskContext) -> Option<Vec<PeerMessage>> {
    set_state(ctx, TeammateState::Waiting);

    loop {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return None,
            () = ctx.notify.notified() => {
                let arrived = ctx.mailbox.drain_inbox(&ctx.name);
                if !arrived.is_empty() {
                    return Some(arrived);
                }
            }
        }
    }
}

async fn finalize_agent(
    ctx: &AgentTaskContext,
    guard: TeammateTeardownGuard<'_>,
    final_state: TeammateState,
    session_id: Option<&str>,
    last_assistant_message: Option<String>,
    oneshot_notification: Option<Result<String, String>>,
) {
    if ctx.base_spec.fire_hooks {
        let effective_trust = ctx.base_spec.trusted.or(ctx.spawner.trusted);
        let hook_session_id = session_id
            .or(ctx.base_spec.session_id.as_deref())
            .or(ctx.spawner.session_id.as_deref());
        ctx.spawner
            .run_subagent_stop_hook(
                &ctx.base_spec.cwd,
                effective_trust,
                hook_session_id,
                last_assistant_message,
            )
            .await;
    }
    if ctx.base_spec.lifecycle == SpawnLifecycle::OneShot
        && let Some(peer) = &ctx.notify_peer
        && let Some(outcome) = oneshot_notification
    {
        let name = &ctx.name;
        let body = match outcome {
            Ok(text) if !text.is_empty() => {
                format!("Background subagent `{name}` completed:\n\n{text}")
            }
            Ok(_) => format!("Background subagent `{name}` completed with no text output."),
            Err(err) => format!("Background subagent `{name}` failed: {err}"),
        };
        _ = ctx.mailbox.send(name, peer, body);
    }
    guard.finish(final_state);
}

fn finish_teammate(ctx: &AgentTaskContext, final_state: TeammateState) {
    ctx.mailbox.unregister(&ctx.name);
    set_state(ctx, final_state);
}

fn set_state(ctx: &AgentTaskContext, state: TeammateState) {
    let mut agents = crate::lock_unpoisoned(&ctx.agents);
    if let Some(entry) = agents.get_mut(&ctx.name) {
        entry.snapshot.state = state;
        emit_event(
            ctx.event_tx.as_ref(),
            TeamEvent::StateChanged {
                name: ctx.name.clone(),
                state: entry.snapshot.state.clone(),
                turns: entry.snapshot.turns,
                session_id: entry.snapshot.session_id.clone(),
            },
        );
    }
}

fn emit_event(tx: Option<&mpsc::UnboundedSender<TeamEvent>>, event: TeamEvent) {
    if let Some(tx) = tx {
        _ = tx.send(event);
    }
}

#[cfg(test)]
pub(super) mod tests;
