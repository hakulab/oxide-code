//! Per-session ACP worker task, FIFO prompt queue, mid-turn steering, and permission registry.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt as _;
use ox_core::agent::{
    AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, PreparedCompaction,
    RunOptions, SteeringMessage, SteeringMode, SteeringSender, steering_channel,
};
use ox_core::catalog::ModelPricing;
use ox_core::client::{StopReason, Usage};
use ox_core::commands::{
    CommandExecution, HeadlessCommandAction, HeadlessCommandCatalog, parse_headless_command,
};
use ox_core::compaction::{CompactionError, CompactionTrigger, format_nothing_to_compact};
use ox_core::context::{
    SessionContextSnapshot, build_session_context_snapshot, format_context_breakdown_markdown,
};
use ox_core::doctor::{
    DOCTOR_UNAVAILABLE_MESSAGE, format_doctor_failed, format_doctor_report_markdown,
};
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginCommandOutputMode;
use ox_core::session::{SessionLease, SessionStore};
use ox_core::skills::format_skill_prompt;
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolRegistry};
use ox_jsonrpc::{Request as RpcRequest, RpcError};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::AcpSession;
use crate::commands::{
    build_plugin_command_context, build_session_commands, format_effort_status, format_mode_status,
    format_model_status, leading_prompt_text, replace_leading_text, resolve_session_provider,
};
use crate::config::{
    CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL, SessionConfigOption, THOUGHT_LEVEL_DEFAULT,
    apply_config_option, apply_session_mode, build_config_options,
};
use crate::permissions::{PendingAcpPermission, classify_tool_kind, format_tool_title};
use crate::updates::{
    ToolResultUpdate, build_prompt_response_usage, build_tool_result_updates, build_usage_update,
    extract_tool_locations,
};
use crate::writer::{OutboundWriter, WriteStatus};

const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TITLE_CHARS: usize = 60;

/// Client-advertised session notification capabilities negotiated during `initialize`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ClientSessionCapabilities {
    pub(crate) compaction: bool,
    pub(crate) notices: bool,
}

/// Static descriptor for one ACP permission prompt option.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct PermissionOption {
    #[serde(rename = "optionId")]
    id: &'static str,
    name: &'static str,
    kind: &'static str,
}

const EXIT_PLAN_MODE_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Exit plan mode",
        kind: "allow_once",
    },
    PermissionOption {
        id: "reject_once",
        name: "Stay in plan mode",
        kind: "reject_once",
    },
];

const CACHEABLE_PERMISSION_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Allow once",
        kind: "allow_once",
    },
    PermissionOption {
        id: "allow_always",
        name: "Allow in this session",
        kind: "allow_always",
    },
    PermissionOption {
        id: "reject_once",
        name: "Deny",
        kind: "reject_once",
    },
    PermissionOption {
        id: "reject_always",
        name: "Deny in this session",
        kind: "reject_always",
    },
];

const UNCACHEABLE_PERMISSION_OPTIONS: &[PermissionOption] = &[
    PermissionOption {
        id: "allow_once",
        name: "Allow once",
        kind: "allow_once",
    },
    PermissionOption {
        id: "reject_once",
        name: "Deny",
        kind: "reject_once",
    },
];

/// Registered pending permission paired with the exact options offered to the client.
#[derive(Debug)]
pub(crate) struct RegisteredPermission {
    pending: PendingAcpPermission,
    offered_options: &'static [PermissionOption],
    session_scope: Option<String>,
}

impl RegisteredPermission {
    pub(crate) fn offers_option(&self, option_id: &str) -> bool {
        self.offered_options.iter().any(|opt| opt.id == option_id)
    }

    pub(crate) fn record_session_decision(&self, decision: PermissionDecision) {
        self.pending.record_session_decision(decision);
    }

    pub(crate) fn respond(self, decision: PermissionDecision) {
        self.pending.respond(decision);
    }
}

/// Shared registry mapping `ox-perm-*` JSON-RPC request IDs to pending permission checks.
#[derive(Debug)]
pub(crate) struct PendingPermissionRegistry {
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, RegisteredPermission>>,
}

impl PendingPermissionRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Removes and returns the pending permission registered under `id`, if present.
    pub(crate) fn take(&self, id: &str) -> Option<RegisteredPermission> {
        lock_unpoisoned(&self.pending).remove(id)
    }

    pub(crate) fn register(
        &self,
        pending: PendingAcpPermission,
        offered_options: &'static [PermissionOption],
    ) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("ox-perm-{id}");
        lock_unpoisoned(&self.pending).insert(
            req_id.clone(),
            RegisteredPermission {
                pending,
                offered_options,
                session_scope: None,
            },
        );
        req_id
    }

    fn mark_session_scoped(&self, id: &str, session_id: &str) {
        if let Some(entry) = lock_unpoisoned(&self.pending).get_mut(id) {
            entry.session_scope = Some(session_id.to_owned());
        }
    }

    fn deny_for_session(&self, session_id: &str) {
        let to_deny: Vec<RegisteredPermission> = {
            let mut guard = lock_unpoisoned(&self.pending);
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.session_scope.as_deref() == Some(session_id))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
        };
        for entry in to_deny {
            entry.respond(PermissionDecision::Deny);
        }
    }
}

/// A decoded `session/prompt` request waiting to execute on its session worker.
pub(crate) struct QueuedPrompt {
    pub(crate) id: Option<Value>,
    pub(crate) user_message: Message,
}

enum QueuedWork {
    Prompt(QueuedPrompt),
    Compact {
        id: Option<Value>,
        focus: Option<String>,
    },
}

impl QueuedWork {
    fn id(&self) -> Option<&Value> {
        match self {
            Self::Prompt(queued) => queued.id.as_ref(),
            Self::Compact { id, .. } => id.as_ref(),
        }
    }

    fn into_id(self) -> Option<Value> {
        match self {
            Self::Prompt(queued) => queued.id,
            Self::Compact { id, .. } => id,
        }
    }
}

/// Control and request messages sent from the stdio server loop to a [`SessionWorker`].
pub(crate) enum SessionCommand {
    Prompt(QueuedPrompt),
    EnqueuePrompt {
        queued: QueuedPrompt,
        cancel: CancellationToken,
    },
    Steer {
        id: Option<Value>,
        message: SteeringMessage,
        mode: SteeringMode,
    },
    SetMode {
        id: Option<Value>,
        mode_id: String,
    },
    SetConfigOption {
        id: Option<Value>,
        config_id: String,
        value: String,
    },
    RefreshCommands,
    CancelSession {
        id: Option<Value>,
    },
    CancelRequest {
        target_id: Value,
    },
    Close {
        id: Option<Value>,
    },
    Shutdown,
}

/// Handle retained by the stdio server loop for an active session worker task.
pub(crate) struct SessionHandle {
    pub(crate) cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub(crate) join: JoinHandle<()>,
}

/// Parameters required to spawn a new [`SessionWorker`].
pub(crate) struct SessionWorkerInit {
    pub(crate) session_id: String,
    pub(crate) session: AcpSession,
    pub(crate) messages: Vec<Message>,
    pub(crate) permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    pub(crate) needs_title_update: bool,
    pub(crate) command_catalog: HeadlessCommandCatalog,
    pub(crate) writer: OutboundWriter,
    pub(crate) permissions: Arc<PendingPermissionRegistry>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) session_lease: Option<SessionLease>,
    pub(crate) client_session_caps: ClientSessionCapabilities,
}

/// Spawns a dedicated background worker task for one ACP session.
pub(crate) fn spawn_session_worker(init: SessionWorkerInit) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let worker = SessionWorker {
        session_id: init.session_id,
        session: init.session,
        messages: init.messages,
        permission_rx: init.permission_rx,
        cumulative_usage: Usage::default(),
        cumulative_cost_usd: None,
        latest_context_tokens: 0,
        needs_title_update: init.needs_title_update,
        command_catalog: init.command_catalog,
        prompt_queue: VecDeque::new(),
        cmd_tx: cmd_tx.downgrade(),
        cmd_rx,
        session_cancel: CancellationToken::new(),
        in_flight_commands: Arc::new(InFlightCommandRegistry::default()),
        writer: init.writer,
        permissions: init.permissions,
        session_store: init.session_store,
        _session_lease: init.session_lease,
        client_session_caps: init.client_session_caps,
    };
    let join = tokio::spawn(worker.run());
    SessionHandle { cmd_tx, join }
}

pub(crate) struct InFlightToolCall {
    pub(crate) title: String,
    pub(crate) arguments: Value,
}

pub(crate) struct ToolCallStartInput<'a> {
    pub(crate) call_id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) summary: Option<&'a str>,
    pub(crate) arguments: Value,
}

struct ToolCallStart<'a> {
    call_id: &'a str,
    name: &'a str,
    kind: &'a str,
    title: &'a str,
    arguments: Value,
    locations: Vec<Value>,
}

struct SessionWorker {
    session_id: String,
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    cumulative_usage: Usage,
    cumulative_cost_usd: Option<f64>,
    latest_context_tokens: u64,
    needs_title_update: bool,
    command_catalog: HeadlessCommandCatalog,
    prompt_queue: VecDeque<QueuedWork>,
    cmd_tx: mpsc::WeakUnboundedSender<SessionCommand>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    session_cancel: CancellationToken,
    in_flight_commands: Arc<InFlightCommandRegistry>,
    writer: OutboundWriter,
    permissions: Arc<PendingPermissionRegistry>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    _session_lease: Option<SessionLease>,
    client_session_caps: ClientSessionCapabilities,
}

impl SessionWorker {
    async fn run(mut self) {
        let output_closed = self.writer.closed_token();
        loop {
            if self.writer.is_closed() || self.drain_ready_commands().await {
                break;
            }
            if let Some(work) = self.prompt_queue.pop_front() {
                let should_exit = match work {
                    QueuedWork::Prompt(queued) => self.run_prompt(queued).await,
                    QueuedWork::Compact { id, focus } => self.run_compact(id, focus).await,
                };
                if should_exit {
                    break;
                }
                continue;
            }

            let cmd = tokio::select! {
                biased;
                () = output_closed.cancelled() => break,
                Some(pending) = self.permission_rx.recv() => {
                    match self.send_permission_request(pending).await {
                        PermissionSendStatus::Closed => break,
                        PermissionSendStatus::Written(Some(req_id)) => {
                            self.permissions.mark_session_scoped(&req_id, &self.session_id);
                        }
                        PermissionSendStatus::Written(None) => {}
                    }
                    continue;
                }
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(cmd) => cmd,
                    None => break,
                },
            };

            if self.handle_idle_command(cmd).await {
                break;
            }
        }

