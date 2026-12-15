//! Persistent peer teammate orchestration built on [`AgentSpawner`] and [`AgentMailbox`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    AgentSpawner, SpawnContext, SpawnError, SpawnLifecycle, SpawnPersistence, SpawnRun, SpawnSpec,
};
use crate::agent::{AgentEvent, RunOptions, steering_channel};
use crate::mailbox::{
    AgentMailbox, BROADCAST_RECIPIENT, LIST_PEERS_TOOL_NAME, ListPeersTool, PeerMessage,
    SEND_MESSAGE_TOOL_NAME, SESSION_PEER_PREFIX, SendMessageTool,
};
use crate::message::Message;

/// Lifecycle state of a persistent teammate managed by a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeammateState {
    /// Actively executing a model turn or tool batch.
    Running,
    /// Idle between turns, waiting for a peer message or team shutdown.
    Waiting,
    /// Stopped cleanly after cancellation or team shutdown.
    Completed,
    /// Terminated due to an unrecoverable runtime or session error.
    Failed(String),
}

/// Point-in-time status snapshot for a teammate in a [`TeamHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeammateSnapshot {
    /// Unique teammate identifier registered in the shared [`AgentMailbox`].
    pub name: String,
    /// Current lifecycle state of the teammate.
    pub state: TeammateState,
    /// Cumulative number of model turns executed across all wake-ups.
    pub turns: usize,
    /// Persisted session identifier when backed by a [`SessionStore`].
    ///
    /// [`SessionStore`]: crate::session::SessionStore
    pub session_id: Option<String>,
}

