//! Unified background subagent and persistent teammate orchestration built on [`AgentSpawner`]
//! and [`AgentMailbox`].

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use futures_util::StreamExt as _;
use ox_protocol::display::sanitize_single_line_checked;
use ox_sys::sync::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};
#[cfg(test)]
use tokio::sync::watch;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::progress::SubagentProgressTracker;
use super::{
    AgentSpawner, SpawnError, SpawnLifecycle, SpawnPersistence, SpawnResult, SpawnRun,
    SpawnSessionGuard, SpawnSpec, SpawnStreamOutcome, drive_spawn_stream,
};
use crate::agent::{
    Agent, AgentEvent, AgentStopReason, RunOptions, SessionBinder, SteeringOrigin,
    acquire_agent_lease, steering_channel,
};
use crate::client::{ReasoningEffort, Usage};
use crate::mailbox::{
    AgentMailbox, BROADCAST_RECIPIENT, LIST_PEERS_TOOL_NAME, ListPeersTool, PeerMessage,
    ROOT_PEER_ID, SEND_MESSAGE_TOOL_NAME, SESSION_PEER_PREFIX, SendMessageTool,
};
use crate::message::{
    BackgroundNotification, Message, SubagentNotification, SubagentNotificationStatus,
};
use crate::session::{SessionLease, SessionStore};
use crate::tools::ToolProgressSink;

const MAX_PROMOTION_EVENT_BUFFER: usize = 128;
const MAX_NOTIFICATION_SUMMARY_CHARS: usize = 120;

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
    /// Optional reasoning effort configured for the agent.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Context window size in tokens when known.
    pub context_window: Option<u64>,
    /// Cumulative token usage across completed turns.
    pub usage: Usage,
    /// Whether the teammate exits after one task or stays alive for follow-up messages.
    pub lifecycle: SpawnLifecycle,
    /// Current lifecycle state of the agent.
    pub state: TeammateState,
    /// Cumulative number of model turns executed across all wake-ups.
    pub turns: usize,
    /// Persisted session identifier when backed by a [`SessionStore`].
    pub session_id: Option<String>,
}