        self.session_cancel.cancel();
        self.permissions.deny_for_session(&self.session_id);
        while let Ok(stale) = self.permission_rx.try_recv() {
            stale.respond(PermissionDecision::Deny);
        }
    }

    /// Drains immediately ready commands before starting the next queued prompt.
    async fn drain_ready_commands(&mut self) -> bool {
        loop {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => {
                    if self.handle_idle_command(cmd).await {
                        return true;
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return false,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return true,
            }
        }
    }

    /// Processes a command while no prompt stream is active, returning `true` when the worker must exit.
    async fn handle_idle_command(&mut self, cmd: SessionCommand) -> bool {
        match cmd {
            SessionCommand::Prompt(queued) => self.handle_prompt_submission_idle(queued).await,

            SessionCommand::EnqueuePrompt { queued, cancel } => {
                self.handle_enqueue_prompt(queued, &cancel).await == WriteStatus::Closed
            }

            SessionCommand::Steer { id, .. } => {
                let session_id = &self.session_id;
                let msg = format!("session `{session_id}` has no active prompt to steer");
                self.send_error(id, RpcError::invalid_request(msg)).await == WriteStatus::Closed
            }

            SessionCommand::SetMode { id, mode_id } => {
                self.handle_set_mode(id, &mode_id).await == WriteStatus::Closed
            }

            SessionCommand::SetConfigOption {
                id,
                config_id,
                value,
            } => self.handle_set_config_option(id, &config_id, &value).await == WriteStatus::Closed,

            SessionCommand::RefreshCommands => self.refresh_commands().await == WriteStatus::Closed,

            SessionCommand::CancelSession { id } => {
                self.in_flight_commands.cancel_all();
                self.permissions.deny_for_session(&self.session_id);
                if let Some(id) = id
                    && self.send_result(id, json!({})).await == WriteStatus::Closed
                {
                    return true;
                }
                self.cancel_queued_prompts().await == WriteStatus::Closed
            }

            SessionCommand::CancelRequest { target_id } => {
                if self.in_flight_commands.cancel_request(&target_id) {
                    return self.writer.is_closed();
                }
                self.cancel_queued_prompt_by_id(&target_id).await == WriteStatus::Closed
            }

            SessionCommand::Close { id } => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                self.session.agent().run_session_end_hooks().await;
                if let Some(id) = id {
                    _ = self.send_result(id, json!({})).await;
                }
                true
            }

            SessionCommand::Shutdown => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                true
            }
        }
    }

    /// Executes one queued prompt turn and returns `true` when the worker must exit.
    async fn run_prompt(&mut self, queued: QueuedPrompt) -> bool {
        let QueuedPrompt { id, user_message } = queued;
        let pre_turn_len = self.messages.len();
        let mut turn_messages = Vec::with_capacity(pre_turn_len + 1);
        turn_messages.extend(self.messages.iter().cloned());
        turn_messages.push(user_message.clone());

        let cancel = CancellationToken::new();
        let (steering_tx, steering_rx) = steering_channel();
        let session_end_count_before = self.session.agent().session_end_hook_count();
        self.session.activate();
        let tools = Arc::clone(self.session.agent().tools());
        let stream = self.session.agent().run(
            turn_messages,
            RunOptions::default()
                .with_cancel(cancel.clone())
                .with_steering(steering_rx),
        );

        let outcome = self
            .drive_prompt_stream(id.as_ref(), &tools, stream, cancel, steering_tx)
            .await;

        if self.in_flight_commands.is_empty() {
            while let Ok(stale) = self.permission_rx.try_recv() {
                stale.respond(PermissionDecision::Deny);
            }
        }

        match outcome {
            PromptOutcome::Error {
                message,
                compacted,
                saw_steering_injected,
                saw_assistant_output,
            } => {
                if compacted || saw_steering_injected {
                    self.reload_session_messages(user_message);
                } else if saw_assistant_output {
                    self.persist_submitted_user_message(user_message);
                }
                let status = self.send_error(id, RpcError::internal_error(message)).await;
                status == WriteStatus::Closed
            }

            PromptOutcome::Done(done) => {
                self.finish_prompt_turn(
                    id,
                    pre_turn_len,
                    session_end_count_before,
                    user_message,
                    done,
                )
                .await
            }
        }
    }

    async fn drive_prompt_stream(
        &mut self,
        prompt_id: Option<&Value>,
        tools: &ToolRegistry,
        mut stream: AgentEventStream,
        cancel: CancellationToken,
        steering_tx: ox_core::agent::SteeringSender,
    ) -> PromptOutcome {
        let mut active_perm_ids: HashSet<String> = HashSet::new();
        let config = self.session.agent().config();
        let mut state = ActiveTurnState {
            context_window: config.context_window,
            pricing: config.pricing,
            ..ActiveTurnState::default()
        };
        let output_closed = self.writer.closed_token();

        let control = loop {
            tokio::select! {
                biased;

                () = output_closed.cancelled() => {
                    break WorkerControl::OutputClosed;
                }

                event = stream.next() => {
                    match self
                        .handle_stream_event(event, tools, &mut active_perm_ids, &mut state)
                        .await
                    {
                        StreamStep::Continue => {}
                        StreamStep::Finish(outcome) => return outcome,
                        StreamStep::Stop(control) => break control,
                    }
                }

                Some(pending) = self.permission_rx.recv() => {
                    let is_prompt_owned = pending.tool_call_id.is_some();
                    match self.send_permission_request(pending).await {
                        PermissionSendStatus::Closed => break WorkerControl::OutputClosed,
                        PermissionSendStatus::Written(Some(req_id)) => {
                            if is_prompt_owned {
                                active_perm_ids.insert(req_id);
                            } else {
                                self.permissions.mark_session_scoped(&req_id, &self.session_id);
                            }
                        }
                        PermissionSendStatus::Written(None) => {}
                    }
                }

                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break WorkerControl::Shutdown;
                    };
                    if let Some(control) = self
                        .handle_in_flight_command(cmd, prompt_id, Some(&steering_tx))
                        .await
                    {
                        break control;
                    }
                }
            }
        };

        self.cancel_and_drain(&cancel, &mut active_perm_ids, &mut stream, state, control)
            .await
    }

    async fn cancel_and_drain(
        &mut self,
        cancel: &CancellationToken,
        active_perm_ids: &mut HashSet<String>,
        stream: &mut AgentEventStream,
        mut state: ActiveTurnState,
        control: WorkerControl,
    ) -> PromptOutcome {
        deny_active_permissions(&self.permissions, active_perm_ids);
        cancel.cancel();

        let mut final_messages = None;
        let mut prompt_rejected = false;
        let drain_result = tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, async {
            loop {
                tokio::select! {
                    biased;

                    event = stream.next() => {
                        match event {
                            Some(AgentEvent::Done { messages, .. }) => {
                                final_messages = Some(messages);
                                break;
                            }
                            Some(AgentEvent::Compacted { .. }) => {
                                state.compacted = true;
                            }
                            Some(AgentEvent::SteeringInjected { .. }) => {
                                state.saw_steering_injected = true;
                            }
                            Some(AgentEvent::PromptRejected { .. }) => {
                                prompt_rejected = true;
                                break;
                            }
                            Some(AgentEvent::Error(_)) | None => break,
                            Some(_) => {}
                        }
                    }

                    Some(pending) = self.permission_rx.recv() => {
                        if pending.tool_call_id.is_some() || self.in_flight_commands.is_empty() {
                            pending.respond(PermissionDecision::Deny);
                        } else if let PermissionSendStatus::Written(Some(req_id)) =
                            self.send_permission_request(pending).await
                        {
                            self.permissions.mark_session_scoped(&req_id, &self.session_id);
                        }
                    }
                }
            }
        })
        .await;

        if drain_result.is_err() {
            tracing::debug!("timed out draining agent stream after cancellation");
        }

        PromptOutcome::Done(CompletedPromptTurn {
            stop_reason: "cancelled",
            final_messages,
            turn_usage: state.turn_usage,
            compacted: state.compacted,
            saw_steering_injected: state.saw_steering_injected,
            prompt_rejected,
            control,
        })
    }

    async fn handle_stream_event(
        &mut self,
        event: Option<AgentEvent>,
        tools: &ToolRegistry,
        active_perm_ids: &mut HashSet<String>,
        state: &mut ActiveTurnState,
    ) -> StreamStep {
        let Some(event) = event else {
            deny_active_permissions(&self.permissions, active_perm_ids);
            return StreamStep::Finish(PromptOutcome::Done(CompletedPromptTurn {
                stop_reason: "end_turn",
                final_messages: None,
                turn_usage: state.turn_usage,
                compacted: state.compacted,
                saw_steering_injected: state.saw_steering_injected,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            }));
        };

        match event {
            AgentEvent::Done {
                reason, messages, ..
            } => {
                deny_active_permissions(&self.permissions, active_perm_ids);
                StreamStep::Finish(PromptOutcome::Done(CompletedPromptTurn {
                    stop_reason: map_stop_reason(&reason),
                    final_messages: Some(messages),
                    turn_usage: state.turn_usage,
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    prompt_rejected: false,
                    control: WorkerControl::Continue,
                }))
            }

            AgentEvent::PromptRejected { reason } => {
                deny_active_permissions(&self.permissions, active_perm_ids);
                StreamStep::Finish(PromptOutcome::Error {
                    message: format!("Blocked by hook: {reason}"),
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    saw_assistant_output: state.saw_assistant_output,
                })
            }

            AgentEvent::Error(message) => {
                deny_active_permissions(&self.permissions, active_perm_ids);
                StreamStep::Finish(PromptOutcome::Error {
                    message,
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    saw_assistant_output: state.saw_assistant_output,
                })
            }

            AgentEvent::TurnUsage(usage) => {
                *state.turn_usage.get_or_insert_default() += usage;
                if self
                    .write_usage_update(usage, state.context_window, state.pricing)
                    .await
                    == WriteStatus::Closed
                {
                    StreamStep::Stop(WorkerControl::OutputClosed)
                } else {
                    StreamStep::Continue
                }
            }

            other => {
                state.compacted |= matches!(other, AgentEvent::Compacted { .. });
                state.saw_steering_injected |= matches!(other, AgentEvent::SteeringInjected { .. });
                state.saw_assistant_output |= is_assistant_output(&other);
                if self
                    .write_agent_update(tools, &mut state.tool_calls, other)
                    .await
                    == WriteStatus::Closed
                {
                    StreamStep::Stop(WorkerControl::OutputClosed)
                } else {
                    StreamStep::Continue
                }
            }
        }
    }

    async fn handle_in_flight_command(
        &mut self,
        cmd: SessionCommand,
        active_id: Option<&Value>,
        steering_tx: Option<&SteeringSender>,
    ) -> Option<WorkerControl> {
        match cmd {
            SessionCommand::Prompt(queued) => {
                (self.handle_prompt_submission_in_flight(queued).await == WriteStatus::Closed)
                    .then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::EnqueuePrompt { queued, cancel } => {
                (self.handle_enqueue_prompt(queued, &cancel).await == WriteStatus::Closed)
                    .then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::Steer { id, message, mode } => {
                let status = match steering_tx {
                    Some(tx) if tx.send(message, mode).is_ok() => match id {
                        Some(id) => self.send_result(id, json!({})).await,
                        None => self.write_status(),
                    },
                    Some(_) => {
                        let session_id = &self.session_id;
                        let msg = format!(
                            "session `{session_id}` prompt is no longer accepting steering"
                        );
                        self.send_error(id, RpcError::invalid_request(msg)).await
                    }
                    None => {
                        let session_id = &self.session_id;
                        let msg = format!("session `{session_id}` has no active prompt to steer");
                        self.send_error(id, RpcError::invalid_request(msg)).await
                    }
                };
                (status == WriteStatus::Closed).then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::SetMode { id, mode_id } => (self.handle_set_mode(id, &mode_id).await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::SetConfigOption {
                id,
                config_id,
                value,
            } => (self.handle_set_config_option(id, &config_id, &value).await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::RefreshCommands => (self.refresh_commands().await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::CancelSession { id } => {
                if let Some(cancel_id) = id
                    && self.send_result(cancel_id, json!({})).await == WriteStatus::Closed
                {
                    return Some(WorkerControl::OutputClosed);
                }
                Some(WorkerControl::CancelSession)
            }

            SessionCommand::CancelRequest { target_id } => {
                if active_id == Some(&target_id) {
                    return Some(WorkerControl::CancelActivePrompt);
                }
                if self.in_flight_commands.cancel_request(&target_id) {
                    return self
                        .writer
                        .is_closed()
                        .then_some(WorkerControl::OutputClosed);
                }
                (self.cancel_queued_prompt_by_id(&target_id).await == WriteStatus::Closed)
                    .then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::Close { id } => Some(WorkerControl::Close(id)),

            SessionCommand::Shutdown => Some(WorkerControl::Shutdown),
        }
    }

    async fn finish_prompt_turn(
        &mut self,
        id: Option<Value>,
        pre_turn_len: usize,
        session_end_count_before: u64,
        user_message: Message,
        done: CompletedPromptTurn,
    ) -> bool {
        let CompletedPromptTurn {
            stop_reason,
            final_messages,
            turn_usage,
            compacted,
            saw_steering_injected,
            prompt_rejected,
            control,
        } = done;

        if let Some(updated) = final_messages {
            let persist_err = self.session_store.as_ref().and_then(|store| {
                lock_unpoisoned(store)
                    .append_turn_messages(&self.session_id, &updated, pre_turn_len, compacted)
                    .err()
            });
            if let Some(err) = persist_err {
                if stop_reason == "cancelled" || matches!(control, WorkerControl::OutputClosed) {
                    tracing::warn!(
                        session_id = %self.session_id,
                        error = %err,
                        "failed to persist ACP turn messages"
                    );
                } else {
                    if self
                        .send_error(
                            id,
                            crate::internal_error(format!(
                                "failed to persist turn messages: {err}"
                            )),
                        )
                        .await
                        == WriteStatus::Closed
                    {
                        return true;
                    }
                    return self
                        .finish_worker_control(session_end_count_before, control)
                        .await;
                }
            }
            self.maybe_update_session_title(&user_message);
            self.messages = updated;
        } else if compacted || saw_steering_injected {
            self.reload_session_messages(user_message);
        } else if !prompt_rejected {
            self.persist_submitted_user_message(user_message);
        }

        if matches!(control, WorkerControl::OutputClosed) {
            return true;
        }

        if let Some(id) = id {
            let mut result = json!({ "stopReason": stop_reason });
            if let Some(usage) = turn_usage {
                result["usage"] = build_prompt_response_usage(usage);
            }
            if self.send_result(id, result).await == WriteStatus::Closed {
                return true;
            }
        }

        self.finish_worker_control(session_end_count_before, control)
            .await
    }

    async fn finish_worker_control(
        &mut self,
        session_end_count_before: u64,
        control: WorkerControl,
    ) -> bool {
        match control {
            WorkerControl::Continue | WorkerControl::CancelActivePrompt => self.writer.is_closed(),

            WorkerControl::CancelSession => {
                self.in_flight_commands.cancel_all();
                self.permissions.deny_for_session(&self.session_id);
                self.cancel_queued_prompts().await == WriteStatus::Closed
            }

            WorkerControl::OutputClosed => {
                self.session_cancel.cancel();
                true
            }

            WorkerControl::Close(close_id) => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                if self.session.agent().session_end_hook_count() == session_end_count_before {
                    self.session.agent().run_session_end_hooks().await;
                }
                if let Some(cid) = close_id {
                    _ = self.send_result(cid, json!({})).await;
                }
                true
            }

            WorkerControl::Shutdown => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                true
            }
        }
    }

    async fn handle_enqueue_prompt(
        &mut self,
        queued: QueuedPrompt,
        cancel: &CancellationToken,
    ) -> WriteStatus {
        if cancel.is_cancelled() {
            return match queued.id {
                Some(id) => {
                    self.send_result(id, json!({ "stopReason": "cancelled" }))
                        .await
                }
                None => self.write_status(),
            };
        }
        self.prompt_queue.push_back(QueuedWork::Prompt(queued));
        self.write_status()
    }

    async fn cancel_queued_prompts(&mut self) -> WriteStatus {
        while let Some(work) = self.prompt_queue.pop_front() {
            if let Some(id) = work.into_id()
                && self
                    .send_result(id, json!({ "stopReason": "cancelled" }))
                    .await
                    == WriteStatus::Closed
            {
                return WriteStatus::Closed;
            }
        }
        self.write_status()
    }

    async fn cancel_queued_prompt_by_id(&mut self, target_id: &Value) -> WriteStatus {
        if let Some(pos) = self
            .prompt_queue
            .iter()
            .position(|work| work.id() == Some(target_id))
            && let Some(removed) = self.prompt_queue.remove(pos)
            && let Some(removed_id) = removed.into_id()
        {
            return self
                .send_result(removed_id, json!({ "stopReason": "cancelled" }))
                .await;
        }
        self.write_status()
    }

    async fn handle_set_mode(&mut self, id: Option<Value>, mode_id: &str) -> WriteStatus {
        let outcome = match apply_session_mode(self.session.agent_mut(), mode_id) {
            Ok(outcome) => outcome,
            Err(err) => return self.send_error(id, err).await,
        };
        let config_options = outcome.changed.then(|| build_config_options(&self.session));

        if let Some(config_options) = config_options {
            if self.write_current_mode_update(outcome.mode).await == WriteStatus::Closed {
                return WriteStatus::Closed;
            }
            if self.write_config_option_update(&config_options).await == WriteStatus::Closed {
                return WriteStatus::Closed;
            }
        }

        match id {
            Some(id) => self.send_result(id, json!({})).await,
            None => self.write_status(),
        }
    }

    async fn handle_set_config_option(
        &mut self,
        id: Option<Value>,
        config_id: &str,
        value: &str,
    ) -> WriteStatus {
        let outcome = match apply_config_option(&mut self.session, config_id, value) {
            Ok(outcome) => outcome,
            Err(err) => return self.send_error(id, err).await,
        };
        let config_options = build_config_options(&self.session);

        if let Some(mode) = outcome.mode_changed
            && self.write_current_mode_update(mode).await == WriteStatus::Closed
        {
            return WriteStatus::Closed;
        }
        if outcome.changed
            && self.write_config_option_update(&config_options).await == WriteStatus::Closed
        {
            return WriteStatus::Closed;
        }

        match id {
            Some(id) => {
                self.send_result(id, json!({ "configOptions": config_options }))
                    .await
            }
            None => self.write_status(),
        }
    }

    async fn handle_prompt_submission_idle(&mut self, queued: QueuedPrompt) -> bool {
        let Some(action) = self.parse_or_queue_prompt(queued).await else {
            return self.writer.is_closed();
        };

        match action {
            ParsedPromptAction::Immediate { id, action } => match action {
                HeadlessCommandAction::Doctor => self.execute_doctor_command_idle(id).await,
                immediate => {
                    self.execute_immediate_command(id, immediate).await == WriteStatus::Closed
                }
            },

            ParsedPromptAction::Plugin {
                queued,
                plugin_name,
                command_name,
                args,
            } => {
                self.execute_plugin_command_idle(queued, &plugin_name, &command_name, &args)
                    .await
            }
        }
    }

    async fn handle_prompt_submission_in_flight(&mut self, queued: QueuedPrompt) -> WriteStatus {
        let Some(action) = self.parse_or_queue_prompt(queued).await else {
            return self.write_status();
        };

        match action {
            ParsedPromptAction::Immediate { id, action } => match action {
                HeadlessCommandAction::Doctor => self.spawn_doctor_command_in_flight(id).await,
                immediate => self.execute_immediate_command(id, immediate).await,
            },

            ParsedPromptAction::Plugin {
                queued,
                plugin_name,
                command_name,
                args,
            } => {
                self.spawn_plugin_command_in_flight(queued, plugin_name, command_name, args)
                    .await
            }
        }
    }

    async fn parse_or_queue_prompt(
        &mut self,
        mut queued: QueuedPrompt,
    ) -> Option<ParsedPromptAction> {
        let parsed = leading_prompt_text(&queued.user_message)
            .and_then(|text| parse_headless_command(&self.command_catalog, text));
        let Some(parsed) = parsed else {
            self.prompt_queue.push_back(QueuedWork::Prompt(queued));
            return None;
        };

        let action = match parsed {
            Ok(action) => action,
            Err(err) => {
                _ = self.finish_command_reply(queued.id, &err).await;
                return None;
            }
        };

        match action.execution() {
            CommandExecution::Immediate => match action {
                HeadlessCommandAction::Plugin {
                    plugin_name,
                    command_name,
                    args,
                } => Some(ParsedPromptAction::Plugin {
                    queued,
                    plugin_name,
                    command_name,
                    args,
                }),

                immediate => Some(ParsedPromptAction::Immediate {
                    id: queued.id,
                    action: immediate,
                }),
            },

            CommandExecution::Queued => match action {
                HeadlessCommandAction::Compact { focus } => {
                    self.prompt_queue.push_back(QueuedWork::Compact {
                        id: queued.id,
                        focus,
                    });
                    None
                }

                HeadlessCommandAction::Skill { name, args } => {
                    match self.session.agent().skills().load_body(&name) {
                        Ok(body) => {
                            replace_leading_text(
                                &mut queued.user_message,
                                format_skill_prompt(&name, &body, &args),
                            );
                            self.prompt_queue.push_back(QueuedWork::Prompt(queued));
                        }
                        Err(err) => {
                            let msg = format!("Failed to load skill `{name}`: {err}");
                            _ = self.finish_command_reply(queued.id, &msg).await;
                        }
                    }
                    None
                }

                _ => unreachable!("only Compact and Skill are queued actions"),
            },
        }
    }

    async fn execute_doctor_command_idle(&mut self, id: Option<Value>) -> bool {
        let Some(runner) = self.session.doctor_runner().cloned() else {
            return self
                .finish_command_reply(id, DOCTOR_UNAVAILABLE_MESSAGE)
                .await
                == WriteStatus::Closed;
        };
        let result = match self
            .await_idle_command_future(id.as_ref(), None, runner.run())
            .await
        {
            IdleFutureOutcome::Completed(result) => result,
            IdleFutureOutcome::Interrupted { should_exit } => return should_exit,
        };
        let reply = match result {
            Ok(report) => format_doctor_report_markdown(&report),
            Err(err) => format_doctor_failed(err),
        };
        self.finish_command_reply(id, &reply).await == WriteStatus::Closed
    }

    async fn spawn_doctor_command_in_flight(&mut self, id: Option<Value>) -> WriteStatus {
        let Some(runner) = self.session.doctor_runner().cloned() else {
            return self
                .finish_command_reply(id, DOCTOR_UNAVAILABLE_MESSAGE)
                .await;
        };
        let writer = self.writer.clone();
        let session_id = self.session_id.clone();
        let task_cancel = self.session_cancel.child_token();
        let guard = self
            .in_flight_commands
            .register(id.clone(), task_cancel.clone());
        tokio::spawn(async move {
            let _guard = guard;
            tokio::select! {
                biased;

                () = task_cancel.cancelled() => {
                    if let Some(id) = id {
                        _ = send_cancelled_result_with_writer(&writer, &session_id, id).await;
                    }
                }

                result = runner.run() => {
                    let reply = match result {
                        Ok(report) => format_doctor_report_markdown(&report),
                        Err(err) => format_doctor_failed(err),
                    };
                    _ = finish_command_reply_with_writer(&writer, &session_id, id, &reply).await;
                }
            }
        });
        self.write_status()
    }

    async fn await_idle_command_future<T, F>(
        &mut self,
        request_id: Option<&Value>,
        cancel: Option<&CancellationToken>,
        future: F,
    ) -> IdleFutureOutcome<T>
    where
        F: std::future::Future<Output = T>,
    {
        let session_end_count_before = self.session.agent().session_end_hook_count();
        let output_closed = self.writer.closed_token();
        tokio::pin!(future);

        let control = loop {
            tokio::select! {
                biased;

                () = output_closed.cancelled() => {
                    break WorkerControl::OutputClosed;
                }

                output = &mut future => {
                    return IdleFutureOutcome::Completed(output);
                }

                Some(pending) = self.permission_rx.recv() => {
                    match self.send_permission_request(pending).await {
                        PermissionSendStatus::Closed => break WorkerControl::OutputClosed,
                        PermissionSendStatus::Written(Some(req_id)) => {
                            self.permissions.mark_session_scoped(&req_id, &self.session_id);
                        }
                        PermissionSendStatus::Written(None) => {}
                    }
                }

                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break WorkerControl::Shutdown;
                    };
                    if let Some(ctrl) = self.handle_in_flight_command(cmd, request_id, None).await {
                        break ctrl;
                    }
                }
            }
        };

        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if matches!(control, WorkerControl::OutputClosed) {
            self.session_cancel.cancel();
            return IdleFutureOutcome::Interrupted { should_exit: true };
        }
        if let Some(id) = request_id.cloned()
            && self
                .send_result(id, json!({ "stopReason": "cancelled" }))
                .await
                == WriteStatus::Closed
        {
            return IdleFutureOutcome::Interrupted { should_exit: true };
        }
        let should_exit = self
            .finish_worker_control(session_end_count_before, control)
            .await;
        IdleFutureOutcome::Interrupted { should_exit }
    }

    async fn execute_immediate_command(
        &mut self,
        id: Option<Value>,
        action: HeadlessCommandAction,
    ) -> WriteStatus {
        match action {
            HeadlessCommandAction::Context => {
                let snapshot = self.session_context_snapshot();
                let markdown = format_context_breakdown_markdown(&snapshot);
                self.finish_command_reply(id, &markdown).await
            }

            HeadlessCommandAction::Mode(None) => {
                let reply = format_mode_status(&self.session);
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Mode(Some(mode)) => {
                let outcome = match apply_session_mode(self.session.agent_mut(), mode.as_str()) {
                    Ok(outcome) => outcome,
                    Err(err) => return self.finish_command_reply(id, &err.message).await,
                };
                if outcome.changed
                    && self.write_mode_and_config_updates(outcome.mode).await == WriteStatus::Closed
                {
                    return WriteStatus::Closed;
                }
                let mode_str = outcome.mode.as_str();
                let reply = format!("Session mode set to `{mode_str}`.");
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Model(None) => {
                let reply = format_model_status(&self.session);
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Model(Some(target)) => {
                let outcome = match apply_config_option(&mut self.session, CONFIG_ID_MODEL, &target)
                {
                    Ok(outcome) => outcome,
                    Err(err) => return self.finish_command_reply(id, &err.message).await,
                };
                if outcome.changed {
                    let config_options = build_config_options(&self.session);
                    if self.write_config_option_update(&config_options).await == WriteStatus::Closed
                    {
                        return WriteStatus::Closed;
                    }
                }
                let active = self
                    .session
                    .active_model_key()
                    .unwrap_or_else(|| self.session.agent().config().model.as_str());
                let reply = format!("Active model set to `{active}`.");
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Effort(None) => {
                let reply = format_effort_status(&self.session);
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Effort(Some(level)) => {
                let outcome =
                    match apply_config_option(&mut self.session, CONFIG_ID_THOUGHT_LEVEL, &level) {
                        Ok(outcome) => outcome,
                        Err(err) => return self.finish_command_reply(id, &err.message).await,
                    };
                if outcome.changed {
                    let config_options = build_config_options(&self.session);
                    if self.write_config_option_update(&config_options).await == WriteStatus::Closed
                    {
                        return WriteStatus::Closed;
                    }
                }
                let current = self.session.agent().config().reasoning_effort.map_or_else(
                    || THOUGHT_LEVEL_DEFAULT.to_owned(),
                    |effort| effort.to_string(),
                );
                let reply = format!("Reasoning effort set to `{current}`.");
                self.finish_command_reply(id, &reply).await
            }

            HeadlessCommandAction::Compact { .. }
            | HeadlessCommandAction::Doctor
            | HeadlessCommandAction::Skill { .. }
            | HeadlessCommandAction::Plugin { .. } => {
                unreachable!(
                    "non-immediate or async actions are routed before execute_immediate_command"
                )
            }
        }
    }

    async fn execute_plugin_command_idle(
        &mut self,
        mut queued: QueuedPrompt,
        plugin_name: &str,
        command_name: &str,
        args: &str,
    ) -> bool {
        let Some(client) = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(plugin_name))
            .cloned()
        else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self.finish_command_reply(queued.id, &msg).await == WriteStatus::Closed;
        };

        let snapshot = self.session_context_snapshot();
        let ctx = build_plugin_command_context(&self.session, &self.session_id, snapshot);
        let trusted = self.session.agent().trusted();
        let result = match self
            .await_idle_command_future(
                queued.id.as_ref(),
                None,
                client.invoke_command(command_name, args, &ctx, trusted),
            )
            .await
        {
            IdleFutureOutcome::Completed(result) => result,
            IdleFutureOutcome::Interrupted { should_exit } => return should_exit,
        };
        match result {
            Ok(output) => match output.mode {
                PluginCommandOutputMode::Markdown | PluginCommandOutputMode::System => {
                    self.finish_command_reply(queued.id, &output.content).await
                        == WriteStatus::Closed
                }

                PluginCommandOutputMode::Prompt => {
                    replace_leading_text(&mut queued.user_message, output.content);
                    self.prompt_queue.push_back(QueuedWork::Prompt(queued));
                    self.writer.is_closed()
                }
            },

            Err(err) => {
                let msg = format!("Plugin command `/{plugin_name}:{command_name}` failed: {err}");
                self.finish_command_reply(queued.id, &msg).await == WriteStatus::Closed
            }
        }
    }

    async fn spawn_plugin_command_in_flight(
        &mut self,
        mut queued: QueuedPrompt,
        plugin_name: String,
        command_name: String,
        args: String,
    ) -> WriteStatus {
        let Some(client) = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(&plugin_name))
            .cloned()
        else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self.finish_command_reply(queued.id, &msg).await;
        };

        let snapshot = self.session_context_snapshot();
        let ctx = build_plugin_command_context(&self.session, &self.session_id, snapshot);
        let trusted = self.session.agent().trusted();
        let writer = self.writer.clone();
        let session_id = self.session_id.clone();
        let cmd_tx = self.cmd_tx.clone();
        let task_cancel = self.session_cancel.child_token();
        let guard = self
            .in_flight_commands
            .register(queued.id.clone(), task_cancel.clone());
        tokio::spawn(async move {
            let _guard = guard;
            let result = tokio::select! {
                biased;

                () = task_cancel.cancelled() => {
                    if let Some(id) = queued.id {
                        _ = send_cancelled_result_with_writer(&writer, &session_id, id).await;
                    }
                    return;
                }

                result = client.invoke_command(&command_name, &args, &ctx, trusted) => result,
            };
            match result {
                Ok(output) => match output.mode {
                    PluginCommandOutputMode::Markdown | PluginCommandOutputMode::System => {
                        _ = finish_command_reply_with_writer(
                            &writer,
                            &session_id,
                            queued.id,
                            &output.content,
                        )
                        .await;
                    }

                    PluginCommandOutputMode::Prompt => {
                        if task_cancel.is_cancelled() {
                            if let Some(id) = queued.id {
                                _ = send_cancelled_result_with_writer(&writer, &session_id, id)
                                    .await;
                            }
                            return;
                        }
                        replace_leading_text(&mut queued.user_message, output.content);
                        let unsent = match cmd_tx.upgrade() {
                            Some(tx) => match tx.send(SessionCommand::EnqueuePrompt {
                                queued,
                                cancel: task_cancel.clone(),
                            }) {
                                Ok(()) => None,
                                Err(mpsc::error::SendError(SessionCommand::EnqueuePrompt {
                                    queued,
                                    ..
                                })) => Some(queued.id),
                                Err(_) => unreachable!("only EnqueuePrompt is sent here"),
                            },
                            None => Some(queued.id),
                        };
                        if let Some(Some(id)) = unsent {
                            _ = send_cancelled_result_with_writer(&writer, &session_id, id).await;
                        }
                    }
                },

                Err(err) => {
                    let msg =
                        format!("Plugin command `/{plugin_name}:{command_name}` failed: {err}");
                    _ = finish_command_reply_with_writer(&writer, &session_id, queued.id, &msg)
                        .await;
                }
            }
        });
        self.write_status()
    }

    async fn run_compact(&mut self, id: Option<Value>, focus: Option<String>) -> bool {
        let cancel = CancellationToken::new();
        let compact_fut = self.session.agent().compact_detached(
            self.messages.clone(),
            CompactionTrigger::Manual,
            focus,
            cancel.clone(),
        );
        match self
            .await_idle_command_future(id.as_ref(), Some(&cancel), compact_fut)
            .await
        {
            IdleFutureOutcome::Completed(outcome) => self.finish_compact(id, outcome).await,
            IdleFutureOutcome::Interrupted { should_exit } => should_exit,
        }
    }

    async fn finish_compact(
        &mut self,
        id: Option<Value>,
        outcome: Option<Result<PreparedCompaction, CompactionError>>,
    ) -> bool {
        let Some(prepared) = outcome else {
            return match id {
                Some(id) => {
                    self.send_result(id, json!({ "stopReason": "cancelled" }))
                        .await
                        == WriteStatus::Closed
                }
                None => self.writer.is_closed(),
            };
        };

        let result = prepared.and_then(|prepared| {
            self.session
                .agent_mut()
                .commit_compaction(prepared, &mut self.messages)
        });
        match result {
            Ok(outcome) => {
                self.latest_context_tokens = 0;
                let summary_chars = outcome.summary.chars().count();
                let before = outcome.before_messages;
                let after = outcome.after_messages;
                if self
                    .write_compacted(before, after, summary_chars, CompactionTrigger::Manual)
                    .await
                    == WriteStatus::Closed
                {
                    return true;
                }
                let msg = format!(
                    "Compacted conversation: {before} -> {after} messages ({summary_chars} chars summary)."
                );
                self.finish_command_reply(id, &msg).await == WriteStatus::Closed
            }

            Err(CompactionError::NothingToCompact) => {
                let keep_recent_tokens =
                    self.session.agent().config().compaction.keep_recent_tokens;
                let msg = format_nothing_to_compact(keep_recent_tokens);
                self.finish_command_reply(id, &msg).await == WriteStatus::Closed
            }

            Err(err) => {
                let msg = format!("Compaction failed: {err}");
                self.finish_command_reply(id, &msg).await == WriteStatus::Closed
            }
        }
    }

    async fn refresh_commands(&mut self) -> WriteStatus {
        let (catalog, available_commands) = build_session_commands(&self.session).await;
        self.command_catalog = catalog;
        self.send_session_update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": available_commands,
        }))
        .await
    }

    fn session_context_snapshot(&self) -> SessionContextSnapshot {
        build_session_context_snapshot(
            self.session.agent(),
            &self.messages,
            self.cumulative_usage,
            self.latest_context_tokens,
            resolve_session_provider(&self.session),
            Some(self.session_id.clone()),
        )
    }

    async fn finish_command_reply(&mut self, id: Option<Value>, text: &str) -> WriteStatus {
        finish_command_reply_with_writer(&self.writer, &self.session_id, id, text).await
    }

    async fn send_permission_request(
        &mut self,
        pending: PendingAcpPermission,
    ) -> PermissionSendStatus {
        if pending.is_cancelled() {
            return PermissionSendStatus::Written(None);
        }
        if let Some(cached) = pending.lookup_cached() {
            pending.respond(cached);
            return PermissionSendStatus::Written(None);
        }

        let workdir = self.session.agent().workdir();
        let title = format_tool_title(&pending.tool_name, pending.summary.as_deref());
        let kind = classify_tool_kind(&pending.tool_name, pending.read_only);
        let locations = extract_tool_locations(&pending.arguments, workdir);
        let offered_options =
            permission_options_for(&pending.tool_name, pending.cache_target.is_cacheable());
        let explicit_tool_call_id = pending.tool_call_id.clone();
        let arguments = pending.arguments.clone();
        let reason = pending
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let req_id = self.permissions.register(pending, offered_options);
        let tool_call_id = explicit_tool_call_id.unwrap_or_else(|| req_id.clone());

        let mut tool_call = json!({
            "toolCallId": tool_call_id,
            "title": title,
            "kind": kind,
            "status": "pending",
            "rawInput": arguments,
        });
        if !locations.is_empty() {
            tool_call["locations"] = Value::Array(locations);
        }
        if let Some(reason) = reason {
            tool_call["content"] = json!([{
                "type": "content",
                "content": { "type": "text", "text": reason },
            }]);
        }

        let rpc_req = RpcRequest::new(
            req_id.clone(),
            "session/request_permission",
            json!({
                "sessionId": self.session_id,
                "toolCall": tool_call,
                "options": offered_options,
            }),
        );

        let status = match self.writer.send_request(&rpc_req).await {
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize ACP permission request"
                );
                WriteStatus::Closed
            }
        };
        if status == WriteStatus::Closed {
            if let Some(pending) = self.permissions.take(&req_id) {
                pending.respond(PermissionDecision::Deny);
            }
            return PermissionSendStatus::Closed;
        }
        PermissionSendStatus::Written(Some(req_id))
    }

    async fn write_usage_update(
        &mut self,
        usage: Usage,
        context_window: Option<u64>,
        pricing: Option<ModelPricing>,
    ) -> WriteStatus {
        self.cumulative_usage += usage;
        self.latest_context_tokens = usage.context_fill();
        if let Some(turn_cost) = pricing.and_then(|rates| rates.estimate_cost_usd(&usage)) {
            let total = ((self.cumulative_cost_usd.unwrap_or(0.0) + turn_cost) * 1_000_000.0)
                .round()
                / 1_000_000.0;
            self.cumulative_cost_usd = Some(total);
        }
        let update = build_usage_update(usage, context_window, self.cumulative_cost_usd);
        self.send_session_update(update).await
    }

    async fn write_agent_update(
        &mut self,
        tools: &ToolRegistry,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        event: AgentEvent,
    ) -> WriteStatus {
        match event {
            AgentEvent::TextDelta(text) => {
                write_text_chunk(&self.writer, &self.session_id, "agent_message_chunk", &text).await
            }

            AgentEvent::ThinkingDelta(text) => {
                write_text_chunk(&self.writer, &self.session_id, "agent_thought_chunk", &text).await
            }

            AgentEvent::ToolCallStart {
                id,
                name,
                arguments,
                summary,
            } => {
                let workdir = self.session.agent().workdir();
                record_and_write_tool_call_start(
                    &self.writer,
                    &self.session_id,
                    tools,
                    workdir,
                    tool_calls,
                    ToolCallStartInput {
                        call_id: &id,
                        name: &name,
                        summary: summary.as_deref(),
                        arguments,
                    },
                )
                .await
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
                display,
            } => {
                let in_flight = tool_calls.remove(&call_id);
                let title = in_flight
                    .as_ref()
                    .map_or_else(|| format_tool_title(&name, None), |t| t.title.clone());
                let workdir = self.session.agent().workdir();
                let update = build_tool_result_updates(
                    in_flight.as_ref().map(|t| &t.arguments),
                    &content,
                    is_error,
                    display,
                    workdir,
                );
                write_tool_call_result(
                    &self.writer,
                    &self.session_id,
                    &call_id,
                    &title,
                    &content,
                    is_error,
                    update,
                )
                .await
            }

            AgentEvent::SteeringInjected { message, mode, .. } => {
                self.write_steering_injected(&message, mode).await
            }

            AgentEvent::SteeringRejected { reason } => self.write_steering_rejected(&reason).await,

            AgentEvent::Compacting {
                attempt,
                max_attempts,
            } => self.write_compacting(attempt, max_attempts).await,

            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
                ..
            } => {
                self.latest_context_tokens = 0;
                self.session.agent_mut().refresh_system_prompt();
                self.write_compacted(before_messages, after_messages, summary_chars, trigger)
                    .await
            }

            AgentEvent::CompactionFailed { error, attempts } => {
                self.write_compaction_failed(&error, attempts).await
            }

            AgentEvent::CompactionWarning(warning) => self.write_compaction_warning(&warning).await,

            AgentEvent::SessionModeChanged(mode) => self.write_mode_and_config_updates(mode).await,

            AgentEvent::TurnUsage(_)
            | AgentEvent::Done { .. }
            | AgentEvent::PromptRejected { .. }
            | AgentEvent::Error(_) => WriteStatus::Written,
        }
    }

    async fn write_steering_injected(
        &mut self,
        message: &Message,
        mode: SteeringMode,
    ) -> WriteStatus {
        let mode_str = match mode {
            SteeringMode::Queue => "queue",
            SteeringMode::Interrupt => "interrupt",
        };
        let content: Vec<Value> = message
            .content
            .iter()
            .filter_map(encode_user_content_block)
            .collect();
        self.send_session_update(json!({
            "sessionUpdate": "steering_injected",
            "mode": mode_str,
            "content": content,
        }))
        .await
    }

    async fn write_warning_notice(
        &mut self,
        notice_message: &str,
        fallback_text: &str,
    ) -> WriteStatus {
        if self.client_session_caps.notices {
            self.send_session_update(json!({
                "sessionUpdate": "notice",
                "level": "warning",
                "message": notice_message,
            }))
            .await
        } else {
            write_text_chunk(
                &self.writer,
                &self.session_id,
                "agent_thought_chunk",
                fallback_text,
            )
            .await
        }
    }

    async fn write_steering_rejected(&mut self, reason: &str) -> WriteStatus {
        let message = format!("Blocked by hook: {reason}");
        self.write_warning_notice(&message, &message).await
    }

    async fn write_compacting(&mut self, attempt: u32, max_attempts: u32) -> WriteStatus {
        if self.client_session_caps.compaction {
            self.send_session_update(json!({
                "sessionUpdate": "compaction_update",
                "status": "in_progress",
                "attempt": attempt,
                "maxAttempts": max_attempts,
            }))
            .await
        } else {
            write_text_chunk(
                &self.writer,
                &self.session_id,
                "agent_thought_chunk",
                &format!(
                    "[compaction] Compacting conversation (attempt {attempt}/{max_attempts})..."
                ),
            )
            .await
        }
    }

    async fn write_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger: CompactionTrigger,
    ) -> WriteStatus {
        if self.client_session_caps.compaction {
            self.send_session_update(json!({
                "sessionUpdate": "compaction_update",
                "status": "completed",
                "beforeMessages": before_messages,
                "afterMessages": after_messages,
                "summaryChars": summary_chars,
                "trigger": trigger.as_str(),
            }))
            .await
        } else {
            write_text_chunk(
                &self.writer,
                &self.session_id,
                "agent_thought_chunk",
                &format!("[compaction] Compacted {before_messages} messages to {after_messages}."),
            )
            .await
        }
    }

    async fn write_compaction_failed(&mut self, error: &str, attempts: u32) -> WriteStatus {
        if self.client_session_caps.compaction {
            self.send_session_update(json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": error,
                "attempts": attempts,
            }))
            .await
        } else {
            write_text_chunk(
                &self.writer,
                &self.session_id,
                "agent_thought_chunk",
                &format!("[compaction] Compaction failed after {attempts} attempt(s): {error}"),
            )
            .await
        }
    }

    async fn write_compaction_warning(&mut self, warning: &str) -> WriteStatus {
        self.write_warning_notice(warning, &format!("[compaction] {warning}"))
            .await
    }

    async fn write_mode_and_config_updates(&mut self, mode: SessionMode) -> WriteStatus {
        if self.write_current_mode_update(mode).await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }
        let config_options = build_config_options(&self.session);
        self.write_config_option_update(&config_options).await
    }

    async fn write_current_mode_update(&mut self, mode: SessionMode) -> WriteStatus {
        self.send_session_update(json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": mode.as_str(),
        }))
        .await
    }

    async fn write_config_option_update(
        &mut self,
        config_options: &[SessionConfigOption],
    ) -> WriteStatus {
        self.send_session_update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": config_options,
        }))
        .await
    }

    async fn send_session_update(&mut self, update: Value) -> WriteStatus {
        match self
            .writer
            .send_session_update(&self.session_id, update)
            .await
        {
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize ACP session/update"
                );
                WriteStatus::Closed
            }
        }
    }

    async fn send_result(&mut self, id: Value, result: Value) -> WriteStatus {
        match self.writer.send_result(id, result).await {
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize ACP JSON-RPC result"
                );
                WriteStatus::Closed
            }
        }
    }

    async fn send_error(&mut self, id: Option<Value>, error: RpcError) -> WriteStatus {
        match self.writer.send_error(id, error).await {
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize ACP JSON-RPC error"
                );
                WriteStatus::Closed
            }
        }
    }

    fn write_status(&self) -> WriteStatus {
        if self.writer.is_closed() {
            WriteStatus::Closed
        } else {
            WriteStatus::Written
        }
    }

    fn persist_submitted_user_message(&mut self, user_message: Message) {
        if let Some(store) = &self.session_store
            && let Err(err) = lock_unpoisoned(store).append_message(&self.session_id, &user_message)
        {
            tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "failed to persist ACP prompt message"
            );
        }
        self.maybe_update_session_title(&user_message);
        self.messages.push(user_message);
    }

    fn maybe_update_session_title(&mut self, user_message: &Message) {
        if !self.needs_title_update {
            return;
        }
        let Some(title) = derive_prompt_title(user_message) else {
            return;
        };
        if let Some(store) = &self.session_store
            && let Err(err) = lock_unpoisoned(store).update_title(&self.session_id, &title)
        {
            tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "failed to update ACP session title"
            );
        }
        self.needs_title_update = false;
    }

    fn reload_session_messages(&mut self, user_message: Message) {
        self.maybe_update_session_title(&user_message);
        let reloaded = self
            .session_store
            .as_ref()
            .map(|store| lock_unpoisoned(store).load_hydrated_active_messages(&self.session_id));
        match reloaded {
            Some(Ok(messages)) => {
                self.messages = messages;
                return;
            }
            Some(Err(err)) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "failed to reload ACP session messages after compaction or steering"
                );
            }
            None => {}
        }
        self.messages.push(user_message);
    }
}