/// Coordinator managing a group of persistent peer teammates communicating through a shared
/// [`AgentMailbox`].
pub struct TeamHandle {
    mailbox: Arc<AgentMailbox>,
    spawner: AgentSpawner,
    cancel: CancellationToken,
    snapshots: Arc<Mutex<BTreeMap<String, TeammateSnapshot>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for TeamHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TeamHandle {
    /// Creates a new [`TeamHandle`] backed by `spawner` and a fresh shared [`AgentMailbox`].
    #[must_use]
    pub fn new(spawner: AgentSpawner) -> Self {
        Self {
            mailbox: Arc::new(AgentMailbox::new()),
            spawner,
            cancel: CancellationToken::new(),
            snapshots: Arc::new(Mutex::new(BTreeMap::new())),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// Returns the shared [`AgentMailbox`] connecting all teammates in this team.
    #[must_use]
    pub fn mailbox(&self) -> &Arc<AgentMailbox> {
        &self.mailbox
    }

    /// Spawns a persistent teammate registered under `name` with [`SendMessageTool`] and
    /// [`ListPeersTool`] injected into its tool registry.
    pub fn spawn_teammate(
        &self,
        name: impl Into<String>,
        mut spec: SpawnSpec,
    ) -> Result<(), SpawnError> {
        let raw_name = name.into();
        let trimmed = raw_name.trim();
        if trimmed.is_empty()
            || trimmed == BROADCAST_RECIPIENT
            || trimmed.starts_with(SESSION_PEER_PREFIX)
        {
            return Err(SpawnError::InvalidTeammateName(raw_name));
        }
        let name = trimmed.to_owned();

        // Reserve the teammate slot up front to prevent duplicate concurrent spawns.
        {
            let mut snapshots = crate::lock_unpoisoned(&self.snapshots);
            if snapshots.contains_key(&name) {
                return Err(SpawnError::DuplicateTeammate(name));
            }
            snapshots.insert(
                name.clone(),
                TeammateSnapshot {
                    name: name.clone(),
                    state: TeammateState::Running,
                    turns: 0,
                    session_id: None,
                },
            );
        }

        spec.lifecycle = SpawnLifecycle::Persistent;
        spec.agent_id = Some(format!("teammate:{name}"));
        ensure_mailbox_tools_allowed(&mut spec.allowed_tools);

        let teammate_spawner = build_teammate_spawner(&self.spawner, &self.mailbox, &name);
        let initial_prefix_len = match &spec.context {
            SpawnContext::Fresh => 0,
            SpawnContext::Fork(history) => history.len(),
        };

        let (steering_tx, steering_rx) = steering_channel();
        let notify = self.mailbox.register(name.clone(), steering_tx);

        let initial_spec = spec.clone();
        spec.prompt.clear();
        spec.context = SpawnContext::Fresh;

        let options = RunOptions::default()
            .with_steering(steering_rx)
            .with_cancel(self.cancel.clone());
        let initial_run = match teammate_spawner.spawn_stream(initial_spec, options) {
            Ok(run) => run,
            Err(err) => {
                self.mailbox.unregister(&name);
                crate::lock_unpoisoned(&self.snapshots).remove(&name);
                return Err(err);
            }
        };

        if let Some(entry) = crate::lock_unpoisoned(&self.snapshots).get_mut(&name) {
            entry.session_id.clone_from(&initial_run.session_id);
        }

        let context = TeammateContext {
            name,
            base_spec: spec,
            spawner: teammate_spawner,
            mailbox: Arc::clone(&self.mailbox),
            cancel: self.cancel.clone(),
            snapshots: Arc::clone(&self.snapshots),
            notify,
        };
        let handle = tokio::spawn(run_teammate_loop(context, initial_run, initial_prefix_len));
        crate::lock_unpoisoned(&self.tasks).push(handle);
        Ok(())
    }

    /// Returns a point-in-time snapshot of all teammates in deterministic name order.
    #[must_use]
    pub fn snapshots(&self) -> Vec<TeammateSnapshot> {
        crate::lock_unpoisoned(&self.snapshots)
            .values()
            .cloned()
            .collect()
    }

    /// Cancels all teammates, awaits clean task completion, and returns their final snapshots.
    pub async fn shutdown(self) -> Vec<TeammateSnapshot> {
        self.cancel.cancel();
        let handles = std::mem::take(&mut *crate::lock_unpoisoned(&self.tasks));
        for handle in handles {
            _ = handle.await;
        }
        self.snapshots()
    }
}

struct TeammateContext {
    name: String,
    base_spec: SpawnSpec,
    spawner: AgentSpawner,
    mailbox: Arc<AgentMailbox>,
    cancel: CancellationToken,
    snapshots: Arc<Mutex<BTreeMap<String, TeammateSnapshot>>>,
    notify: Arc<Notify>,
}

struct TeammateTeardownGuard<'a> {
    ctx: &'a TeammateContext,
    armed: bool,
}

impl<'a> TeammateTeardownGuard<'a> {
    fn new(ctx: &'a TeammateContext) -> Self {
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
        steering_injected: usize,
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

fn build_teammate_spawner(
    base: &AgentSpawner,
    mailbox: &Arc<AgentMailbox>,
    name: &str,
) -> AgentSpawner {
    let mut tools = (*base.tools).clone();
    tools.register(Arc::new(SendMessageTool::new(Arc::clone(mailbox), name)));
    tools.register(Arc::new(ListPeersTool::new(Arc::clone(mailbox))));

    let mut spawner = base.clone();
    spawner.tools = Arc::new(tools);
    spawner
}

async fn run_teammate_loop(ctx: TeammateContext, mut current_run: SpawnRun, mut prefix_len: usize) {
    let guard = TeammateTeardownGuard::new(&ctx);
    let session_id = current_run.session_id.clone();

    loop {
        let (messages, steering_injected) = match drive_turn_stream(current_run, &ctx.cancel).await
        {
            TurnOutcome::Done {
                turns,
                messages,
                steering_injected,
            } => {
                if let Err(err) =
                    ctx.spawner
                        .persist_spawn_messages(session_id.as_deref(), &messages, prefix_len)
                {
                    guard.finish(TeammateState::Failed(err.to_string()));
                    return;
                }
                add_turns(&ctx.snapshots, &ctx.name, turns);
                (messages, steering_injected)
            }
            TurnOutcome::Cancelled => {
                guard.finish(TeammateState::Completed);
                return;
            }
            TurnOutcome::Failed(err) => {
                guard.finish(TeammateState::Failed(err));
                return;
            }
        };

        if ctx.cancel.is_cancelled() {
            guard.finish(TeammateState::Completed);
            return;
        }

        // Messages delivered via mid-turn steering are already in `messages`. Drop that FIFO
        // prefix from the inbox so only undelivered mail triggers a follow-up turn.
        let mut pending = ctx.mailbox.drain_inbox(&ctx.name);
        if steering_injected > 0 {
            let drop_count = steering_injected.min(pending.len());
            pending.drain(..drop_count);
        }

        if pending.is_empty() {
            let Some(arrived) = wait_for_mail(&ctx).await else {
                guard.finish(TeammateState::Completed);
                return;
            };
            pending = arrived;
        }

        let (steering_tx, steering_rx) = steering_channel();
        pending.extend(ctx.mailbox.rebind_and_drain(&ctx.name, steering_tx));

        let prompt = format_pending_messages(&pending);
        prefix_len = messages.len();

        let mut next_spec = ctx.base_spec.clone();
        next_spec.prompt = prompt;
        next_spec.context = SpawnContext::Fork(messages);
        next_spec.lifecycle = SpawnLifecycle::Persistent;
        next_spec.persistence = session_id
            .clone()
            .map_or(SpawnPersistence::Ephemeral, SpawnPersistence::AttachSession);

        set_state(&ctx.snapshots, &ctx.name, TeammateState::Running);

        let options = RunOptions::default()
            .with_steering(steering_rx)
            .with_cancel(ctx.cancel.clone());
        match ctx.spawner.spawn_stream(next_spec, options) {
            Ok(run) => current_run = run,
            Err(err) => {
                guard.finish(TeammateState::Failed(err.to_string()));
                return;
            }
        }
    }
}

async fn drive_turn_stream(mut run: SpawnRun, cancel: &CancellationToken) -> TurnOutcome {
    let mut steering_injected = 0usize;

    while let Some(event) = run.stream.next().await {
        match event {
            AgentEvent::SteeringInjected { .. } => steering_injected += 1,

            AgentEvent::Done {
                turns, messages, ..
            } => {
                return TurnOutcome::Done {
                    turns,
                    messages,
                    steering_injected,
                };
            }

            AgentEvent::Error(err) => {
                return if cancel.is_cancelled() {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed(err)
                };
            }

            AgentEvent::TextDelta(_)
            | AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCallStart { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::TurnUsage(_)
            | AgentEvent::Compacting { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_) => {}
        }
    }

    if cancel.is_cancelled() {
        TurnOutcome::Cancelled
    } else {
        TurnOutcome::Failed(SpawnError::UnexpectedEnd.to_string())
    }
}

fn finish_teammate(ctx: &TeammateContext, final_state: TeammateState) {
    set_state(&ctx.snapshots, &ctx.name, final_state);
    ctx.mailbox.unregister(&ctx.name);
}

fn add_turns(snapshots: &Mutex<BTreeMap<String, TeammateSnapshot>>, name: &str, turns: usize) {
    if let Some(entry) = crate::lock_unpoisoned(snapshots).get_mut(name) {
        entry.turns += turns;
    }
}

async fn wait_for_mail(ctx: &TeammateContext) -> Option<Vec<PeerMessage>> {
    set_state(&ctx.snapshots, &ctx.name, TeammateState::Waiting);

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

fn format_pending_messages(messages: &[PeerMessage]) -> String {
    messages
        .iter()
        .map(PeerMessage::format_for_agent)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn set_state(
    snapshots: &Mutex<BTreeMap<String, TeammateSnapshot>>,
    name: &str,
    state: TeammateState,
) {
    if let Some(entry) = crate::lock_unpoisoned(snapshots).get_mut(name) {
        entry.state = state;
    }
}

#[cfg(test)]
mod tests;