/// Live lifecycle and execution events emitted by a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamEvent {
    /// A new background subagent or teammate was spawned.
    Spawned(TeammateSnapshot),
    /// An agent's lifecycle state, model, turn count, or session identifier changed.
    StateChanged {
        /// Agent name.
        name: String,
        /// Current resolved model display name.
        model: String,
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
    /// Estimated cost delta in microdollars billed by a completed subagent model turn.
    TurnCost {
        /// Agent name.
        name: String,
        /// Estimated turn cost in microdollars.
        cost_micros: i64,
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

/// Outcome of attempting to promote a foreground subagent to the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteOutcome {
    /// Subagent was promoted to background execution and registered on the team.
    Promoted {
        /// Assigned unique agent name.
        name: String,
        /// Lazily created child session identifier, if a session store is attached.
        session_id: Option<String>,
    },
    /// Subagent already finished before promotion could take effect. Await
    /// [`ForegroundSubagentHandle::wait`] for the real result.
    AlreadyFinished,
}

/// Handle to a foreground one-shot subagent managed by a [`TeamHandle`] that can either be awaited
/// to completion or promoted to background execution.
pub struct ForegroundSubagentHandle {
    name: String,
    model: String,
    wire_model: String,
    cancel: CancellationToken,
    agents: Arc<AgentRegistry>,
    event_tx: Option<mpsc::UnboundedSender<TeamEvent>>,
    spawner: AgentSpawner,
    session_binder: Option<SessionBinder>,
    bridge: Arc<Mutex<ForegroundBridge>>,
    result_rx: Option<oneshot::Receiver<Result<SpawnResult, SpawnError>>>,
    promoted: bool,
}

impl ForegroundSubagentHandle {
    /// Returns the assigned unique name of this subagent.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the resolved display model name for this subagent.
    #[must_use]
    pub(super) fn model(&self) -> &str {
        &self.model
    }

    /// Signals cancellation to the running foreground subagent.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Awaits foreground completion and returns the subagent's final [`SpawnResult`].
    ///
    /// Cancel-safe: keeps the receiver armed until completion so a `tokio::select!` caller that
    /// branches on detach and sees [`PromoteOutcome::AlreadyFinished`] can call `wait` again.
    pub async fn wait(&mut self) -> Result<SpawnResult, SpawnError> {
        let Some(rx) = self.result_rx.as_mut() else {
            return Err(SpawnError::UnexpectedEnd);
        };
        let result = rx.await.unwrap_or(Err(SpawnError::UnexpectedEnd));
        self.result_rx = None;
        result
    }

    /// Promotes this running foreground subagent to background execution.
    ///
    /// Lazily creates a child session before committing the foreground-to-background transition.
    /// If the subagent finishes before promotion commits, cleans up any created session and returns
    /// [`PromoteOutcome::AlreadyFinished`] so the caller can await [`Self::wait`] without racing.
    pub async fn promote_to_background(&mut self, notify_peer: Option<String>) -> PromoteOutcome {
        let pending_session = match self.prepare_promotion_session() {
            Ok(pending) => pending,
            Err(outcome) => return outcome,
        };

        let mut session_guard = SpawnSessionGuard::new(self.spawner.session_store.clone());
        let session_id = match pending_session {
            Some((persistence, prompt, cwd)) => match self
                .spawner
                .resolve_session_id_guarded(
                    &persistence,
                    &prompt,
                    &self.wire_model,
                    &cwd,
                    Some(&session_guard),
                )
                .await
            {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!(
                        agent = %self.name,
                        error = %err,
                        "failed to lazily create child session for promoted subagent"
                    );
                    None
                }
            },
            None => None,
        };

        let session_lease = match (self.spawner.session_store.as_ref(), session_id.as_deref()) {
            (Some(store), Some(sid)) => acquire_agent_lease(store, sid).await,
            _ => None,
        };

        match self.commit_bridge_promotion(session_id.as_deref(), session_lease, notify_peer) {
            PromoteStep::AlreadyFinished => {
                session_guard.cleanup_now().await;
                return PromoteOutcome::AlreadyFinished;
            }
            PromoteStep::AlreadyPromoted(existing) => {
                session_guard.cleanup_now().await;
                return PromoteOutcome::Promoted {
                    name: self.name.clone(),
                    session_id: existing,
                };
            }
            PromoteStep::Promoted => {
                session_guard.disarm();
            }
        }

        self.promoted = true;
        PromoteOutcome::Promoted {
            name: self.name.clone(),
            session_id,
        }
    }

    fn prepare_promotion_session(
        &self,
    ) -> Result<Option<(SpawnPersistence, String, PathBuf)>, PromoteOutcome> {
        let bridge = lock_unpoisoned(&self.bridge);
        if bridge.finished {
            return Err(PromoteOutcome::AlreadyFinished);
        }
        let BridgeMode::Foreground {
            parent_session_id,
            title,
            cwd,
            prompt,
            ..
        } = &bridge.mode
        else {
            return Err(PromoteOutcome::Promoted {
                name: self.name.clone(),
                session_id: match &bridge.mode {
                    BridgeMode::Background { session_id, .. } => session_id.clone(),
                    BridgeMode::Foreground { .. } => None,
                },
            });
        };

        Ok(self.spawner.session_store.is_some().then(|| {
            (
                SpawnPersistence::PersistNew {
                    parent_session_id: parent_session_id.clone(),
                    title: title.clone(),
                },
                prompt.clone(),
                cwd.clone(),
            )
        }))
    }

    fn commit_bridge_promotion(
        &mut self,
        session_id: Option<&str>,
        session_lease: Option<Arc<SessionLease>>,
        notify_peer: Option<String>,
    ) -> PromoteStep {
        let mut bridge = lock_unpoisoned(&self.bridge);
        if bridge.finished {
            return PromoteStep::AlreadyFinished;
        }
        let BridgeMode::Foreground {
            buffered_events, ..
        } = &mut bridge.mode
        else {
            let existing = match &bridge.mode {
                BridgeMode::Background { session_id, .. } => session_id.clone(),
                BridgeMode::Foreground { .. } => None,
            };
            return PromoteStep::AlreadyPromoted(existing);
        };

        let replay = std::mem::take(buffered_events);
        let owned_session_id = session_id.map(str::to_owned);
        if let (Some(binder), Some(store), Some(sid)) = (
            self.session_binder.take(),
            self.spawner.session_store.as_ref(),
            owned_session_id.as_ref(),
        ) {
            binder.bind_with_lease(Arc::clone(store), sid.clone(), session_lease);
        }
        bridge.mode = BridgeMode::Background {
            session_id: owned_session_id.clone(),
            notify_peer,
        };

        self.agents.mutate(|agents| {
            if let Some(entry) = agents.get_mut(&self.name) {
                entry.is_foreground = false;
                entry.snapshot.session_id = owned_session_id;
                emit_event(
                    self.event_tx.as_ref(),
                    TeamEvent::Spawned(entry.snapshot.clone()),
                );
            }
        });
        for event in replay {
            emit_event(
                self.event_tx.as_ref(),
                TeamEvent::AgentEvent {
                    name: self.name.clone(),
                    event,
                },
            );
        }
        PromoteStep::Promoted
    }
}

enum PromoteStep {
    AlreadyFinished,
    AlreadyPromoted(Option<String>),
    Promoted,
}

impl Drop for ForegroundSubagentHandle {
    fn drop(&mut self) {
        if !self.promoted {
            self.cancel.cancel();
        }
    }
}

struct ForegroundBridge {
    mode: BridgeMode,
    finished: bool,
}

enum BridgeMode {
    Foreground {
        buffered_events: VecDeque<AgentEvent>,
        parent_session_id: Option<String>,
        title: Option<String>,
        cwd: PathBuf,
        prompt: String,
    },
    Background {
        session_id: Option<String>,
        notify_peer: Option<String>,
    },
}

struct AgentEntry {
    snapshot: TeammateSnapshot,
    cancel: CancellationToken,
    cancelled_individually: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
    is_foreground: bool,
    committed: bool,
}

impl AgentEntry {
    fn is_active(&self) -> bool {
        matches!(
            self.snapshot.state,
            TeammateState::Running | TeammateState::Waiting
        )
    }
}

struct AgentRegistry {
    entries: Mutex<BTreeMap<String, AgentEntry>>,
    #[cfg(test)]
    changed: watch::Sender<u64>,
}

impl AgentRegistry {
    fn new() -> Self {
        #[cfg(test)]
        let (changed, _) = watch::channel(0);
        Self {
            entries: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            changed,
        }
    }