enum PermissionSendStatus {
    Written(Option<String>),
    Closed,
}

#[derive(Default)]
struct InFlightCommandRegistry {
    next_id: AtomicU64,
    tasks: Mutex<HashMap<u64, (Option<Value>, CancellationToken)>>,
}

impl InFlightCommandRegistry {
    fn register(
        self: &Arc<Self>,
        request_id: Option<Value>,
        cancel: CancellationToken,
    ) -> InFlightCommandGuard {
        let task_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.tasks).insert(task_id, (request_id, cancel));
        InFlightCommandGuard {
            registry: Arc::clone(self),
            task_id,
        }
    }

    fn cancel_request(&self, target_id: &Value) -> bool {
        let mut tasks = lock_unpoisoned(&self.tasks);
        let matching_keys: Vec<u64> = tasks
            .iter()
            .filter_map(|(&key, (req_id, _))| (req_id.as_ref() == Some(target_id)).then_some(key))
            .collect();
        let mut cancelled = false;
        for key in matching_keys {
            if let Some((_, token)) = tasks.remove(&key) {
                token.cancel();
                cancelled = true;
            }
        }
        cancelled
    }

    fn cancel_all(&self) {
        let drained: Vec<_> = lock_unpoisoned(&self.tasks).drain().collect();
        for (_, (_, token)) in drained {
            token.cancel();
        }
    }

    fn is_empty(&self) -> bool {
        lock_unpoisoned(&self.tasks).is_empty()
    }
}