    fn read<R>(&self, f: impl FnOnce(&BTreeMap<String, AgentEntry>) -> R) -> R {
        let entries = lock_unpoisoned(&self.entries);
        f(&entries)
    }

    fn mutate<R>(&self, f: impl FnOnce(&mut BTreeMap<String, AgentEntry>) -> R) -> R {
        let result = {
            let mut entries = lock_unpoisoned(&self.entries);
            f(&mut entries)
        };
        #[cfg(test)]
        self.changed.send_modify(|rev| *rev = rev.wrapping_add(1));
        result
    }

    #[cfg(test)]
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
}

/// Coordinator managing background one-shot subagents and persistent peer teammates communicating
/// through a shared [`AgentMailbox`].
pub struct TeamHandle {
    mailbox: Arc<AgentMailbox>,
    spawner: Arc<RwLock<AgentSpawner>>,
    cancel: CancellationToken,
    agents: Arc<AgentRegistry>,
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
            agents: Arc::new(AgentRegistry::new()),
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
        *write_unpoisoned(&self.spawner) = spawner;
    }

    /// Returns the shared [`AgentMailbox`] connecting all agents in this team.
    #[must_use]
    pub fn mailbox(&self) -> &Arc<AgentMailbox> {
        &self.mailbox
    }

    /// Spawns a background one-shot subagent or persistent teammate according to `options` and
    /// `spec.lifecycle`, returning its assigned unique name.
    pub async fn spawn_agent(
        &self,
        options: TeamSpawnOptions,
        spec: SpawnSpec,
    ) -> Result<String, SpawnError> {
        let prepared = self.prepare_spawn(options, spec, false).await?;
        let name = prepared.name.clone();
        self.commit_spawn(prepared, None, None)?;
        Ok(name)
    }

    /// Spawns a foreground one-shot subagent managed by this team so it can be promoted to
    /// background execution via [`ForegroundSubagentHandle::promote_to_background`].
    pub async fn spawn_foreground(
        &self,
        options: TeamSpawnOptions,
        mut spec: SpawnSpec,
        progress: Option<ToolProgressSink>,
    ) -> Result<ForegroundSubagentHandle, SpawnError> {
        spec.lifecycle = SpawnLifecycle::OneShot;
        spec.persistence = SpawnPersistence::Ephemeral;

        let parent_session_id = spec.session_id.clone();
        let title = options
            .description
            .as_deref()
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map(str::to_owned);
        let prompt_for_title = spec.prompt.clone();
        let cwd_for_session = spec.cwd.clone();

        let mut prepared = self.prepare_spawn(options, spec, true).await?;
        let bridge = Arc::new(Mutex::new(ForegroundBridge {
            mode: BridgeMode::Foreground {
                buffered_events: VecDeque::new(),
                parent_session_id,
                title,
                cwd: cwd_for_session,
                prompt: prompt_for_title,
            },
            finished: false,
        }));
        let (result_tx, result_rx) = oneshot::channel();
        let handle = ForegroundSubagentHandle {
            name: prepared.name.clone(),
            model: prepared.initial_run.model.clone(),
            wire_model: prepared.agent.wire_model().to_owned(),
            cancel: prepared.cancel.clone(),
            agents: Arc::clone(&self.agents),
            event_tx: self.event_tx.clone(),
            spawner: prepared.spawner.clone(),
            session_binder: Some(prepared.agent.session_binder()),
            bridge: Arc::clone(&bridge),
            result_rx: Some(result_rx),
            promoted: false,
        };
        let fg_state = ForegroundTaskState {
            bridge,
            result_tx: Some(result_tx),
        };
        self.commit_spawn(prepared, Some(fg_state), progress)?;
        Ok(handle)
    }

    async fn prepare_spawn(
        &self,
        options: TeamSpawnOptions,
        mut spec: SpawnSpec,
        is_foreground: bool,
    ) -> Result<PreparedSpawn, SpawnError> {
        let lifecycle = spec.lifecycle;
        let cancel = self.cancel.child_token();
        let cancelled_individually = Arc::new(AtomicBool::new(false));

        let (name, previous_entry) = self.reserve_agent_slot(
            options.name,
            options.description.as_deref(),
            &spec,
            cancel.clone(),
            Arc::clone(&cancelled_individually),
            is_foreground,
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
            .unwrap_or_else(|| read_unpoisoned(&self.spawner).clone());
        let spawner = match lifecycle {
            SpawnLifecycle::OneShot => {
                rebind_send_message_spawner(&base_spawner, &self.mailbox, &name)
            }
            SpawnLifecycle::Persistent => {
                build_teammate_spawner(&base_spawner, &self.mailbox, &name)
            }
        };
        let initial_prefix_len = spec.context.history_len();

        let (steering_tx, steering_rx) = steering_channel();
        let notify = self.mailbox.register(name.clone(), steering_tx);
        let reservation = SpawnReservationGuard::new(
            Arc::clone(&self.agents),
            Arc::clone(&self.mailbox),
            name.clone(),
            previous_entry,
            spawner.session_store.clone(),
        );

        let cancelled_messages = Arc::new(Mutex::new(None));
        let run_options = RunOptions::default()
            .with_steering(steering_rx)
            .with_cancel(cancel.clone())
            .with_cancelled_messages_sink(Arc::clone(&cancelled_messages));
        let (agent, initial_run) = spawner
            .start_agent_guarded(&mut spec, run_options, Some(&reservation.session_guard))
            .await?;

        Ok(PreparedSpawn {
            name,
            base_spec: spec,
            spawner,
            cancel,
            cancelled_individually,
            notify,
            notify_peer: options.notify_peer,
            agent,
            initial_run,
            initial_prefix_len,
            cancelled_messages,
            reservation,
            is_foreground,
        })
    }

    fn commit_spawn(
        &self,
        prepared: PreparedSpawn,
        foreground: Option<ForegroundTaskState>,
        progress: Option<ToolProgressSink>,
    ) -> Result<(), SpawnError> {
        let PreparedSpawn {
            name,
            base_spec,
            spawner,
            cancel,
            cancelled_individually,
            notify,
            notify_peer,
            agent,
            initial_run,
            initial_prefix_len,
            cancelled_messages,
            mut reservation,
            is_foreground,
        } = prepared;

        let context = AgentTaskContext {
            name: name.clone(),
            base_spec,
            spawner,
            mailbox: Arc::clone(&self.mailbox),
            cancel,
            cancelled_individually,
            agents: Arc::clone(&self.agents),
            notify,
            event_tx: self.event_tx.clone(),
            notify_peer,
            foreground,
        };

        // Re-check cancellation while holding `agents` so a concurrent `shutdown_all` cannot miss
        // the newly spawned task handle. On error, `reservation` drops outside this lock to roll
        // back the slot, mailbox peer, and any newly created session.
        self.agents.mutate(|agents| {
            if self.cancel.is_cancelled() {
                return Err(SpawnError::AgentError("team is shutting down".to_owned()));
            }

            let entry = agents
                .get_mut(&name)
                .expect("reserved agent entry must remain present until team shutdown");
            entry.committed = true;
            if !is_foreground {
                entry
                    .snapshot
                    .session_id
                    .clone_from(&initial_run.session_id);
            }
            entry.snapshot.model.clone_from(&initial_run.model);
            entry.snapshot.reasoning_effort = agent.config().reasoning_effort;
            entry.snapshot.context_window = agent.config().context_window;
            if !is_foreground {
                emit_event(
                    self.event_tx.as_ref(),
                    TeamEvent::Spawned(entry.snapshot.clone()),
                );
            }
            let handle = tokio::spawn(run_agent_loop(
                context,
                agent,
                initial_run,
                initial_prefix_len,
                cancelled_messages,
                progress,
            ));
            entry.task = Some(handle);
            Ok(())
        })?;

        if let Some(prev) = reservation.disarm()
            && let Some(old_task) = prev.task
        {
            lock_unpoisoned(&self.retired_tasks).push(old_task);
        }
        Ok(())
    }

    fn reserve_agent_slot(
        &self,
        explicit_name: Option<String>,
        description: Option<&str>,
        spec: &SpawnSpec,
        cancel: CancellationToken,
        cancelled_individually: Arc<AtomicBool>,
        is_foreground: bool,
    ) -> Result<(String, Option<AgentEntry>), SpawnError> {
        let description = description
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map_or_else(|| super::derive_spawn_title(&spec.prompt), str::to_owned);
        let profile = spec.profile.clone();

        // Reserve the slot up front to prevent duplicate concurrent spawns.
        self.agents.mutate(|agents| {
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
                reasoning_effort: None,
                context_window: None,
                usage: Usage::default(),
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
                    is_foreground,
                    committed: false,
                },
            );
            Ok((name, prev))
        })
    }

    /// Cancels a single active agent by `name`. Returns `true` if the agent existed and was
    /// transitioned to cancelling, or `false` if unknown or already finished.
    pub fn cancel_agent(&self, name: &str) -> bool {
        self.agents.read(|agents| {
            let Some(entry) = agents.get(name) else {
                return false;
            };
            if !entry.committed
                || entry.is_foreground
                || !entry.is_active()
                || entry.cancel.is_cancelled()
            {
                return false;
            }
            entry.cancelled_individually.store(true, Ordering::Release);
            entry.cancel.cancel();
            true
        })
    }

    /// Returns `true` if at least one [`SpawnLifecycle::OneShot`] agent is still active.
    #[must_use]
    pub fn has_active_oneshot(&self) -> bool {
        self.agents.read(|agents| {
            agents.values().any(|entry| {
                entry.committed
                    && !entry.is_foreground
                    && entry.snapshot.lifecycle == SpawnLifecycle::OneShot
                    && entry.is_active()
            })
        })
    }

    /// Returns a point-in-time snapshot for `name`, excluding hidden foreground agents.
    #[must_use]
    pub(super) fn snapshot(&self, name: &str) -> Option<TeammateSnapshot> {
        self.agents.read(|agents| {
            agents
                .get(name)
                .filter(|entry| entry.committed && !entry.is_foreground)
                .map(|entry| entry.snapshot.clone())
        })
    }

    /// Returns a point-in-time snapshot of all agents in deterministic name order.
    #[must_use]
    pub fn snapshots(&self) -> Vec<TeammateSnapshot> {
        self.agents.read(|agents| {
            agents
                .values()
                .filter(|entry| entry.committed && !entry.is_foreground)
                .map(|entry| entry.snapshot.clone())
                .collect()
        })
    }

    #[cfg(test)]
    pub(super) fn subscribe_state(&self) -> watch::Receiver<u64> {
        self.agents.subscribe()
    }

    /// Cancels all agents, awaits clean task completion, and returns their final snapshots.
    pub async fn shutdown_all(&self) -> Vec<TeammateSnapshot> {
        self.cancel.cancel();
        let mut handles = std::mem::take(&mut *lock_unpoisoned(&self.retired_tasks));
        self.agents.mutate(|agents| {
            for entry in agents.values_mut() {
                if let Some(handle) = entry.task.take() {
                    handles.push(handle);
                }
            }
        });
        for handle in handles {
            _ = handle.await;
        }
        self.snapshots()
    }
}

struct SpawnReservationGuard {
    agents: Arc<AgentRegistry>,
    mailbox: Arc<AgentMailbox>,
    name: String,
    previous_entry: Option<AgentEntry>,
    session_guard: SpawnSessionGuard,
    armed: bool,
}

impl SpawnReservationGuard {
    fn new(
        agents: Arc<AgentRegistry>,
        mailbox: Arc<AgentMailbox>,
        name: String,
        previous_entry: Option<AgentEntry>,
        store: Option<Arc<Mutex<SessionStore>>>,
    ) -> Self {
        Self {
            agents,
            mailbox,
            name,
            previous_entry,
            session_guard: SpawnSessionGuard::new(store),
            armed: true,
        }
    }

    fn disarm(&mut self) -> Option<AgentEntry> {
        self.armed = false;
        self.session_guard.disarm();
        self.previous_entry.take()
    }
}

impl Drop for SpawnReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.mailbox.unregister(&self.name);
        let prev = self.previous_entry.take();
        self.agents.mutate(|agents| {
            rollback_slot_locked(agents, &self.name, prev);
        });
    }
}

struct PreparedSpawn {
    name: String,
    base_spec: SpawnSpec,
    spawner: AgentSpawner,
    cancel: CancellationToken,
    cancelled_individually: Arc<AtomicBool>,
    notify: Arc<Notify>,
    notify_peer: Option<String>,
    agent: Agent,
    initial_run: SpawnRun,
    initial_prefix_len: usize,
    cancelled_messages: Arc<Mutex<Option<Vec<Message>>>>,
    reservation: SpawnReservationGuard,
    is_foreground: bool,
}