struct InFlightCommandGuard {
    registry: Arc<InFlightCommandRegistry>,
    task_id: u64,
}

impl Drop for InFlightCommandGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.registry.tasks).remove(&self.task_id);
    }
}

enum ParsedPromptAction {
    Immediate {
        id: Option<Value>,
        action: HeadlessCommandAction,
    },
    Plugin {
        queued: QueuedPrompt,
        plugin_name: String,
        command_name: String,
        args: String,
    },
}

enum IdleFutureOutcome<T> {
    Completed(T),
    Interrupted { should_exit: bool },
}

#[derive(Default)]
struct ActiveTurnState {
    tool_calls: HashMap<String, InFlightToolCall>,
    compacted: bool,
    saw_steering_injected: bool,
    saw_assistant_output: bool,
    turn_usage: Option<Usage>,
    context_window: Option<u64>,
    pricing: Option<ModelPricing>,
}

enum StreamStep {
    Continue,
    Finish(PromptOutcome),
    Stop(WorkerControl),
}

enum WorkerControl {
    Continue,
    CancelActivePrompt,
    CancelSession,
    Close(Option<Value>),
    Shutdown,
    OutputClosed,
}

struct CompletedPromptTurn {
    stop_reason: &'static str,
    final_messages: Option<Vec<Message>>,
    turn_usage: Option<Usage>,
    compacted: bool,
    saw_steering_injected: bool,
    prompt_rejected: bool,
    control: WorkerControl,
}