struct ForegroundTaskState {
    bridge: Arc<Mutex<ForegroundBridge>>,
    result_tx: Option<oneshot::Sender<Result<SpawnResult, SpawnError>>>,
}

struct AgentTaskContext {
    name: String,
    base_spec: SpawnSpec,
    spawner: AgentSpawner,
    mailbox: Arc<AgentMailbox>,
    cancel: CancellationToken,
    cancelled_individually: Arc<AtomicBool>,
    agents: Arc<AgentRegistry>,
    notify: Arc<Notify>,
    event_tx: Option<mpsc::UnboundedSender<TeamEvent>>,
    notify_peer: Option<String>,
    foreground: Option<ForegroundTaskState>,
}

impl AgentTaskContext {
    fn foreground_bridge(&self) -> Option<&Arc<Mutex<ForegroundBridge>>> {
        self.foreground.as_ref().map(|fg| &fg.bridge)
    }

    fn effective_background_config(
        &self,
        initial_session_id: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        if let Some(bridge) = self.foreground_bridge() {
            let guard = lock_unpoisoned(bridge);
            if let BridgeMode::Background {
                session_id,
                notify_peer,
            } = &guard.mode
            {
                return (session_id.clone(), notify_peer.clone());
            }
        }
        (
            initial_session_id.map(str::to_owned),
            self.notify_peer.clone(),
        )
    }

    fn try_finish_foreground(&self) -> bool {
        let Some(bridge) = self.foreground_bridge() else {
            return false;
        };
        let mut guard = lock_unpoisoned(bridge);
        if matches!(guard.mode, BridgeMode::Foreground { .. }) {
            guard.finished = true;
            true
        } else {
            false
        }
    }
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

    fn finish_foreground(mut self) {
        self.armed = false;
        finish_foreground_agent(self.ctx);
    }
}

impl Drop for TeammateTeardownGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if self.ctx.try_finish_foreground() {
                finish_foreground_agent(self.ctx);
            } else {
                finish_teammate(
                    self.ctx,
                    TeammateState::Failed("teammate task panicked".to_owned()),
                );
            }
        }
    }
}

enum TurnOutcome {
    Done {
        model: String,
        reason: AgentStopReason,
        turns: usize,
        usage: Usage,
        messages: Vec<Message>,
        compacted: bool,
        fallback_text: String,
    },
    Cancelled {
        messages: Vec<Message>,
        compacted: bool,
    },
    Failed(String),
}