enum PromptOutcome {
    Done(CompletedPromptTurn),
    Error {
        message: String,
        compacted: bool,
        saw_steering_injected: bool,
        saw_assistant_output: bool,
    },
}

fn deny_active_permissions(
    permissions: &PendingPermissionRegistry,
    active_perm_ids: &mut HashSet<String>,
) {
    for req_id in active_perm_ids.drain() {
        if let Some(pending) = permissions.take(&req_id) {
            pending.respond(PermissionDecision::Deny);
        }
    }
}

async fn send_result_with_writer(
    writer: &OutboundWriter,
    session_id: &str,
    id: Value,
    result: Value,
) -> WriteStatus {
    match writer.send_result(id, result).await {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(
                session_id = %session_id,
                error = %format_args!("{err:#}"),
                "failed to serialize ACP JSON-RPC result"
            );
            WriteStatus::Closed
        }
    }
}

async fn send_cancelled_result_with_writer(
    writer: &OutboundWriter,
    session_id: &str,
    id: Value,
) -> WriteStatus {
    send_result_with_writer(writer, session_id, id, json!({ "stopReason": "cancelled" })).await
}

async fn finish_command_reply_with_writer(
    writer: &OutboundWriter,
    session_id: &str,
    id: Option<Value>,
    text: &str,
) -> WriteStatus {
    if !text.is_empty()
        && write_text_chunk(writer, session_id, "agent_message_chunk", text).await
            == WriteStatus::Closed
    {
        return WriteStatus::Closed;
    }
    match id {
        Some(id) => {
            send_result_with_writer(writer, session_id, id, json!({ "stopReason": "end_turn" }))
                .await
        }
        None => {
            if writer.is_closed() {
                WriteStatus::Closed
            } else {
                WriteStatus::Written
            }
        }
    }
}

pub(crate) async fn write_text_chunk(
    writer: &OutboundWriter,
    session_id: &str,
    session_update: &str,
    text: &str,
) -> WriteStatus {
    if text.is_empty() {
        return WriteStatus::Written;
    }
    writer
        .send_session_update(
            session_id,
            json!({
                "sessionUpdate": session_update,
                "content": { "type": "text", "text": text },
            }),
        )
        .await
        .unwrap_or(WriteStatus::Closed)
}

pub(crate) async fn record_and_write_tool_call_start(
    writer: &OutboundWriter,
    session_id: &str,
    tools: &ToolRegistry,
    workdir: &Path,
    tool_calls: &mut HashMap<String, InFlightToolCall>,
    input: ToolCallStartInput<'_>,
) -> WriteStatus {
    let kind = classify_tool_kind(input.name, tools.is_read_only(input.name));
    let title = format_tool_title(input.name, input.summary);
    let locations = extract_tool_locations(&input.arguments, workdir);
    tool_calls.insert(
        input.call_id.to_owned(),
        InFlightToolCall {
            title: title.clone(),
            arguments: input.arguments.clone(),
        },
    );
    write_tool_call_start(
        writer,
        session_id,
        ToolCallStart {
            call_id: input.call_id,
            name: input.name,
            kind,
            title: &title,
            arguments: input.arguments,
            locations,
        },
    )
    .await
}

async fn write_tool_call_start(
    writer: &OutboundWriter,
    session_id: &str,
    start: ToolCallStart<'_>,
) -> WriteStatus {
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": start.call_id,
        "kind": start.kind,
        "title": start.title,
        "name": start.name,
        "status": "in_progress",
        "rawInput": start.arguments,
    });
    if !start.locations.is_empty() {
        update["locations"] = Value::Array(start.locations);
    }
    writer
        .send_session_update(session_id, update)
        .await
        .unwrap_or(WriteStatus::Closed)
}

pub(crate) async fn write_tool_call_result(
    writer: &OutboundWriter,
    session_id: &str,
    call_id: &str,
    title: &str,
    content: &str,
    is_error: bool,
    rendered: ToolResultUpdate,
) -> WriteStatus {
    let status = if is_error { "failed" } else { "completed" };
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "title": title,
        "status": status,
        "rawOutput": content,
    });
    if !rendered.content.is_empty() {
        update["content"] = Value::Array(rendered.content);
    }
    if !rendered.locations.is_empty() {
        update["locations"] = Value::Array(rendered.locations);
    }
    writer
        .send_session_update(session_id, update)
        .await
        .unwrap_or(WriteStatus::Closed)
}

pub(crate) fn encode_user_attachment_content(
    media_type: &str,
    filename: Option<&str>,
    source: &AttachmentSource,
) -> Option<Value> {
    let AttachmentSource::Base64 { data } = source else {
        return None;
    };
    let content = if media_type.starts_with("image/") {
        json!({
            "type": "image",
            "data": data,
            "mimeType": media_type,
        })
    } else if media_type.starts_with("audio/") {
        json!({
            "type": "audio",
            "data": data,
            "mimeType": media_type,
        })
    } else {
        let name = filename
            .map(|name| name.trim_start_matches('/'))
            .filter(|name| !name.is_empty())
            .unwrap_or("attachment");
        let encoded = percent_encode_uri_path(name);
        json!({
            "type": "resource",
            "resource": {
                "uri": format!("file:///{encoded}"),
                "mimeType": media_type,
                "blob": data,
            },
        })
    };
    Some(content)
}

fn encode_user_content_block(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text { text } if !text.is_empty() => Some(json!({
            "type": "text",
            "text": text,
        })),
        ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } => encode_user_attachment_content(media_type, filename.as_deref(), source),
        _ => None,
    }
}

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn is_assistant_output(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta(text) | AgentEvent::ThinkingDelta(text) if !text.is_empty()
    ) || matches!(event, AgentEvent::ToolCallStart { .. })
}

fn derive_prompt_title(message: &Message) -> Option<String> {
    let mut normalized = String::new();
    for block in &message.content {
        if let ContentBlock::Text { text } = block {
            for word in text.split_whitespace() {
                if !normalized.is_empty() {
                    normalized.push(' ');
                }
                normalized.push_str(word);
            }
        }
    }
    if normalized.is_empty() {
        return None;
    }

    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{prefix}..."))
    } else {
        Some(prefix)
    }
}

pub(crate) fn permission_options_for(
    tool_name: &str,
    cacheable: bool,
) -> &'static [PermissionOption] {
    if tool_name == EXIT_PLAN_MODE_TOOL_NAME {
        EXIT_PLAN_MODE_OPTIONS
    } else if cacheable {
        CACHEABLE_PERMISSION_OPTIONS
    } else {
        UNCACHEABLE_PERMISSION_OPTIONS
    }
}