fn rollback_slot_locked(
    agents: &mut BTreeMap<String, AgentEntry>,
    name: &str,
    previous_entry: Option<AgentEntry>,
) {
    if let Some(prev) = previous_entry {
        agents.insert(name.to_owned(), prev);
    } else {
        agents.remove(name);
    }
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

async fn run_agent_loop(
    mut ctx: AgentTaskContext,
    mut agent: Agent,
    mut current_run: SpawnRun,
    prefix_len: usize,
    mut cancelled_messages: Arc<Mutex<Option<Vec<Message>>>>,
    progress: Option<ToolProgressSink>,
) {
    let initial_session_id = current_run.session_id.clone();
    let is_new_session = matches!(
        ctx.base_spec.persistence,
        SpawnPersistence::PersistNew { .. }
    ) || ctx.foreground.is_some();
    let mut prefix = PersistPrefix {
        len: prefix_len,
        unpersisted: if is_new_session { prefix_len } else { 0 },
    };
    let mut progress_tracker = progress.map(SubagentProgressTracker::started);
    let mut last_assistant_message: Option<String> = None;
    let mut total_turns = 0usize;

    let mut result_tx = ctx.foreground.as_mut().and_then(|fg| fg.result_tx.take());
    let guard = TeammateTeardownGuard::new(&ctx);

    let (final_state, oneshot_notification) = loop {
        let (outcome, steering_injected) = drive_turn_stream(
            current_run,
            &ctx,
            total_turns > 0,
            &mut progress_tracker,
            &cancelled_messages,
        )
        .await;
        ctx.mailbox.prune_inbox_prefix(&ctx.name, steering_injected);

        if ctx.try_finish_foreground() {
            complete_foreground_turn(&ctx, guard, outcome, result_tx.take()).await;
            return;
        }

        let (session_id, _) = ctx.effective_background_config(initial_session_id.as_deref());

        let (messages, turn_text) = match outcome {
            TurnOutcome::Done {
                turns,
                messages,
                compacted,
                fallback_text,
                ..
            } => {
                let text = match persist_completed_turn(
                    &ctx,
                    session_id.as_deref(),
                    &messages,
                    &mut prefix,
                    compacted,
                    turns,
                    fallback_text,
                )
                .await
                {
                    Ok(text) => text,
                    Err(msg) => break (TeammateState::Failed(msg.clone()), Some(Err(msg))),
                };
                total_turns += turns;
                if !text.is_empty() {
                    last_assistant_message = Some(text.clone());
                }
                (messages, text)
            }
            TurnOutcome::Cancelled {
                messages,
                compacted,
            } => {
                flush_cancelled_messages(&ctx, session_id.as_deref(), &messages, prefix, compacted)
                    .await;
                break (cancelled_state(&ctx), None);
            }
            TurnOutcome::Failed(err) => break (TeammateState::Failed(err.clone()), Some(Err(err))),
        };

        if ctx.base_spec.lifecycle == SpawnLifecycle::OneShot {
            break (TeammateState::Completed, Some(Ok(turn_text)));
        }
        if ctx.cancel.is_cancelled() {
            break (cancelled_state(&ctx), None);
        }

        match next_persistent_run(&ctx, &mut agent, messages).await {
            Ok(Some((run, next_prefix, next_sink))) => {
                current_run = run;
                prefix.len = next_prefix;
                cancelled_messages = next_sink;
            }
            Ok(None) => break (cancelled_state(&ctx), None),
            Err(err) => {
                let msg = err.to_string();
                break (TeammateState::Failed(msg.clone()), Some(Err(msg)));
            }
        }
    };

    let (session_id, notify_peer) = ctx.effective_background_config(initial_session_id.as_deref());
    finalize_agent(
        &ctx,
        guard,
        final_state,
        session_id.as_deref(),
        notify_peer.as_deref(),
        last_assistant_message,
        oneshot_notification,
    )
    .await;
}

#[derive(Clone, Copy)]
struct PersistPrefix {
    len: usize,
    unpersisted: usize,
}

async fn persist_completed_turn(
    ctx: &AgentTaskContext,
    session_id: Option<&str>,
    messages: &[Message],
    prefix: &mut PersistPrefix,
    compacted: bool,
    turns: usize,
    fallback_text: String,
) -> Result<String, String> {
    ctx.spawner
        .persist_spawn_messages_with_unpersisted_prefix(
            session_id,
            messages,
            prefix.len,
            prefix.unpersisted,
            compacted,
        )
        .await
        .map_err(|err| err.to_string())?;
    if compacted {
        prefix.unpersisted = 0;
    }
    add_turns(&ctx.agents, &ctx.name, turns);
    Ok(super::extract_final_assistant_text(messages).unwrap_or(fallback_text))
}

async fn flush_cancelled_messages(
    ctx: &AgentTaskContext,
    session_id: Option<&str>,
    messages: &[Message],
    prefix: PersistPrefix,
    compacted: bool,
) {
    if let Err(err) = ctx
        .spawner
        .persist_spawn_messages_with_unpersisted_prefix(
            session_id,
            messages,
            prefix.len,
            prefix.unpersisted,
            compacted,
        )
        .await
    {
        tracing::warn!(
            agent = %ctx.name,
            session_id = ?session_id,
            error = %err,
            "failed to flush cancelled subagent messages"
        );
    }
}

async fn complete_foreground_turn(
    ctx: &AgentTaskContext,
    guard: TeammateTeardownGuard<'_>,
    outcome: TurnOutcome,
    result_tx: Option<oneshot::Sender<Result<SpawnResult, SpawnError>>>,
) {
    let mut last_assistant_message = None;
    let spawn_result = match outcome {
        TurnOutcome::Done {
            model,
            reason,
            turns,
            usage,
            messages,
            fallback_text,
            ..
        } => {
            let text = super::extract_final_assistant_text(&messages).unwrap_or(fallback_text);
            if !text.is_empty() {
                last_assistant_message = Some(text.clone());
            }
            Ok(SpawnResult {
                model,
                text,
                usage,
                turns,
                stop_reason: reason,
                messages: Vec::new(),
                session_id: None,
            })
        }
        TurnOutcome::Cancelled { .. } => Err(SpawnError::AgentError(
            crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
        )),
        TurnOutcome::Failed(err) => Err(SpawnError::AgentError(err)),
    };
    if let Some(tx) = result_tx {
        _ = tx.send(spawn_result);
    }
    ctx.spawner
        .run_subagent_stop_for_spec(&ctx.base_spec, None, last_assistant_message)
        .await;
    guard.finish_foreground();
}

async fn drive_turn_stream(
    mut run: SpawnRun,
    ctx: &AgentTaskContext,
    prior_turn_completed: bool,
    progress: &mut Option<SubagentProgressTracker>,
    cancelled_messages: &Mutex<Option<Vec<Message>>>,
) -> (TurnOutcome, usize) {
    let mut steering_injected = 0usize;
    let mut partial_turn_text = String::new();
    let pricing = run.pricing;

    let step = drive_spawn_stream(
        &ctx.spawner,
        &mut run,
        prior_turn_completed,
        progress,
        || ctx.cancel.is_cancelled(),
        |event, tracker| {
            forward_stream_event(ctx, event, tracker);
            match event {
                AgentEvent::TextDelta(delta) => partial_turn_text.push_str(delta),
                AgentEvent::TurnUsage(turn_usage) => {
                    ctx.agents.mutate(|agents| {
                        if let Some(entry) = agents.get_mut(&ctx.name) {
                            entry.snapshot.usage += *turn_usage;
                        }
                    });
                    emit_turn_cost(ctx, pricing, turn_usage);
                    partial_turn_text.clear();
                }
                AgentEvent::ToolCallStart { .. } | AgentEvent::Compacted { .. } => {
                    partial_turn_text.clear();
                }
                AgentEvent::SteeringInjected { .. } => steering_injected += 1,
                _ => {}
            }
        },
    )
    .await;

    let outcome = match step.outcome {
        SpawnStreamOutcome::Done {
            model,
            reason,
            turns,
            usage,
            messages,
            fallback_text,
        } => TurnOutcome::Done {
            model,
            reason,
            turns,
            usage,
            messages,
            compacted: step.compacted,
            fallback_text,
        },
        SpawnStreamOutcome::Failed(err) => {
            finish_stream_failure(
                &mut run.stream,
                &ctx.cancel,
                cancelled_messages,
                partial_turn_text,
                step.compacted,
                err,
            )
            .await
        }
        SpawnStreamOutcome::UnexpectedEnd if ctx.cancel.is_cancelled() => TurnOutcome::Cancelled {
            messages: take_cancelled_messages(cancelled_messages, partial_turn_text),
            compacted: step.compacted,
        },
        SpawnStreamOutcome::UnexpectedEnd => {
            TurnOutcome::Failed(SpawnError::UnexpectedEnd.to_string())
        }
    };
    (outcome, steering_injected)
}

fn emit_turn_cost(
    ctx: &AgentTaskContext,
    pricing: Option<crate::catalog::ModelPricing>,
    usage: &Usage,
) {
    if let Some(cost_micros) = pricing.and_then(|p| p.estimate_cost_micros(usage)) {
        emit_event(
            ctx.event_tx.as_ref(),
            TeamEvent::TurnCost {
                name: ctx.name.clone(),
                cost_micros,
            },
        );
    }
}

async fn finish_stream_failure(
    stream: &mut crate::agent::AgentEventStream,
    cancel: &CancellationToken,
    cancelled_messages: &Mutex<Option<Vec<Message>>>,
    partial_turn_text: String,
    compacted: bool,
    err: String,
) -> TurnOutcome {
    if cancel.is_cancelled() {
        while stream.next().await.is_some() {}
        TurnOutcome::Cancelled {
            messages: take_cancelled_messages(cancelled_messages, partial_turn_text),
            compacted,
        }
    } else {
        TurnOutcome::Failed(err)
    }
}

fn take_cancelled_messages(
    cancelled_messages: &Mutex<Option<Vec<Message>>>,
    partial_turn_text: String,
) -> Vec<Message> {
    let mut messages = lock_unpoisoned(cancelled_messages)
        .take()
        .unwrap_or_default();
    if !partial_turn_text.trim().is_empty() {
        messages.push(Message::assistant(partial_turn_text));
    }
    messages
}

fn forward_stream_event(
    ctx: &AgentTaskContext,
    event: &AgentEvent,
    progress: &mut Option<SubagentProgressTracker>,
) {
    let still_foreground = ctx.foreground_bridge().is_some_and(|bridge| {
        let mut guard = lock_unpoisoned(bridge);
        match &mut guard.mode {
            BridgeMode::Foreground {
                buffered_events, ..
            } => {
                if buffered_events.len() >= MAX_PROMOTION_EVENT_BUFFER {
                    _ = buffered_events.pop_front();
                }
                buffered_events.push_back(event.clone());
                true
            }
            BridgeMode::Background { .. } => false,
        }
    });

    if still_foreground {
        if let Some(tracker) = progress.as_mut() {
            tracker.observe(event);
        }
    } else {
        *progress = None;
        emit_event(
            ctx.event_tx.as_ref(),
            TeamEvent::AgentEvent {
                name: ctx.name.clone(),
                event: event.clone(),
            },
        );
    }
}

fn add_turns(agents: &AgentRegistry, name: &str, turns: usize) {
    agents.mutate(|entries| {
        if let Some(entry) = entries.get_mut(name) {
            entry.snapshot.turns += turns;
        }
    });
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
    agent: &mut Agent,
    messages: Vec<Message>,
) -> Result<Option<(SpawnRun, usize, Arc<Mutex<Option<Vec<Message>>>>)>, SpawnError> {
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

    let target = ctx.spawner.resolve_model_target(&ctx.base_spec)?;
    agent.apply_model_target_with_resolver(&target, ctx.spawner.attachment_resolver_for(&target));

    agent.set_tools(
        ctx.spawner
            .build_child_registry(&ctx.base_spec, ctx.base_spec.read_only),
    );
    set_state(ctx, TeammateState::Running, Some(target.display_model()));

    let cancelled_messages = Arc::new(Mutex::new(None));
    let options = RunOptions::default()
        .with_steering(steering_rx)
        .with_cancel(ctx.cancel.clone())
        .with_prompt_origin(SteeringOrigin::PeerMail)
        .with_cancelled_messages_sink(Arc::clone(&cancelled_messages));
    let run = SpawnRun::start(agent, target, messages, prompt, options);
    Ok(Some((run, prefix_len, cancelled_messages)))
}

async fn wait_for_mail(ctx: &AgentTaskContext) -> Option<Vec<PeerMessage>> {
    set_state(ctx, TeammateState::Waiting, None);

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
    notify_peer: Option<&str>,
    last_assistant_message: Option<String>,
    oneshot_notification: Option<Result<String, String>>,
) {
    ctx.spawner
        .run_subagent_stop_for_spec(&ctx.base_spec, session_id, last_assistant_message)
        .await;
    if ctx.base_spec.lifecycle == SpawnLifecycle::OneShot
        && let Some(peer) = notify_peer
        && let Some(outcome) = oneshot_notification
    {
        let name = &ctx.name;
        let description = ctx.agents.read(|agents| {
            agents
                .get(name)
                .map(|entry| entry.snapshot.description.clone())
                .unwrap_or_default()
        });
        let (body, notification) = match outcome {
            Ok(text) => {
                let body = if text.is_empty() {
                    format!("Background subagent `{name}` completed with no text output.")
                } else {
                    format!("Background subagent `{name}` completed:\n\n{text}")
                };
                let summary = summarize_subagent_completion(&text, &description);
                let notification = SubagentNotification {
                    agent_name: name.clone(),
                    description,
                    status: SubagentNotificationStatus::Completed,
                    summary,
                    detail: text,
                };
                (body, notification)
            }
            Err(err) => {
                let body = format!("Background subagent `{name}` failed: {err}");
                let summary = summarize_subagent_error(&err);
                let notification = SubagentNotification {
                    agent_name: name.clone(),
                    description,
                    status: SubagentNotificationStatus::Failed,
                    summary,
                    detail: err,
                };
                (body, notification)
            }
        };
        _ = ctx.mailbox.send_background_notification(
            name,
            peer,
            body,
            BackgroundNotification::Subagent(notification),
        );
    }
    guard.finish(final_state);
}

fn summarize_subagent_completion(text: &str, description: &str) -> String {
    let first_line = text
        .lines()
        .find_map(|line| sanitize_single_line_checked(line, MAX_NOTIFICATION_SUMMARY_CHARS).0);
    if let Some(summary) = first_line {
        return summary;
    }
    if let Some(desc) = sanitize_single_line_checked(description, MAX_NOTIFICATION_SUMMARY_CHARS).0
    {
        return desc;
    }
    "completed with no text output".to_owned()
}

fn summarize_subagent_error(err: &str) -> String {
    if let Some(idx) = err.find('{')
        && let Some(message) = crate::client::extract_json_error_message(&err[idx..])
    {
        let prefix = err[..idx].trim();
        let combined = if prefix.is_empty() {
            message
        } else {
            format!("{prefix} {message}")
        };
        if let Some(clean) =
            sanitize_single_line_checked(&combined, MAX_NOTIFICATION_SUMMARY_CHARS).0
        {
            return clean;
        }
    }
    sanitize_single_line_checked(err, MAX_NOTIFICATION_SUMMARY_CHARS)
        .0
        .unwrap_or_else(|| "subagent failed".to_owned())
}

fn finish_foreground_agent(ctx: &AgentTaskContext) {
    ctx.mailbox.unregister(&ctx.name);
    ctx.agents.mutate(|agents| {
        _ = agents.remove(&ctx.name);
    });
}

fn finish_teammate(ctx: &AgentTaskContext, final_state: TeammateState) {
    ctx.mailbox.unregister(&ctx.name);
    set_state(ctx, final_state, None);
}

fn set_state(ctx: &AgentTaskContext, state: TeammateState, model: Option<&str>) {
    ctx.agents.mutate(|agents| {
        if let Some(entry) = agents.get_mut(&ctx.name) {
            if let Some(model) = model {
                model.clone_into(&mut entry.snapshot.model);
            }
            entry.snapshot.state = state;
            emit_event(
                ctx.event_tx.as_ref(),
                TeamEvent::StateChanged {
                    name: ctx.name.clone(),
                    model: entry.snapshot.model.clone(),
                    state: entry.snapshot.state.clone(),
                    turns: entry.snapshot.turns,
                    session_id: entry.snapshot.session_id.clone(),
                },
            );
        }
    });
}

fn emit_event(tx: Option<&mpsc::UnboundedSender<TeamEvent>>, event: TeamEvent) {
    if let Some(tx) = tx {
        _ = tx.send(event);
    }
}

#[cfg(test)]
pub(super) mod tests;