fn map_stop_reason(reason: &AgentStopReason) -> &'static str {
    match reason {
        AgentStopReason::Completed(StopReason::MaxTokens) => "max_tokens",
        AgentStopReason::Completed(_) => "end_turn",
        AgentStopReason::MaxTurnsReached => "max_turn_requests",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use futures_util::stream;
    use ox_core::agent::{
        AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, PermissionHandler as _,
        PermissionRequest, SteeringMessage, SteeringMode, steering_channel,
    };
    use ox_core::client::{StopReason, Usage};
    use ox_core::commands::HeadlessCommandCatalog;
    use ox_core::compaction::{CompactionError, CompactionTrigger};
    use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
    use ox_core::hooks::PermissionDecision;
    use ox_core::message::{AttachmentSource, Message};
    use ox_core::plugin::{
        HOST_METHOD_ASK_PERMISSION, HostCallback, NoopHostCallback, PluginClient, PluginCommand,
        PluginManager, PluginManifest, RpcError as PluginRpcError,
    };
    use ox_core::prompt::PromptTokenBreakdown;
    use ox_core::session::SessionStore;
    use ox_core::test_support::{
        AgentTestBuilder, ScriptedPlugin, TEST_MODEL, TEST_MODEL_ALT, TEST_PROVIDER,
    };
    use ox_core::tools::ToolRegistry;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::sync::{Notify, mpsc};

    use super::{
        ActiveTurnState, ClientSessionCapabilities, CompletedPromptTurn, InFlightCommandRegistry,
        PendingPermissionRegistry, PromptOutcome, QueuedPrompt, SessionCommand, SessionWorker,
        WorkerControl, encode_user_attachment_content,
    };
    use crate::AcpSession;
    use crate::permissions::permission_channel;
    use crate::writer::{OutboundWriter, WriteStatus};

    fn drain_outbound(rx: &mut mpsc::Receiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(line) = rx.try_recv() {
            out.push(serde_json::from_str(&line).expect("valid json-rpc line"));
        }
        out
    }

    fn make_worker(
        workdir: &std::path::Path,
        session_id: &str,
        messages: Vec<Message>,
        session_store: Option<Arc<Mutex<SessionStore>>>,
        compaction_cap: bool,
    ) -> (
        SessionWorker,
        mpsc::UnboundedSender<SessionCommand>,
        mpsc::Receiver<String>,
        Arc<PendingPermissionRegistry>,
        Arc<crate::permissions::AcpPermissionHandler>,
    ) {
        let (outbound, out_rx, _closed) = OutboundWriter::channel();
        let (perm_handler, permission_rx) = permission_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let permissions = Arc::new(PendingPermissionRegistry::new());
        let agent = AgentTestBuilder::new(workdir).build();
        let worker = SessionWorker {
            session_id: session_id.to_owned(),
            session: AcpSession::new(agent),
            messages,
            permission_rx,
            cumulative_usage: Usage::default(),
            cumulative_cost_usd: None,
            latest_context_tokens: 0,
            needs_title_update: true,
            command_catalog: HeadlessCommandCatalog::default(),
            prompt_queue: VecDeque::new(),
            cmd_tx: cmd_tx.downgrade(),
            cmd_rx,
            session_cancel: CancellationToken::new(),
            in_flight_commands: Arc::new(InFlightCommandRegistry::default()),
            writer: outbound,
            permissions: Arc::clone(&permissions),
            session_store,
            _session_lease: None,
            client_session_caps: ClientSessionCapabilities {
                compaction: compaction_cap,
                notices: false,
            },
        };
        (worker, cmd_tx, out_rx, permissions, perm_handler)
    }

    #[tokio::test]
    async fn finish_prompt_turn_and_persist_helpers_handle_store_errors() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        let (mut worker, _cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-missing", Vec::new(), Some(store), false);

        let exit = worker
            .finish_prompt_turn(
                Some(json!(1)),
                0,
                0,
                Message::user("hello"),
                CompletedPromptTurn {
                    stop_reason: "end_turn",
                    final_messages: Some(vec![Message::user("hello"), Message::assistant("hi")]),
                    turn_usage: None,
                    compacted: false,
                    saw_steering_injected: false,
                    prompt_rejected: false,
                    control: WorkerControl::Continue,
                },
            )
            .await;
        assert!(!exit);

        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(1));
        assert_eq!(lines[0]["error"]["code"], json!(-32603));
        assert!(
            lines[0]["error"]["message"]
                .as_str()
                .expect("error message")
                .contains("failed to persist turn messages")
        );

        let exit = worker
            .finish_prompt_turn(
                Some(json!(2)),
                0,
                0,
                Message::user("cancelled prompt"),
                CompletedPromptTurn {
                    stop_reason: "cancelled",
                    final_messages: Some(vec![Message::user("cancelled prompt")]),
                    turn_usage: None,
                    compacted: false,
                    saw_steering_injected: false,
                    prompt_rejected: false,
                    control: WorkerControl::Continue,
                },
            )
            .await;
        assert!(!exit);
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["result"]["stopReason"], json!("cancelled"));

        worker.persist_submitted_user_message(Message::user("fallback user"));
        assert_eq!(
            worker.messages.last(),
            Some(&Message::user("fallback user"))
        );
    }

    #[tokio::test]
    async fn finish_worker_control_close_fires_session_end_only_when_agent_did_not() {
        let dir = TempDir::new().expect("tempdir");
        let marker = dir.path().join("close_hook.log");
        let make_hooks = || {
            ox_core::hooks::HookRunner::new(vec![ox_core::hooks::HookConfig {
                event: ox_core::hooks::HookEvent::SessionEnd,
                matchers: Vec::new(),
                command: vec![
                    "sh".to_owned(),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_end.sh")
                        .to_owned(),
                    marker.display().to_string(),
                ],
                timeout_ms: Some(5_000),
                on_error: ox_core::hooks::HookErrorPolicy::default(),
            }])
        };

        let (mut worker, _cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-early-cancel", Vec::new(), None, false);
        worker.session = AcpSession::new(
            AgentTestBuilder::new(dir.path())
                .build()
                .with_hooks(make_hooks()),
        );
        let before = worker.session.agent().session_end_hook_count();

        let exit = worker
            .finish_worker_control(before, WorkerControl::Close(Some(json!(10))))
            .await;
        assert!(exit);
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "ended\n",
            "WorkerControl::Close must fire SessionEnd when Agent::run exited before running hooks"
        );
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines[0]["id"], json!(10));

        let (mut worker2, _cmd_tx2, _, _, _) =
            make_worker(dir.path(), "s-already-fired", Vec::new(), None, false);
        worker2.session = AcpSession::new(
            AgentTestBuilder::new(dir.path())
                .build()
                .with_hooks(make_hooks()),
        );
        let before2 = worker2.session.agent().session_end_hook_count();
        worker2.session.agent().run_session_end_hooks().await;

        let exit2 = worker2
            .finish_worker_control(before2, WorkerControl::Close(Some(json!(11))))
            .await;
        assert!(exit2);
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "ended\nended\n",
            "WorkerControl::Close must not double-fire SessionEnd when Agent::run already ran it"
        );
    }

    #[test]
    fn replay_attachment_percent_encodes_resource_uri() {
        let cases = [
            (
                Some("dir/my report 100% #1?v=2.pdf"),
                "file:///dir/my%20report%20100%25%20%231%3Fv%3D2.pdf",
            ),
            (Some(""), "file:///attachment"),
            (Some("///"), "file:///attachment"),
        ];

        for (filename, expected_uri) in cases {
            let content = encode_user_attachment_content(
                "application/pdf",
                filename,
                &AttachmentSource::Base64 {
                    data: "AAAA".to_owned(),
                },
            )
            .expect("encoded attachment");
            assert_eq!(content["resource"]["uri"], json!(expected_uri));
        }
    }

    #[test]
    fn reload_session_messages_replaces_cached_messages_from_store() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-1", "Test", TEST_MODEL, "/tmp")
                .expect("create session");
            guard
                .append_message("s-1", &Message::user("persisted-1"))
                .expect("append msg 1");
            guard
                .append_message("s-1", &Message::assistant("persisted-2"))
                .expect("append msg 2");
        }

        let (mut worker, _cmd_tx, _, _, _) = make_worker(
            dir.path(),
            "s-1",
            vec![Message::user("stale")],
            Some(store),
            false,
        );

        worker.reload_session_messages(Message::user("fallback"));

        assert_eq!(
            worker.messages,
            vec![
                Message::user("persisted-1"),
                Message::assistant("persisted-2")
            ]
        );
    }

    #[test]
    fn reload_session_messages_preserves_user_message_for_ephemeral_and_store_errors() {
        let dir = TempDir::new().expect("tempdir");

        let (mut ephemeral, _cmd_tx, _, _, _) = make_worker(
            dir.path(),
            "s-ephemeral",
            vec![Message::user("earlier")],
            None,
            false,
        );
        ephemeral.reload_session_messages(Message::user("prompt after compaction"));
        assert_eq!(
            ephemeral.messages,
            vec![
                Message::user("earlier"),
                Message::user("prompt after compaction")
            ]
        );
        assert!(!ephemeral.needs_title_update);

        let store = Arc::new(Mutex::new(
            SessionStore::open(dir.path().join("sessions.db")).expect("open store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-corrupt", "Corrupt", TEST_MODEL, "/tmp")
                .expect("create session");
            let dangling = Message {
                role: ox_core::message::Role::User,
                content: vec![ox_core::message::ContentBlock::Attachment {
                    media_type: "text/plain".to_owned(),
                    filename: None,
                    source: ox_core::message::AttachmentSource::BlobRef {
                        sha256: "missing-blob-hash".to_owned(),
                        size_bytes: 1,
                    },
                }],
            };
            guard
                .append_message("s-corrupt", &dangling)
                .expect("append dangling attachment message");
        }
        let (mut backed, _cmd_tx2, _, _, _) =
            make_worker(dir.path(), "s-corrupt", Vec::new(), Some(store), false);
        backed.reload_session_messages(Message::user("preserved on error"));
        assert_eq!(backed.messages, vec![Message::user("preserved on error")]);
    }

    #[tokio::test]
    async fn drive_prompt_stream_denies_only_own_pending_permissions_on_stream_termination() {
        let dir = TempDir::new().expect("tempdir");
        let cases: [(&str, Option<AgentEvent>); 3] = [
            (
                "done event",
                Some(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                }),
            ),
            ("error event", Some(AgentEvent::Error("boom".into()))),
            ("unexpected stream end", None),
        ];

        for (label, terminal_event) in cases {
            let (mut worker, _cmd_tx, mut out_rx, permissions, perm_handler) =
                make_worker(dir.path(), "s-1", Vec::new(), None, false);

            let (other_handler, mut other_rx) = permission_channel();
            let other_check = tokio::spawn(async move {
                other_handler
                    .check(&PermissionRequest {
                        tool_call_id: Some("other-call"),
                        tool_name: "bash",
                        arguments: &json!({ "command": "pwd" }),
                        summary: Some("pwd"),
                        read_only: Some(false),
                        reason: None,
                    })
                    .await
            });
            let other_pending = other_rx.recv().await.expect("other pending");
            let other_req_id =
                permissions.register(other_pending, super::CACHEABLE_PERMISSION_OPTIONS);

            let check_task = tokio::spawn(async move {
                perm_handler
                    .check(&PermissionRequest {
                        tool_call_id: Some("call-1"),
                        tool_name: "bash",
                        arguments: &json!({ "command": "ls" }),
                        summary: Some("ls"),
                        read_only: Some(false),
                        reason: Some("needs approval"),
                    })
                    .await
            });

            let (tx, rx) = mpsc::unbounded_channel();
            let emitter = tokio::spawn(async move {
                let line = out_rx.recv().await.expect("permission request line");
                let msg: Value = serde_json::from_str(&line).expect("valid json-rpc line");
                assert_eq!(
                    msg.get("method"),
                    Some(&json!("session/request_permission"))
                );
                if let Some(ev) = terminal_event {
                    _ = tx.send(ev);
                }
            });

            let agent_stream: AgentEventStream =
                Box::pin(stream::unfold(rx, |mut rx| async move {
                    let item = rx.recv().await?;
                    Some((item, rx))
                }));
            let (steering_tx, _steering_rx) = steering_channel();
            let outcome = worker
                .drive_prompt_stream(
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream,
                    CancellationToken::new(),
                    steering_tx,
                )
                .await;

            emitter.await.expect("join emitter");
            let decision = check_task.await.expect("permission check should resolve");
            assert_eq!(decision, PermissionDecision::Deny, "case `{label}`");
            match label {
                "error event" => assert!(matches!(outcome, PromptOutcome::Error { .. })),
                _ => assert!(matches!(outcome, PromptOutcome::Done(_))),
            }

            let still_pending = permissions
                .take(&other_req_id)
                .expect("other session's permission must remain registered");
            still_pending.respond(PermissionDecision::Allow);
            assert_eq!(
                other_check.await.expect("other check"),
                PermissionDecision::Allow
            );
        }
    }

    #[tokio::test]
    async fn handle_in_flight_command_steer_rejects_unavailable_prompt() {
        let dir = TempDir::new().expect("tempdir");
        let cases = [
            (
                "closed steering channel",
                true,
                "no longer accepting steering",
            ),
            ("no active prompt", false, "has no active prompt to steer"),
        ];

        for (index, (label, closed_sender, expected_fragment)) in cases.into_iter().enumerate() {
            let (mut worker, _cmd_tx, mut out_rx, _, _) =
                make_worker(dir.path(), "s-steer", Vec::new(), None, false);
            let req_id = json!(index + 1);
            let cmd = SessionCommand::Steer {
                id: Some(req_id.clone()),
                message: SteeringMessage::new("redirect", Vec::new()),
                mode: SteeringMode::Queue,
            };

            let closed_tx = closed_sender.then(|| {
                let (tx, rx) = steering_channel();
                drop(rx);
                tx
            });
            let control = worker
                .handle_in_flight_command(cmd, None, closed_tx.as_ref())
                .await;

            assert!(control.is_none(), "case `{label}`");
            let lines = drain_outbound(&mut out_rx);
            assert_eq!(lines.len(), 1, "case `{label}`");
            assert_eq!(lines[0]["id"], req_id, "case `{label}`");
            assert_eq!(lines[0]["error"]["code"], json!(-32600), "case `{label}`");
            let message = lines[0]["error"]["message"]
                .as_str()
                .expect("error message");
            assert!(
                message.contains("s-steer") && message.contains(expected_fragment),
                "case `{label}`: unexpected error message `{message}`"
            );
        }
    }

    #[tokio::test]
    async fn execute_doctor_command_idle_reports_unavailable_without_runner() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, _cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-doctor", Vec::new(), None, false);

        let should_exit = worker.execute_doctor_command_idle(Some(json!(1))).await;

        assert!(!should_exit);
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["params"]["update"]["sessionUpdate"],
            json!("agent_message_chunk")
        );
        assert_eq!(
            lines[0]["params"]["update"]["content"]["text"],
            json!("Doctor diagnostics are unavailable in this session.")
        );
        assert_eq!(
            (&lines[1]["id"], &lines[1]["result"]["stopReason"]),
            (&json!(1), &json!("end_turn"))
        );
    }

    #[tokio::test]
    async fn write_compaction_failed_respects_client_compaction_capability() {
        let dir = TempDir::new().expect("tempdir");

        let (mut cap_worker, _cmd_tx, mut cap_rx, _, _) =
            make_worker(dir.path(), "s-1", Vec::new(), None, true);
        let status = cap_worker
            .write_compaction_failed("upstream timeout", 3)
            .await;
        assert_eq!(status, WriteStatus::Written);
        let cap_lines = drain_outbound(&mut cap_rx);
        assert_eq!(cap_lines.len(), 1);
        assert_eq!(
            cap_lines[0]["params"]["update"],
            json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": "upstream timeout",
                "attempts": 3,
            })
        );

        let (mut fallback_worker, _cmd_tx2, mut fallback_rx, _, _) =
            make_worker(dir.path(), "s-1", Vec::new(), None, false);
        let status = fallback_worker
            .write_compaction_failed("upstream timeout", 3)
            .await;
        assert_eq!(status, WriteStatus::Written);
        let fallback_lines = drain_outbound(&mut fallback_rx);
        assert_eq!(fallback_lines.len(), 1);
        assert_eq!(
            fallback_lines[0]["params"]["update"]["sessionUpdate"],
            json!("agent_thought_chunk")
        );
        let text = fallback_lines[0]["params"]["update"]["content"]["text"]
            .as_str()
            .expect("thought text");
        assert!(text.contains("3 attempt(s)"));
        assert!(text.contains("upstream timeout"));
    }

    #[tokio::test]
    async fn finish_compact_reports_retention_window_on_nothing_to_compact() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, _cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-1", Vec::new(), None, false);
        let keep_recent_tokens = worker
            .session
            .agent()
            .config()
            .compaction
            .keep_recent_tokens;

        let closed = worker
            .finish_compact(Some(json!(7)), Some(Err(CompactionError::NothingToCompact)))
            .await;

        assert!(!closed);
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["params"]["update"]["content"]["text"],
            json!(format!(
                "Nothing to compact yet (conversation is within the {keep_recent_tokens}-token retention window)."
            ))
        );
        assert_eq!(
            (&lines[1]["id"], &lines[1]["result"]["stopReason"]),
            (&json!(7), &json!("end_turn"))
        );
    }

    #[tokio::test]
    async fn handle_agent_event_compacted_refreshes_system_prompt_and_breakdown() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, _cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-1", Vec::new(), None, true);
        let refreshed_breakdown = PromptTokenBreakdown {
            instructions_tokens: 90,
            skills_tokens: 30,
            mcp_index_tokens: 15,
            total_tokens: 135,
        };
        worker.session.agent_mut().set_system_prompt(
            Some("initial system".into()),
            Some(PromptTokenBreakdown {
                instructions_tokens: 50,
                skills_tokens: 10,
                mcp_index_tokens: 5,
                total_tokens: 65,
            }),
            Some(Arc::new(move |_| {
                (Some("refreshed system".into()), Some(refreshed_breakdown))
            })),
        );
        worker.latest_context_tokens = 12_000;

        let tools = ToolRegistry::new();
        let mut tool_calls = HashMap::new();
        let status = worker
            .write_agent_update(
                &tools,
                &mut tool_calls,
                AgentEvent::Compacted {
                    before_messages: 8,
                    after_messages: 2,
                    summary_chars: 120,
                    trigger: CompactionTrigger::Auto,
                    messages: Vec::new(),
                },
            )
            .await;

        assert_eq!(status, WriteStatus::Written);
        assert_eq!(worker.latest_context_tokens, 0);
        assert_eq!(
            worker.session.agent().config().system.as_deref(),
            Some("refreshed system")
        );
        assert_eq!(
            worker.session.agent().config().system_breakdown,
            Some(refreshed_breakdown)
        );
        let lines = drain_outbound(&mut out_rx);
        assert_eq!(lines.len(), 1);
    }

    struct PermissionBridgingCallback {
        handler: Arc<crate::permissions::AcpPermissionHandler>,
    }

    #[async_trait::async_trait]
    impl HostCallback for PermissionBridgingCallback {
        async fn handle_request(
            &self,
            method: &str,
            params: Value,
        ) -> Result<Value, PluginRpcError> {
            assert_eq!(method, HOST_METHOD_ASK_PERMISSION);
            let tool_name = params["tool_name"].as_str().unwrap_or("bash");
            let decision = self
                .handler
                .check(&PermissionRequest {
                    tool_call_id: None,
                    tool_name,
                    arguments: &params["arguments"],
                    summary: None,
                    read_only: Some(false),
                    reason: params["reason"].as_str(),
                })
                .await;
            let decision_str = match decision {
                PermissionDecision::Allow => "allow",
                PermissionDecision::Deny => "deny",
                PermissionDecision::Ask => "ask",
            };
            Ok(json!({ "decision": decision_str }))
        }
    }

    struct GatedDoctorRunner {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl DoctorRunner for GatedDoctorRunner {
        async fn run(&self) -> Result<DoctorReport, String> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(DoctorReport {
                checks: vec![DoctorCheck {
                    name: "environment".to_owned(),
                    status: DoctorCheckStatus::Pass,
                    summary: "all good".to_owned(),
                    details: Vec::new(),
                }],
            })
        }
    }

    async fn connect_permission_plugin(
        perm_handler: Arc<crate::permissions::AcpPermissionHandler>,
    ) -> (Arc<PluginClient>, PluginManifest) {
        let mut manifest = PluginManifest::new("perm", "0.1.0");
        manifest.commands.push(PluginCommand {
            name: "run".to_owned(),
            description: "Run guarded command".to_owned(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let callback: Arc<dyn HostCallback> = Arc::new(PermissionBridgingCallback {
            handler: perm_handler,
        });
        let manifest_init = manifest.clone();
        let client = Arc::new(
            ScriptedPlugin::from_peer(Value::Null, None, callback, move |mut peer| async move {
                while let Some(msg) = peer.read_message().await {
                    let Some(method) = msg.get("method").and_then(Value::as_str) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match method {
                        "initialize" => {
                            peer.respond_ok(
                                &id,
                                serde_json::to_value(&manifest_init).expect("serialize manifest"),
                            )
                            .await;
                        }
                        "command/invoke" => {
                            let host_resp = peer
                                .call_host(
                                    "perm-check-1",
                                    HOST_METHOD_ASK_PERMISSION,
                                    json!({
                                        "tool_name": "bash",
                                        "arguments": { "command": "echo hi" },
                                        "reason": "plugin needs approval",
                                    }),
                                )
                                .await;
                            let decision =
                                host_resp["result"]["decision"].as_str().unwrap_or("deny");
                            peer.respond_ok(
                                &id,
                                json!({
                                    "mode": "markdown",
                                    "content": format!("decision={decision}"),
                                }),
                            )
                            .await;
                        }
                        "shutdown" => {
                            peer.respond_ok(&id, json!({})).await;
                            break;
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("connect scripted plugin"),
        );
        (client, manifest)
    }

    fn unbounded_agent_stream() -> (mpsc::UnboundedSender<AgentEvent>, AgentEventStream) {
        let (stream_tx, stream_rx) = mpsc::unbounded_channel();
        let agent_stream: AgentEventStream =
            Box::pin(stream::unfold(stream_rx, |mut rx| async move {
                let item = rx.recv().await?;
                Some((item, rx))
            }));
        (stream_tx, agent_stream)
    }

    async fn setup_gated_doctor_and_plugin(
        workdir: &std::path::Path,
        worker: &mut SessionWorker,
    ) -> (
        Arc<PluginClient>,
        Arc<Notify>,
        Arc<Notify>,
        Arc<Notify>,
        Arc<Notify>,
    ) {
        let doctor_started = Arc::new(Notify::new());
        let doctor_release = Arc::new(Notify::new());
        let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
            started: Arc::clone(&doctor_started),
            release: Arc::clone(&doctor_release),
        });
        let plugin_started = Arc::new(Notify::new());
        let plugin_release = Arc::new(Notify::new());
        let (client, manifest) = connect_gated_plugin(
            "markdown",
            "plugin-finished",
            Arc::clone(&plugin_started),
            Arc::clone(&plugin_release),
        )
        .await;
        let mut agent = AgentTestBuilder::new(workdir).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
        worker.command_catalog =
            HeadlessCommandCatalog::build(true, None, &[("slow".to_owned(), manifest.commands)]);
        (
            client,
            doctor_started,
            doctor_release,
            plugin_started,
            plugin_release,
        )
    }

    #[tokio::test]
    async fn idle_plugin_command_services_permission_callbacks_without_deadlock() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, permissions, perm_handler) =
            make_worker(dir.path(), "s-perm-cmd", Vec::new(), None, false);

        let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;

        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent);
        worker.command_catalog =
            HeadlessCommandCatalog::build(false, None, &[("perm".to_owned(), manifest.commands)]);

        let worker_task = tokio::spawn(worker.run());
        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(1)),
                user_message: Message::user("/perm:run"),
            }))
            .expect("send plugin command");

        let perm_line = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await
            .expect("must emit permission request without deadlocking")
            .expect("permission request frame");
        let perm_msg: Value = serde_json::from_str(&perm_line).expect("valid json");
        assert_eq!(perm_msg["method"], json!("session/request_permission"));
        let req_id = perm_msg["id"].as_str().expect("perm request id");
        permissions
            .take(req_id)
            .expect("pending permission registered")
            .respond(PermissionDecision::Allow);

        let mut saw_chunk = false;
        let mut saw_done = false;
        for _ in 0..2 {
            let line = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
                .await
                .expect("command reply should arrive")
                .expect("reply frame");
            let msg: Value = serde_json::from_str(&line).expect("valid json");
            if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk") {
                assert_eq!(
                    msg["params"]["update"]["content"]["text"],
                    json!("decision=allow")
                );
                saw_chunk = true;
            } else if msg["id"] == json!(1) {
                assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
                saw_done = true;
            }
        }
        assert!(saw_chunk && saw_done);

        _ = cmd_tx.send(SessionCommand::Shutdown);
        worker_task.await.expect("join worker");
        _ = client.shutdown().await;
    }

    async fn recv_json(rx: &mut mpsc::Receiver<String>, context: &str) -> Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect(context)
            .expect("outbound frame");
        serde_json::from_str(&line).expect("valid json")
    }

    #[tokio::test]
    async fn in_flight_doctor_and_plugin_commands_do_not_block_active_prompt_stream() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-inflight", Vec::new(), None, false);

        let (client, doctor_started, doctor_release, plugin_started, plugin_release) =
            setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

        let (stream_tx, agent_stream) = unbounded_agent_stream();
        let (steering_tx, mut steering_rx) = steering_channel();

        let cancel = CancellationToken::new();
        let cancel_for_drive = cancel.clone();
        let drive_task = tokio::spawn(async move {
            worker
                .drive_prompt_stream(
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream,
                    cancel_for_drive,
                    steering_tx,
                )
                .await
        });

        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(10)),
                user_message: Message::user("/doctor"),
            }))
            .expect("send /doctor");
        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(11)),
                user_message: Message::user("/slow:wait"),
            }))
            .expect("send /slow:wait");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            doctor_started.notified().await;
            plugin_started.notified().await;
        })
        .await
        .expect("both in-flight commands should start concurrently");

        stream_tx
            .send(AgentEvent::TextDelta("still streaming".to_owned()))
            .expect("send text delta");
        cmd_tx
            .send(SessionCommand::Steer {
                id: Some(json!(12)),
                message: SteeringMessage::new("redirect", Vec::new()),
                mode: SteeringMode::Queue,
            })
            .expect("send steering");

        let mut saw_stream_delta = false;
        let mut saw_steer_ok = false;
        for _ in 0..2 {
            let msg = recv_json(
                &mut out_rx,
                "active prompt stream and steering must not stall",
            )
            .await;
            if msg["params"]["update"]["content"]["text"] == json!("still streaming") {
                saw_stream_delta = true;
            } else if msg["id"] == json!(12) {
                assert_eq!(msg["result"], json!({}));
                saw_steer_ok = true;
            }
        }
        assert!(saw_stream_delta && saw_steer_ok);
        assert!(steering_rx.try_recv().is_some());

        tokio::spawn(async move {
            cancel.cancelled().await;
            drop(stream_tx);
        });
        cmd_tx
            .send(SessionCommand::CancelSession {
                id: Some(json!(13)),
            })
            .expect("send cancel");
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
            .await
            .expect("cancel must not wait for in-flight /doctor or plugin commands")
            .expect("join drive_task");
        assert!(matches!(
            outcome,
            PromptOutcome::Done(CompletedPromptTurn {
                stop_reason: "cancelled",
                ..
            })
        ));

        doctor_release.notify_one();
        plugin_release.notify_one();

        let mut seen_ids = std::collections::HashSet::new();
        while seen_ids.len() < 3 {
            let msg = recv_json(&mut out_rx, "released command replies should arrive").await;
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                seen_ids.insert(id);
            }
        }
        assert!(seen_ids.contains(&10), "missing /doctor reply");
        assert!(seen_ids.contains(&11), "missing /slow:wait reply");
        assert!(seen_ids.contains(&13), "missing cancel reply");

        _ = client.shutdown().await;
    }

    async fn connect_gated_plugin(
        mode: &'static str,
        content: &'static str,
        started: Arc<Notify>,
        release: Arc<Notify>,
    ) -> (Arc<PluginClient>, PluginManifest) {
        let mut manifest = PluginManifest::new("slow", "0.1.0");
        manifest.commands.push(PluginCommand {
            name: "wait".to_owned(),
            description: "Wait until released".to_owned(),
            default_keybinding: None,
            arguments: Vec::new(),
        });
        let manifest_init = manifest.clone();
        let client = Arc::new(
            ScriptedPlugin::from_peer(
                Value::Null,
                None,
                Arc::new(NoopHostCallback),
                move |mut peer| async move {
                    while let Some(msg) = peer.read_message().await {
                        let Some(method) = msg.get("method").and_then(Value::as_str) else {
                            continue;
                        };
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        match method {
                            "initialize" => {
                                peer.respond_ok(
                                    &id,
                                    serde_json::to_value(&manifest_init)
                                        .expect("serialize manifest"),
                                )
                                .await;
                            }
                            "command/invoke" => {
                                started.notify_one();
                                release.notified().await;
                                peer.respond_ok(
                                    &id,
                                    json!({
                                        "mode": mode,
                                        "content": content,
                                    }),
                                )
                                .await;
                            }
                            "shutdown" => {
                                peer.respond_ok(&id, json!({})).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                },
            )
            .await
            .expect("connect gated plugin"),
        );
        (client, manifest)
    }

    #[tokio::test]
    async fn cancel_request_cancels_targeted_in_flight_doctor_and_plugin_tasks() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-cancel-req", Vec::new(), None, false);

        let (client, doctor_started, _doctor_release, plugin_started, plugin_release) =
            setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

        let (stream_tx, agent_stream) = unbounded_agent_stream();
        let (steering_tx, _steering_rx) = steering_channel();

        let drive_task = tokio::spawn(async move {
            worker
                .drive_prompt_stream(
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream,
                    CancellationToken::new(),
                    steering_tx,
                )
                .await
        });

        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(10)),
                user_message: Message::user("/doctor"),
            }))
            .expect("send /doctor");
        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(11)),
                user_message: Message::user("/slow:wait"),
            }))
            .expect("send /slow:wait");

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            doctor_started.notified().await;
            plugin_started.notified().await;
        })
        .await
        .expect("both in-flight commands should start");

        cmd_tx
            .send(SessionCommand::CancelRequest {
                target_id: json!(10),
            })
            .expect("cancel /doctor");
        let doctor_resp = recv_json(
            &mut out_rx,
            "cancelled /doctor must resolve without releasing runner",
        )
        .await;
        assert_eq!(doctor_resp["id"], json!(10));
        assert_eq!(doctor_resp["result"]["stopReason"], json!("cancelled"));

        plugin_release.notify_one();
        let mut saw_plugin_done = false;
        while !saw_plugin_done {
            let msg = recv_json(&mut out_rx, "non-cancelled plugin command must finish").await;
            if msg["id"] == json!(11) {
                assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
                saw_plugin_done = true;
            }
        }

        _ = stream_tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
            .await
            .expect("active prompt stream must finish cleanly")
            .expect("join drive_task");
        assert!(matches!(
            outcome,
            PromptOutcome::Done(CompletedPromptTurn {
                stop_reason: "end_turn",
                ..
            })
        ));

        _ = client.shutdown().await;
    }

    #[tokio::test]
    async fn close_and_shutdown_cancel_in_flight_spawned_commands() {
        for is_close in [true, false] {
            let dir = TempDir::new().expect("tempdir");
            let (mut worker, cmd_tx, mut out_rx, _, _) =
                make_worker(dir.path(), "s-close-spawned", Vec::new(), None, false);

            let (client, doctor_started, _doctor_release, plugin_started, plugin_release) =
                setup_gated_doctor_and_plugin(dir.path(), &mut worker).await;

            assert_eq!(
                worker.spawn_doctor_command_in_flight(Some(json!(10))).await,
                WriteStatus::Written
            );
            assert_eq!(
                worker
                    .spawn_plugin_command_in_flight(
                        QueuedPrompt {
                            id: Some(json!(11)),
                            user_message: Message::user("/slow:wait"),
                        },
                        "slow".to_owned(),
                        "wait".to_owned(),
                        String::new(),
                    )
                    .await,
                WriteStatus::Written
            );

            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                doctor_started.notified().await;
                plugin_started.notified().await;
            })
            .await
            .expect("both spawned tasks should start");

            let worker_task = tokio::spawn(worker.run());
            if is_close {
                cmd_tx
                    .send(SessionCommand::Close {
                        id: Some(json!(20)),
                    })
                    .expect("send close");
            } else {
                cmd_tx
                    .send(SessionCommand::Shutdown)
                    .expect("send shutdown");
            }

            tokio::time::timeout(std::time::Duration::from_secs(2), worker_task)
                .await
                .expect("worker must exit without waiting for gated tasks")
                .expect("join worker");

            let expected_count = if is_close { 3 } else { 2 };
            let mut results = std::collections::HashMap::new();
            while results.len() < expected_count {
                let msg = recv_json(&mut out_rx, "cancelled replies should arrive").await;
                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    results.insert(id, msg["result"].clone());
                }
            }
            assert_eq!(
                results.get(&10),
                Some(&json!({ "stopReason": "cancelled" }))
            );
            assert_eq!(
                results.get(&11),
                Some(&json!({ "stopReason": "cancelled" }))
            );
            if is_close {
                assert_eq!(results.get(&20), Some(&json!({})));
            }

            plugin_release.notify_one();
            _ = client.shutdown().await;
        }
    }

    #[tokio::test]
    async fn in_flight_prompt_mode_plugin_sends_cancelled_when_worker_channel_closes() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-prompt-fallback", Vec::new(), None, false);

        let plugin_started = Arc::new(Notify::new());
        let plugin_release = Arc::new(Notify::new());
        let (client, manifest) = connect_gated_plugin(
            "prompt",
            "expanded prompt",
            Arc::clone(&plugin_started),
            Arc::clone(&plugin_release),
        )
        .await;

        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent);
        worker.command_catalog =
            HeadlessCommandCatalog::build(false, None, &[("slow".to_owned(), manifest.commands)]);

        assert_eq!(
            worker
                .spawn_plugin_command_in_flight(
                    QueuedPrompt {
                        id: Some(json!(30)),
                        user_message: Message::user("/slow:wait"),
                    },
                    "slow".to_owned(),
                    "wait".to_owned(),
                    String::new(),
                )
                .await,
            WriteStatus::Written
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), plugin_started.notified())
            .await
            .expect("plugin command should start");

        drop(cmd_tx);
        plugin_release.notify_one();

        let msg = recv_json(
            &mut out_rx,
            "prompt-mode fallback must emit cancelled response",
        )
        .await;
        assert_eq!(msg["id"], json!(30));
        assert_eq!(msg["result"]["stopReason"], json!("cancelled"));

        _ = client.shutdown().await;
    }

    #[tokio::test]
    async fn session_cancel_cancels_spawned_commands_and_prevents_prompt_enqueue() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-cancel-all", Vec::new(), None, false);

        let plugin_started = Arc::new(Notify::new());
        let plugin_release = Arc::new(Notify::new());
        let (client, manifest) = connect_gated_plugin(
            "prompt",
            "must-not-enqueue",
            Arc::clone(&plugin_started),
            Arc::clone(&plugin_release),
        )
        .await;

        let doctor_started = Arc::new(Notify::new());
        let doctor_release = Arc::new(Notify::new());
        let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
            started: Arc::clone(&doctor_started),
            release: Arc::clone(&doctor_release),
        });

        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
        worker.command_catalog =
            HeadlessCommandCatalog::build(true, None, &[("slow".to_owned(), manifest.commands)]);

        assert_eq!(
            worker.spawn_doctor_command_in_flight(Some(json!(10))).await,
            WriteStatus::Written
        );
        assert_eq!(
            worker
                .spawn_plugin_command_in_flight(
                    QueuedPrompt {
                        id: Some(json!(11)),
                        user_message: Message::user("/slow:wait"),
                    },
                    "slow".to_owned(),
                    "wait".to_owned(),
                    String::new(),
                )
                .await,
            WriteStatus::Written
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            doctor_started.notified().await;
            plugin_started.notified().await;
        })
        .await
        .expect("both spawned tasks should start");

        let worker_task = tokio::spawn(worker.run());
        cmd_tx
            .send(SessionCommand::CancelSession {
                id: Some(json!(12)),
            })
            .expect("send session cancel");

        let mut results = std::collections::HashMap::new();
        while results.len() < 3 {
            let msg = recv_json(&mut out_rx, "cancel replies should arrive").await;
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                results.insert(id, msg["result"].clone());
            }
        }
        assert_eq!(
            results.get(&10),
            Some(&json!({ "stopReason": "cancelled" }))
        );
        assert_eq!(
            results.get(&11),
            Some(&json!({ "stopReason": "cancelled" }))
        );
        assert_eq!(results.get(&12), Some(&json!({})));

        let raced_cancel = CancellationToken::new();
        raced_cancel.cancel();
        cmd_tx
            .send(SessionCommand::EnqueuePrompt {
                queued: QueuedPrompt {
                    id: Some(json!(13)),
                    user_message: Message::user("must-not-run"),
                },
                cancel: raced_cancel,
            })
            .expect("send raced EnqueuePrompt");
        let raced_resp = recv_json(&mut out_rx, "raced EnqueuePrompt must reply cancelled").await;
        assert_eq!(raced_resp["id"], json!(13));
        assert_eq!(raced_resp["result"]["stopReason"], json!("cancelled"));

        _ = cmd_tx.send(SessionCommand::Shutdown);
        worker_task.await.expect("join worker");
        plugin_release.notify_one();
        _ = client.shutdown().await;
    }

    #[tokio::test]
    async fn prompt_completion_preserves_pending_permission_for_spawned_plugin_command() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, permissions, perm_handler) =
            make_worker(dir.path(), "s-perm-survive", Vec::new(), None, false);

        let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;
        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent);
        worker.command_catalog =
            HeadlessCommandCatalog::build(false, None, &[("perm".to_owned(), manifest.commands)]);

        let (stream_tx, agent_stream) = unbounded_agent_stream();
        let (steering_tx, _steering_rx) = steering_channel();

        let drive_task = tokio::spawn(async move {
            let outcome = worker
                .drive_prompt_stream(
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream,
                    CancellationToken::new(),
                    steering_tx,
                )
                .await;
            (worker, outcome)
        });

        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(10)),
                user_message: Message::user("/perm:run"),
            }))
            .expect("send in-flight plugin command");

        let perm_msg = recv_json(&mut out_rx, "plugin permission request should arrive").await;
        assert_eq!(perm_msg["method"], json!("session/request_permission"));
        let req_id = perm_msg["id"].as_str().expect("perm req id").to_owned();

        stream_tx
            .send(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            })
            .expect("finish active prompt stream");
        let (worker, outcome) = tokio::time::timeout(std::time::Duration::from_secs(2), drive_task)
            .await
            .expect("drive_task should finish")
            .expect("join drive_task");
        assert!(matches!(
            outcome,
            PromptOutcome::Done(CompletedPromptTurn {
                stop_reason: "end_turn",
                ..
            })
        ));

        permissions
            .take(&req_id)
            .expect("plugin permission must survive active prompt completion")
            .respond(PermissionDecision::Allow);

        let mut saw_allow = false;
        let mut saw_done = false;
        for _ in 0..2 {
            let msg = recv_json(&mut out_rx, "plugin reply should arrive after approval").await;
            if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk") {
                assert_eq!(
                    msg["params"]["update"]["content"]["text"],
                    json!("decision=allow")
                );
                saw_allow = true;
            } else if msg["id"] == json!(10) {
                assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
                saw_done = true;
            }
        }
        assert!(saw_allow && saw_done);

        drop(worker);
        _ = client.shutdown().await;
    }

    #[tokio::test]
    async fn idle_doctor_completion_preserves_pending_permission_for_spawned_plugin_command() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, permissions, perm_handler) =
            make_worker(dir.path(), "s-idle-perm-survive", Vec::new(), None, false);

        let (client, manifest) = connect_permission_plugin(Arc::clone(&perm_handler)).await;
        let doctor_started = Arc::new(Notify::new());
        let doctor_release = Arc::new(Notify::new());
        let doctor_runner: Arc<dyn DoctorRunner> = Arc::new(GatedDoctorRunner {
            started: Arc::clone(&doctor_started),
            release: Arc::clone(&doctor_release),
        });
        let mut agent = AgentTestBuilder::new(dir.path()).build();
        agent.set_plugins(Some(Arc::new(PluginManager::from_clients(vec![
            Arc::clone(&client),
        ]))));
        worker.session = AcpSession::new(agent).with_doctor_runner(doctor_runner);
        worker.command_catalog =
            HeadlessCommandCatalog::build(true, None, &[("perm".to_owned(), manifest.commands)]);

        let doctor_task = tokio::spawn(async move {
            let should_exit = worker.execute_doctor_command_idle(Some(json!(1))).await;
            (worker, should_exit)
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), doctor_started.notified())
            .await
            .expect("doctor should start");

        cmd_tx
            .send(SessionCommand::Prompt(QueuedPrompt {
                id: Some(json!(10)),
                user_message: Message::user("/perm:run"),
            }))
            .expect("send in-flight plugin command");

        let perm_msg = recv_json(&mut out_rx, "plugin permission request should arrive").await;
        assert_eq!(perm_msg["method"], json!("session/request_permission"));
        let req_id = perm_msg["id"].as_str().expect("perm req id").to_owned();

        doctor_release.notify_one();
        let (worker, should_exit) =
            tokio::time::timeout(std::time::Duration::from_secs(2), doctor_task)
                .await
                .expect("doctor_task should finish")
                .expect("join doctor_task");
        assert!(!should_exit);

        permissions
            .take(&req_id)
            .expect("background plugin permission must survive /doctor completion")
            .respond(PermissionDecision::Allow);

        let mut saw_allow = false;
        let mut saw_plugin_done = false;
        while !(saw_allow && saw_plugin_done) {
            let msg = recv_json(&mut out_rx, "plugin reply should arrive after approval").await;
            if msg["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk")
                && msg["params"]["update"]["content"]["text"] == json!("decision=allow")
            {
                saw_allow = true;
            } else if msg["id"] == json!(10) {
                assert_eq!(msg["result"]["stopReason"], json!("end_turn"));
                saw_plugin_done = true;
            }
        }

        drop(worker);
        _ = client.shutdown().await;
    }

    fn build_two_tier_pricing_resolver(
        wire: Arc<dyn ox_core::client::Wire>,
    ) -> (
        ox_core::subagent::ResolvedModelTarget,
        Arc<ox_core::subagent::ConfigModelResolver>,
    ) {
        let cheap_pricing = ox_core::catalog::ModelPricing {
            input: 1.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let expensive_pricing = ox_core::catalog::ModelPricing {
            input: 10.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let cheap_target = ox_core::subagent::ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: Some(cheap_pricing),
            display_name: None,
            context_window: Some(100_000),
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        };
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            TEST_PROVIDER.to_owned(),
            ox_core::config::ProviderConfig {
                wire: ox_core::config::ProviderWire::OpenAi,
                base_url: Some("http://127.0.0.1:9".to_owned()),
                api_key: Some("test-key".to_owned()),
                api_key_file: None,
                auth_command: None,
                extra_headers: std::collections::BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
        );
        let mut models = std::collections::BTreeMap::new();
        models.insert(
            "cheap".to_owned(),
            ox_core::config::ModelConfig {
                provider: TEST_PROVIDER.to_owned(),
                model: TEST_MODEL.to_owned(),
                extends: None,
                pricing: Some(cheap_pricing),
                context_window: Some(100_000),
                max_output_tokens: None,
                reasoning_effort: None,
            },
        );
        models.insert(
            "expensive".to_owned(),
            ox_core::config::ModelConfig {
                provider: TEST_PROVIDER.to_owned(),
                model: TEST_MODEL_ALT.to_owned(),
                extends: None,
                pricing: Some(expensive_pricing),
                context_window: Some(200_000),
                max_output_tokens: None,
                reasoning_effort: None,
            },
        );
        let resolver = Arc::new(
            ox_core::subagent::ConfigModelResolver::new(
                wire,
                Some(TEST_PROVIDER.to_owned()),
                cheap_target.clone(),
                providers,
                models,
                std::collections::BTreeMap::new(),
                ox_core::catalog::ModelCatalog::default(),
            )
            .with_default_model_key(Some("cheap".to_owned())),
        );
        (cheap_target, resolver)
    }

    #[tokio::test]
    async fn write_usage_update_accumulates_cost_per_turn_across_model_switch() {
        let dir = TempDir::new().expect("tempdir");
        let (mut worker, cmd_tx, mut out_rx, _, _) =
            make_worker(dir.path(), "s-cost-switch", Vec::new(), None, false);

        let (cheap_target, resolver) =
            build_two_tier_pricing_resolver(Arc::clone(worker.session.agent().wire()));
        worker
            .session
            .agent_mut()
            .apply_model_target(&cheap_target, None);
        worker.session = worker
            .session
            .with_model_resolver(resolver)
            .with_active_model_key("cheap");

        let turn_usage = Usage {
            input_tokens: 1_000,
            ..Usage::default()
        };

        let (stream_tx_1, agent_stream_1) = unbounded_agent_stream();
        let (steering_tx_1, _steering_rx_1) = steering_channel();
        let drive_1 = tokio::spawn(async move {
            let outcome = worker
                .drive_prompt_stream(
                    Some(&json!(1)),
                    &ToolRegistry::new(),
                    agent_stream_1,
                    CancellationToken::new(),
                    steering_tx_1,
                )
                .await;
            (worker, outcome)
        });

        cmd_tx
            .send(SessionCommand::SetConfigOption {
                id: Some(json!(99)),
                config_id: "model".to_owned(),
                value: "expensive".to_owned(),
            })
            .expect("send mid-turn model switch");
        loop {
            let msg = recv_json(&mut out_rx, "mid-turn model switch reply").await;
            if msg.get("id") == Some(&json!(99)) {
                assert!(msg.get("error").is_none(), "switch must succeed: {msg}");
                break;
            }
        }

        stream_tx_1
            .send(AgentEvent::TurnUsage(turn_usage))
            .expect("send turn 1 usage");
        stream_tx_1
            .send(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            })
            .expect("finish turn 1");
        let (mut worker, _) = drive_1.await.expect("join turn 1");

        let usage_1 = recv_json(&mut out_rx, "turn 1 usage_update").await;
        assert_eq!(usage_1["params"]["update"]["size"], json!(100_000));
        assert_eq!(usage_1["params"]["update"]["cost"]["amount"], json!(0.001));

        let (stream_tx_2, agent_stream_2) = unbounded_agent_stream();
        let (steering_tx_2, _steering_rx_2) = steering_channel();
        stream_tx_2
            .send(AgentEvent::TurnUsage(turn_usage))
            .expect("send turn 2 usage");
        stream_tx_2
            .send(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            })
            .expect("finish turn 2");
        _ = worker
            .drive_prompt_stream(
                Some(&json!(2)),
                &ToolRegistry::new(),
                agent_stream_2,
                CancellationToken::new(),
                steering_tx_2,
            )
            .await;

        let usage_2 = recv_json(&mut out_rx, "turn 2 usage_update").await;
        assert_eq!(usage_2["params"]["update"]["size"], json!(200_000));
        assert_eq!(usage_2["params"]["update"]["cost"]["amount"], json!(0.011));
    }

    #[tokio::test]
    async fn prompt_rejected_returns_error_and_skips_persistence_on_normal_and_cancel_paths() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open store"),
        ));
        store
            .lock()
            .expect("lock store")
            .create_session(
                "s-reject",
                "Reject test",
                TEST_MODEL,
                &dir.path().display().to_string(),
            )
            .expect("create session");
        let (mut worker, _cmd_tx, mut out_rx, _, _) = make_worker(
            dir.path(),
            "s-reject",
            Vec::new(),
            Some(Arc::clone(&store)),
            false,
        );

        let (stream_tx, agent_stream) = unbounded_agent_stream();
        let (steering_tx, _steering_rx) = steering_channel();
        stream_tx
            .send(AgentEvent::PromptRejected {
                reason: "blocked by policy".to_owned(),
            })
            .expect("send PromptRejected");
        drop(stream_tx);

        let outcome = worker
            .drive_prompt_stream(
                Some(&json!(1)),
                &ToolRegistry::new(),
                agent_stream,
                CancellationToken::new(),
                steering_tx,
            )
            .await;
        assert!(matches!(
            outcome,
            PromptOutcome::Error {
                ref message,
                compacted: false,
                saw_steering_injected: false,
                saw_assistant_output: false,
            } if message == "Blocked by hook: blocked by policy"
        ));

        // Cancel-drain observing PromptRejected must also skip fallback user persistence.
        let (cancel_tx, mut cancel_stream) = unbounded_agent_stream();
        cancel_tx
            .send(AgentEvent::PromptRejected {
                reason: "blocked during cancel".to_owned(),
            })
            .expect("send PromptRejected during cancel");
        drop(cancel_tx);

        let cancel_outcome = worker
            .cancel_and_drain(
                &CancellationToken::new(),
                &mut std::collections::HashSet::new(),
                &mut cancel_stream,
                ActiveTurnState::default(),
                WorkerControl::Continue,
            )
            .await;
        let PromptOutcome::Done(done) = cancel_outcome else {
            panic!("expected Done outcome from cancel_and_drain");
        };
        assert!(done.prompt_rejected);
        assert!(
            !worker
                .finish_prompt_turn(Some(json!(2)), 0, 0, Message::user("blocked prompt"), done)
                .await
        );
        let reply = recv_json(&mut out_rx, "cancel reply").await;
        assert_eq!(reply["result"]["stopReason"], json!("cancelled"));
        assert_eq!(worker.messages, Vec::new());
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages("s-reject")
                .expect("load messages"),
            Vec::new()
        );
    }

    #[tokio::test]
    async fn steering_rejected_emits_notice_or_thought_chunk_fallback() {
        let dir = TempDir::new().expect("tempdir");
        for notices_cap in [true, false] {
            let (mut worker, _cmd_tx, mut out_rx, _, _) =
                make_worker(dir.path(), "s-steer-reject", Vec::new(), None, false);
            worker.client_session_caps = ClientSessionCapabilities {
                notices: notices_cap,
                ..ClientSessionCapabilities::default()
            };

            let status = worker
                .write_agent_update(
                    &ToolRegistry::new(),
                    &mut HashMap::new(),
                    AgentEvent::SteeringRejected {
                        reason: "blocked steer".to_owned(),
                    },
                )
                .await;
            assert_eq!(status, WriteStatus::Written);

            let msg = recv_json(&mut out_rx, "steering rejected update").await;
            let update = &msg["params"]["update"];
            if notices_cap {
                assert_eq!(update["sessionUpdate"], json!("notice"));
                assert_eq!(update["level"], json!("warning"));
                assert_eq!(update["message"], json!("Blocked by hook: blocked steer"));
            } else {
                assert_eq!(update["sessionUpdate"], json!("agent_thought_chunk"));
                assert_eq!(
                    update["content"]["text"],
                    json!("Blocked by hook: blocked steer")
                );
            }
        }
    }
}
