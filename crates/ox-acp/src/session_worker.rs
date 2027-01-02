//! Per-session ACP worker task, FIFO prompt queue, mid-turn steering, and permission registry.

mod commands;
mod registry;
mod wire;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use jiff::Timestamp;
use ox_core::agent::{
    AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, DetachHandle, RunOptions,
    SteeringMessage, SteeringMode, SteeringOrigin, SteeringSender, steering_channel,
};
use ox_core::catalog::ModelPricing;
use ox_core::client::{StopReason, Usage};
use ox_core::commands::HeadlessCommandCatalog;
use ox_core::hooks::PermissionDecision;
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginNoticeEvent;
use ox_core::prompt::PromptSection;
use ox_core::session::{
    SessionLease, SessionStore, derive_session_title_from_message, with_session_store,
};
use ox_core::subagent::{TeamEvent, TeamHandle};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::RpcError;
use ox_protocol::plugin::EnqueueDelivery;
use ox_protocol::session::{
    SessionCloseResult, SessionCompactResult, SessionDetachTaskResult, SessionInjectContextResult,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use self::registry::InFlightCommandRegistry;
pub(crate) use self::registry::{PermissionOption, permission_options_for};
pub use self::wire::encode_user_attachment_content;
pub(crate) use self::wire::{
    InFlightToolCall, ToolCallStartInput, UpdateSink, publish_text_chunk, publish_tool_call_result,
    publish_user_content_chunk, publish_user_message_chunks, record_and_publish_tool_call_start,
};
use self::wire::{PermissionSendStatus, encode_user_content_blocks};
use crate::AcpSession;
use crate::client_router::AttachedClientRouter;
use crate::client_rpc::PendingClientRpcRegistry;
use crate::config::{
    apply_config_option, apply_session_mode, build_config_options, build_mode_state,
};
use crate::event_bus::{ClientId, SessionEventBus};
use crate::permissions::PendingAcpPermission;
use crate::updates::build_prompt_response_usage;
use crate::writer::{OutboundWriter, WriteStatus};

const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Client-advertised session notification capabilities negotiated during `initialize`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientSessionCapabilities {
    pub(crate) compaction: bool,
    pub(crate) notices: bool,
    pub(crate) team: bool,
}

/// Shared live metadata snapshot maintained by a [`SessionWorker`] for non-blocking reads by
/// `daemon/list_sessions` and `daemon/attach`.
pub(crate) struct SessionRuntimeMeta {
    pub(crate) workdir: PathBuf,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) title: Option<String>,
    pub(crate) model: String,
    pub(crate) mode: SessionMode,
    pub(crate) is_running: bool,
    pub(crate) created_at_ms: i64,
    pub(crate) updated_at_ms: i64,
    pub(crate) latest_context_tokens: u64,
    pub(crate) context_window: Option<u64>,
    pub(crate) cumulative_cost_micros: Option<i64>,
    pub(crate) modes_json: Value,
    pub(crate) config_options_json: Value,
    pub(crate) available_commands_update: Value,
}

/// A decoded `session/prompt` request waiting to execute on its session worker.
pub(crate) struct QueuedPrompt {
    pub(crate) client_id: ClientId,
    pub(crate) id: Option<Value>,
    pub(crate) reply_to: OutboundWriter,
    pub(crate) user_message: Message,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactReplyMode {
    Prompt,
    Rpc,
}

impl CompactReplyMode {
    pub(super) fn cancelled_result(self) -> Value {
        match self {
            Self::Prompt => json!({ "stopReason": "cancelled" }),
            Self::Rpc => serde_json::to_value(SessionCompactResult {
                compacted: false,
                before_messages: None,
                after_messages: None,
                summary_chars: None,
                reason: Some("cancelled".to_owned()),
            })
            .expect("serialize cancelled compact result"),
        }
    }
}

enum QueuedWork {
    Prompt(QueuedPrompt),
    MailboxPrompt(Message),
    Compact {
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        focus: Option<String>,
        mode: CompactReplyMode,
    },
}

impl QueuedWork {
    fn matches_request(&self, client_id: ClientId, target_id: &Value) -> bool {
        match self {
            Self::Prompt(queued) => {
                queued.client_id == client_id && queued.id.as_ref() == Some(target_id)
            }
            Self::MailboxPrompt(_) => false,
            Self::Compact {
                client_id: work_client_id,
                id,
                ..
            } => *work_client_id == client_id && id.as_ref() == Some(target_id),
        }
    }

    fn into_cancel_reply(self) -> Option<(Option<Value>, OutboundWriter, Value)> {
        match self {
            Self::Prompt(queued) => Some((
                queued.id,
                queued.reply_to,
                json!({ "stopReason": "cancelled" }),
            )),
            Self::MailboxPrompt(_) => None,
            Self::Compact {
                id, reply_to, mode, ..
            } => Some((id, reply_to, mode.cancelled_result())),
        }
    }
}

struct PromptTurn {
    client_id: Option<ClientId>,
    id: Option<Value>,
    reply_to: Option<OutboundWriter>,
    user_message: Message,
    origin: SteeringOrigin,
}

struct FinishPromptTurn<'a> {
    id: Option<Value>,
    reply_to: Option<&'a OutboundWriter>,
    pre_turn_len: usize,
    session_close_count_before: u64,
    user_message: Message,
    origin: SteeringOrigin,
}

/// A decoded `_session/invoke_plugin_command` request dispatched to a [`SessionWorker`].
pub(crate) struct InvokePluginCommandRequest {
    pub(crate) client_id: ClientId,
    pub(crate) id: Option<Value>,
    pub(crate) reply_to: OutboundWriter,
    pub(crate) plugin: String,
    pub(crate) command: String,
    pub(crate) args: String,
    pub(crate) render: Option<Value>,
}

/// Action requested by `_session/steering`.
pub(crate) enum SteeringAction {
    Enqueue {
        message: SteeringMessage,
        mode: SteeringMode,
    },
    PopLast,
    Promote,
}

/// Control and request messages sent from a client loop to a [`SessionWorker`].
pub(crate) enum SessionCommand {
    Prompt(QueuedPrompt),
    EnqueuePrompt {
        queued: QueuedPrompt,
        cancel: CancellationToken,
        steer_if_busy: bool,
        wake_if_idle: bool,
        delivery_tx: Option<oneshot::Sender<EnqueueDelivery>>,
    },
    Steer {
        id: Option<Value>,
        reply_to: OutboundWriter,
        action: SteeringAction,
    },
    Rewind {
        id: Option<Value>,
        reply_to: OutboundWriter,
        turn_index: usize,
        restore_files: bool,
        files_only: bool,
        force_overwrite: bool,
    },
    Compact {
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        focus: Option<String>,
    },
    Btw {
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        prompt: String,
        btw_id: String,
    },
    DetachTask {
        id: Option<Value>,
        reply_to: OutboundWriter,
    },
    ContextMetadata {
        id: Option<Value>,
        reply_to: OutboundWriter,
    },
    InjectContext {
        id: Option<Value>,
        reply_to: OutboundWriter,
        content: String,
    },
    InvokePluginCommand(InvokePluginCommandRequest),
    SetMode {
        id: Option<Value>,
        reply_to: OutboundWriter,
        mode_id: String,
    },
    SetConfigOption {
        id: Option<Value>,
        reply_to: OutboundWriter,
        config_id: String,
        value: String,
    },
    #[cfg(test)]
    RefreshCommands,
    RefreshPluginManifest {
        plugin_name: String,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
        ack: Option<oneshot::Sender<()>>,
    },
    PluginUnavailable {
        plugin_name: String,
        reason: String,
    },
    PublishPluginNotice(PluginNoticeEvent),
    CancelSession {
        id: Option<Value>,
        reply_to: OutboundWriter,
    },
    CancelRequest {
        client_id: ClientId,
        target_id: Value,
    },
    Close {
        id: Option<Value>,
        reply_to: OutboundWriter,
    },
    CheckAutoClose,
    Shutdown,
}

/// Host callback invoked after a prompt completes to atomically claim idle-detached auto-close
/// under host state. Returns a teardown completion callback when claimed.
pub(crate) type AutoCloseClaimFn = Box<dyn Fn() -> Option<Box<dyn FnOnce() + Send>> + Send + Sync>;

struct AutoCloseState {
    try_claim: AutoCloseClaimFn,
    check_pending: bool,
}

struct CallOnDrop(Option<Box<dyn FnOnce() + Send>>);

impl Drop for CallOnDrop {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            callback();
        }
    }
}

/// Handle retained by [`SessionHost`](crate::host::SessionHost) for an active session worker task.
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
    pub(crate) team: Option<Arc<TeamHandle>>,
    pub(crate) team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    pub(crate) needs_title_update: bool,
    pub(crate) command_catalog: HeadlessCommandCatalog,
    pub(crate) event_bus: Arc<SessionEventBus>,
    pub(crate) client_router: Arc<AttachedClientRouter>,
    pub(crate) output_closed: Option<CancellationToken>,
    pub(crate) runtime_meta: Arc<Mutex<SessionRuntimeMeta>>,
    pub(crate) client_rpc: Option<Arc<PendingClientRpcRegistry>>,
    pub(crate) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(crate) session_lease: Option<SessionLease>,
    pub(crate) initial_cost_micros: Option<i64>,
    pub(crate) client_session_caps: ClientSessionCapabilities,
    pub(crate) daemon_mode: bool,
    pub(crate) try_claim_auto_close: Option<AutoCloseClaimFn>,
    pub(crate) on_exit: Option<Box<dyn FnOnce() + Send>>,
}

/// Spawns a dedicated background worker task for one ACP session.
pub(crate) fn spawn_session_worker(init: SessionWorkerInit) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let mailbox_notify = init
        .daemon_mode
        .then(|| {
            init.team
                .as_ref()
                .and_then(|team| team.mailbox().peer_notify(ROOT_PEER_ID))
        })
        .flatten();
    let worker = SessionWorker {
        session_id: init.session_id,
        session: init.session,
        messages: init.messages,
        permission_rx: init.permission_rx,
        team: init.team,
        team_event_rx: init.team_event_rx,
        mailbox_notify,
        daemon_mode: init.daemon_mode,
        cumulative_usage: Usage::default(),
        cumulative_cost_micros: init.initial_cost_micros,
        latest_context_tokens: 0,
        needs_title_update: init.needs_title_update,
        command_catalog: init.command_catalog,
        prompt_queue: VecDeque::new(),
        cmd_tx: cmd_tx.downgrade(),
        cmd_rx,
        session_cancel: CancellationToken::new(),
        in_flight_commands: Arc::new(InFlightCommandRegistry::new(cmd_tx.downgrade())),
        event_bus: init.event_bus,
        client_router: init.client_router,
        output_closed: init.output_closed,
        runtime_meta: init.runtime_meta,
        client_rpc: init.client_rpc,
        session_store: init.session_store,
        session_lease: init.session_lease,
        client_session_caps: init.client_session_caps,
        auto_close: init.try_claim_auto_close.map(|try_claim| AutoCloseState {
            try_claim,
            check_pending: false,
        }),
        last_published_user_steering: Vec::new(),
        citation_buffer: CitationBuffer::default(),
        cleaned_up: false,
        on_exit: init.on_exit,
    };
    let join = tokio::spawn(worker.run());
    SessionHandle { cmd_tx, join }
}

struct SessionWorker {
    session_id: String,
    session: AcpSession,
    messages: Vec<Message>,
    permission_rx: mpsc::UnboundedReceiver<PendingAcpPermission>,
    team: Option<Arc<TeamHandle>>,
    team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    mailbox_notify: Option<Arc<Notify>>,
    daemon_mode: bool,
    cumulative_usage: Usage,
    cumulative_cost_micros: Option<i64>,
    latest_context_tokens: u64,
    needs_title_update: bool,
    command_catalog: HeadlessCommandCatalog,
    prompt_queue: VecDeque<QueuedWork>,
    cmd_tx: mpsc::WeakUnboundedSender<SessionCommand>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    session_cancel: CancellationToken,
    in_flight_commands: Arc<InFlightCommandRegistry>,
    event_bus: Arc<SessionEventBus>,
    client_router: Arc<AttachedClientRouter>,
    output_closed: Option<CancellationToken>,
    runtime_meta: Arc<Mutex<SessionRuntimeMeta>>,
    client_rpc: Option<Arc<PendingClientRpcRegistry>>,
    session_store: Option<Arc<Mutex<SessionStore>>>,
    session_lease: Option<SessionLease>,
    client_session_caps: ClientSessionCapabilities,
    auto_close: Option<AutoCloseState>,
    last_published_user_steering: Vec<(SteeringMessage, SteeringMode)>,
    citation_buffer: CitationBuffer,
    cleaned_up: bool,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
}

impl SessionWorker {
    pub(super) fn effective_session_caps(&self) -> ClientSessionCapabilities {
        self.client_router
            .attached_session_capabilities()
            .unwrap_or(self.client_session_caps)
    }

    pub(super) fn is_worker_closed(&self) -> bool {
        self.output_closed
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || self.event_bus.is_closed()
    }

    pub(super) fn sync_runtime_meta(&self) {
        let mut meta = lock_unpoisoned(&self.runtime_meta);
        let config = self.session.agent().config();
        meta.model.clone_from(&config.model);
        meta.context_window = config.context_window;
        meta.mode = self.session.agent().session_mode();
        meta.tools = Arc::clone(self.session.agent().tools());
        meta.updated_at_ms = Timestamp::now().as_millisecond();
        if let Ok(modes_json) = serde_json::to_value(build_mode_state(self.session.agent())) {
            meta.modes_json = modes_json;
        }
        if let Ok(config_options_json) = serde_json::to_value(build_config_options(&self.session)) {
            meta.config_options_json = config_options_json;
        }
    }

    pub(super) fn sync_runtime_usage(&self, context_window: Option<u64>) {
        let mut meta = lock_unpoisoned(&self.runtime_meta);
        meta.latest_context_tokens = self.latest_context_tokens;
        meta.context_window = context_window;
        meta.cumulative_cost_micros = self.cumulative_cost_micros;
    }

    async fn run(mut self) {
        let output_closed = self.output_closed.clone();
        loop {
            if self.is_worker_closed() || self.drain_ready_commands().await {
                break;
            }
            if let Some(work) = self.prompt_queue.pop_front() {
                let should_exit = match work {
                    QueuedWork::Prompt(queued) => self.run_prompt(queued).await,
                    QueuedWork::MailboxPrompt(user_message) => {
                        self.run_prompt_turn(PromptTurn {
                            client_id: None,
                            id: None,
                            reply_to: None,
                            user_message,
                            origin: SteeringOrigin::PeerMail,
                        })
                        .await
                    }
                    QueuedWork::Compact {
                        client_id,
                        id,
                        reply_to,
                        focus,
                        mode,
                    } => self.run_compact(client_id, id, reply_to, focus, mode).await,
                };
                if should_exit {
                    break;
                }
                continue;
            }

            let mailbox_notify = self.mailbox_notify.clone();
            let mailbox_wait = mailbox_notify.as_deref().map(Notify::notified);
            tokio::pin!(mailbox_wait);
            if let Some(wait) = mailbox_wait.as_mut().as_pin_mut() {
                wait.enable();
            }
            if self.enqueue_pending_mailbox_turn() {
                continue;
            }
            if self
                .auto_close
                .as_ref()
                .is_some_and(|state| state.check_pending)
            {
                let before = self.session.agent().session_close_hook_count();
                if self.maybe_auto_close_idle_detached(before).await {
                    break;
                }
                if !self.prompt_queue.is_empty() {
                    continue;
                }
            }

            let cmd = tokio::select! {
                biased;
                () = cancelled_or_pending(output_closed.as_ref()) => break,
                Some(pending) = self.permission_rx.recv() => {
                    match self.send_permission_request(pending, true).await {
                        PermissionSendStatus::Closed => break,
                        PermissionSendStatus::Written(_) => {}
                    }
                    continue;
                }
                event = recv_team_event(&mut self.team_event_rx) => {
                    match event {
                        Some(event) => {
                            if self.write_team_event(&event).await == WriteStatus::Closed {
                                break;
                            }
                        }
                        None => {
                            self.team_event_rx = None;
                        }
                    }
                    continue;
                }
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(cmd) => cmd,
                    None => break,
                },
                () = await_optional_notified(mailbox_wait.as_mut()) => {
                    continue;
                }
            };

            if self.handle_idle_command(cmd).await {
                break;
            }
        }

        self.cleanup_session().await;
        if let Some(on_exit) = self.on_exit.take() {
            on_exit();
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

    fn enqueue_pending_mailbox_turn(&mut self) -> bool {
        if self.mailbox_notify.is_none() || self.session_cancel.is_cancelled() {
            return false;
        }
        let Some(team) = &self.team else {
            return false;
        };
        let incoming = team.mailbox().drain_inbox(ROOT_PEER_ID);
        if incoming.is_empty() {
            return false;
        }
        self.prompt_queue
            .push_back(QueuedWork::MailboxPrompt(PeerMessage::to_user_message(
                &incoming,
            )));
        true
    }

    /// Processes a command while no prompt stream is active, returning `true` when the worker
    /// must exit.
    async fn handle_idle_command(&mut self, cmd: SessionCommand) -> bool {
        match cmd {
            SessionCommand::EnqueuePrompt {
                queued,
                cancel,
                steer_if_busy,
                wake_if_idle,
                delivery_tx,
            } => {
                self.handle_enqueue_prompt(
                    queued,
                    &cancel,
                    steer_if_busy,
                    wake_if_idle,
                    delivery_tx,
                    None,
                )
                .await
                    == WriteStatus::Closed
            }

            SessionCommand::Steer { id, reply_to, .. } => {
                let session_id = &self.session_id;
                let msg = format!("session `{session_id}` has no active prompt to steer");
                self.send_error_to(&reply_to, id, RpcError::invalid_request(msg))
                    .await
                    == WriteStatus::Closed
            }

            SessionCommand::Rewind {
                id,
                reply_to,
                turn_index,
                restore_files,
                files_only,
                force_overwrite,
            } => {
                self.handle_rewind(
                    &reply_to,
                    id,
                    turn_index,
                    restore_files,
                    files_only,
                    force_overwrite,
                )
                .await
                    == WriteStatus::Closed
            }

            SessionCommand::DetachTask { id, reply_to } => {
                let result = serde_json::to_value(SessionDetachTaskResult { detached: false })
                    .expect("serialize detach result");
                self.send_optional_result(&reply_to, id, result).await
            }

            SessionCommand::InjectContext {
                id,
                reply_to,
                content,
            } => self.handle_inject_context(&reply_to, id, content).await == WriteStatus::Closed,

            SessionCommand::CancelSession { id, reply_to } => {
                self.in_flight_commands.cancel_all();
                self.client_router.deny_session_scoped_permissions().await;
                if let Some(id) = id
                    && self.send_result_to(&reply_to, id, json!({})).await == WriteStatus::Closed
                {
                    return true;
                }
                self.cancel_queued_prompts().await == WriteStatus::Closed
            }

            SessionCommand::CancelRequest {
                client_id,
                target_id,
            } => {
                if self
                    .in_flight_commands
                    .cancel_request(client_id, &target_id)
                {
                    return self.is_worker_closed();
                }
                self.cancel_queued_prompt_by_id(client_id, &target_id).await == WriteStatus::Closed
            }

            SessionCommand::Close { id, reply_to } => {
                self.handle_close_idle(&reply_to, id).await;
                true
            }

            SessionCommand::CheckAutoClose => {
                if let Some(state) = &mut self.auto_close {
                    state.check_pending = true;
                }
                false
            }

            SessionCommand::Shutdown => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                self.cleanup_session().await;
                true
            }

            shared => self.handle_shared_command(shared).await == WriteStatus::Closed,
        }
    }

    async fn handle_close_idle(&mut self, reply_to: &OutboundWriter, id: Option<Value>) {
        self.session_cancel.cancel();
        _ = self.cancel_queued_prompts().await;
        self.cleanup_session().await;
        self.session.agent().run_session_close_hooks().await;
        self.session_lease = None;
        if let Some(id) = id {
            let result = serde_json::to_value(SessionCloseResult {
                closed: true,
                detached: false,
                remaining_clients: 0,
            })
            .expect("serialize close result");
            _ = self.send_result_to(reply_to, id, result).await;
        }
    }

    /// Processes commands whose behavior is identical whether the worker is idle or in flight.
    async fn handle_shared_command(&mut self, cmd: SessionCommand) -> WriteStatus {
        match cmd {
            SessionCommand::Prompt(queued) => self.handle_prompt_submission(queued).await,

            SessionCommand::Compact {
                client_id,
                id,
                reply_to,
                focus,
            } => {
                self.prompt_queue.push_back(QueuedWork::Compact {
                    client_id,
                    id,
                    reply_to,
                    focus,
                    mode: CompactReplyMode::Rpc,
                });
                self.write_status()
            }

            SessionCommand::Btw {
                client_id,
                id,
                reply_to,
                prompt,
                btw_id,
            } => {
                self.spawn_btw_task(client_id, id, reply_to, prompt, btw_id)
                    .await
            }

            SessionCommand::ContextMetadata { id, reply_to } => {
                self.handle_context_metadata(&reply_to, id).await
            }

            SessionCommand::InvokePluginCommand(req) => {
                self.spawn_invoke_plugin_command_rpc(req).await
            }

            SessionCommand::SetMode {
                id,
                reply_to,
                mode_id,
            } => self.handle_set_mode(&reply_to, id, &mode_id).await,

            SessionCommand::SetConfigOption {
                id,
                reply_to,
                config_id,
                value,
            } => {
                self.handle_set_config_option(&reply_to, id, &config_id, &value)
                    .await
            }

            #[cfg(test)]
            SessionCommand::RefreshCommands => self.refresh_commands().await,

            SessionCommand::RefreshPluginManifest {
                plugin_name,
                refreshed_prompt_sections,
                ack,
            } => {
                let status = self
                    .apply_plugin_manifest_refresh(&plugin_name, refreshed_prompt_sections)
                    .await;
                if let Some(ack) = ack {
                    _ = ack.send(());
                }
                status
            }

            SessionCommand::PluginUnavailable {
                plugin_name,
                reason,
            } => self.handle_plugin_unavailable(&plugin_name, &reason).await,

            SessionCommand::PublishPluginNotice(event) => self.write_plugin_notice(&event).await,

            _ => unreachable!("non-shared command routed before handle_shared_command"),
        }
    }

    /// Executes one queued prompt turn and returns `true` when the worker must exit.
    async fn run_prompt(&mut self, queued: QueuedPrompt) -> bool {
        self.run_prompt_turn(PromptTurn {
            client_id: Some(queued.client_id),
            id: queued.id,
            reply_to: Some(queued.reply_to),
            user_message: queued.user_message,
            origin: SteeringOrigin::User,
        })
        .await
    }

    async fn run_prompt_turn(&mut self, turn: PromptTurn) -> bool {
        let PromptTurn {
            client_id,
            id,
            reply_to,
            user_message,
            origin,
        } = turn;
        let pre_turn_len = self.messages.len();
        let mut turn_messages = Vec::with_capacity(pre_turn_len + 1);
        turn_messages.extend(self.messages.iter().cloned());
        turn_messages.push(user_message.clone());

        self.last_published_user_steering.clear();
        self.citation_buffer = CitationBuffer::default();
        self.event_bus.mark_turn_start();
        lock_unpoisoned(&self.runtime_meta).is_running = true;

        if origin == SteeringOrigin::PeerMail
            && publish_user_message_chunks(
                UpdateSink::Bus(&self.event_bus),
                &self.session_id,
                &user_message,
            )
            .await
                == WriteStatus::Closed
        {
            return self.finalize_prompt_turn(true).await;
        }

        let cancel = CancellationToken::new();
        let detach = DetachHandle::new();
        let (steering_tx, steering_rx) = steering_channel();
        if let Some(team) = &self.team {
            team.mailbox()
                .rebind_and_replay(ROOT_PEER_ID, steering_tx.clone());
        }
        let session_close_count_before = self.session.agent().session_close_hook_count();
        let tools = Arc::clone(self.session.agent().tools());
        let stream = self.session.agent().run(
            turn_messages,
            RunOptions::default()
                .with_cancel(cancel.clone())
                .with_detach(detach.clone())
                .with_steering(steering_rx)
                .with_prompt_origin(origin),
        );

        let outcome = self
            .drive_prompt_stream(
                client_id.zip(id.as_ref()),
                &tools,
                stream,
                cancel,
                steering_tx,
                detach,
            )
            .await;

        let peer_mail_injected = outcome.peer_mail_injected();
        if peer_mail_injected > 0
            && let Some(team) = &self.team
        {
            team.mailbox()
                .prune_inbox_prefix(ROOT_PEER_ID, peer_mail_injected);
        }

        if self.in_flight_commands.is_empty() && self.team.is_none() {
            while let Ok(stale) = self.permission_rx.try_recv() {
                stale.respond(PermissionDecision::Deny);
            }
        }

        let should_exit = self
            .handle_prompt_outcome(
                outcome,
                FinishPromptTurn {
                    id,
                    reply_to: reply_to.as_ref(),
                    pre_turn_len,
                    session_close_count_before,
                    user_message,
                    origin,
                },
            )
            .await;

        if self.finalize_prompt_turn(should_exit).await {
            return true;
        }
        self.maybe_auto_close_idle_detached(session_close_count_before)
            .await
    }

    async fn drive_prompt_stream(
        &mut self,
        active_request: Option<(ClientId, &Value)>,
        tools: &ToolRegistry,
        mut stream: AgentEventStream,
        cancel: CancellationToken,
        steering_tx: ox_core::agent::SteeringSender,
        detach: DetachHandle,
    ) -> PromptOutcome {
        let mut active_perm_ids: HashSet<String> = HashSet::new();
        let config = self.session.agent().config();
        let mut state = ActiveTurnState {
            context_window: config.context_window,
            pricing: config.pricing,
            ..ActiveTurnState::default()
        };
        let output_closed = self.output_closed.clone();

        let control = loop {
            tokio::select! {
                biased;

                () = cancelled_or_pending(output_closed.as_ref()) => {
                    break WorkerControl::OutputClosed;
                }

                event = stream.next() => {
                    match self
                        .handle_stream_event(
                            event,
                            tools,
                            &steering_tx,
                            &mut active_perm_ids,
                            &mut state,
                        )
                        .await
                    {
                        StreamStep::Continue => {}
                        StreamStep::Finish(outcome) => return outcome,
                        StreamStep::Stop(control) => break control,
                    }
                }

                Some(pending) = self.permission_rx.recv() => {
                    let is_prompt_owned = pending.is_root && pending.tool_call_id.is_some();
                    match self.send_permission_request(pending, !is_prompt_owned).await {
                        PermissionSendStatus::Closed => break WorkerControl::OutputClosed,
                        PermissionSendStatus::Written(Some(req_id)) => {
                            if is_prompt_owned {
                                active_perm_ids.insert(req_id);
                            }
                        }
                        PermissionSendStatus::Written(None) => {}
                    }
                }

                event = recv_team_event(&mut self.team_event_rx) => {
                    match event {
                        Some(event) => {
                            if self.write_team_event(&event).await == WriteStatus::Closed {
                                break WorkerControl::OutputClosed;
                            }
                        }
                        None => {
                            self.team_event_rx = None;
                        }
                    }
                }

                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break WorkerControl::Shutdown;
                    };
                    if let Some(control) = self
                        .handle_in_flight_command(
                            cmd,
                            active_request,
                            Some(&steering_tx),
                            Some(&detach),
                        )
                        .await
                    {
                        break control;
                    }
                }
            }
        };

        self.cancel_and_drain(
            &cancel,
            &steering_tx,
            &mut active_perm_ids,
            &mut stream,
            state,
            control,
        )
        .await
    }

    async fn cancel_and_drain(
        &mut self,
        cancel: &CancellationToken,
        steering_tx: &SteeringSender,
        active_perm_ids: &mut HashSet<String>,
        stream: &mut AgentEventStream,
        mut state: ActiveTurnState,
        control: WorkerControl,
    ) -> PromptOutcome {
        if matches!(control, WorkerControl::Close(..)) {
            self.session.agent().mark_closing();
        }
        self.deny_active_permissions(active_perm_ids).await;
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
                            Some(AgentEvent::SteeringInjected { origin, .. }) => {
                                state.saw_steering_injected = true;
                                if origin == SteeringOrigin::PeerMail {
                                    state.peer_mail_injected += 1;
                                } else {
                                    _ = self.sync_steering_queue_update(steering_tx).await;
                                }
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
                        let is_prompt_owned = pending.is_root && pending.tool_call_id.is_some();
                        if !matches!(control, WorkerControl::CancelActivePrompt)
                            || is_prompt_owned
                            || (self.in_flight_commands.is_empty() && self.team.is_none())
                        {
                            pending.respond(PermissionDecision::Deny);
                        } else {
                            _ = self.send_permission_request(pending, true).await;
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
            peer_mail_injected: state.peer_mail_injected,
            prompt_rejected,
            control,
        })
    }

    async fn deny_active_permissions(&mut self, active_perm_ids: &mut HashSet<String>) {
        for req_id in active_perm_ids.drain() {
            self.client_router.deny_permission(&req_id).await;
        }
    }

    async fn handle_stream_event(
        &mut self,
        event: Option<AgentEvent>,
        tools: &ToolRegistry,
        steering_tx: &SteeringSender,
        active_perm_ids: &mut HashSet<String>,
        state: &mut ActiveTurnState,
    ) -> StreamStep {
        let Some(event) = event else {
            _ = self.flush_pending_citations().await;
            self.deny_active_permissions(active_perm_ids).await;
            return StreamStep::Finish(PromptOutcome::Done(CompletedPromptTurn {
                stop_reason: "end_turn",
                final_messages: None,
                turn_usage: state.turn_usage,
                compacted: state.compacted,
                saw_steering_injected: state.saw_steering_injected,
                peer_mail_injected: state.peer_mail_injected,
                prompt_rejected: false,
                control: WorkerControl::Continue,
            }));
        };

        match event {
            AgentEvent::Done {
                reason, messages, ..
            } => {
                _ = self.flush_pending_citations().await;
                self.deny_active_permissions(active_perm_ids).await;
                StreamStep::Finish(PromptOutcome::Done(CompletedPromptTurn {
                    stop_reason: map_stop_reason(&reason),
                    final_messages: Some(messages),
                    turn_usage: state.turn_usage,
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    peer_mail_injected: state.peer_mail_injected,
                    prompt_rejected: false,
                    control: WorkerControl::Continue,
                }))
            }

            AgentEvent::PromptRejected { reason } => {
                self.deny_active_permissions(active_perm_ids).await;
                StreamStep::Finish(PromptOutcome::Error {
                    message: format!("Blocked by hook: {reason}"),
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    saw_assistant_output: state.saw_assistant_output,
                    peer_mail_injected: state.peer_mail_injected,
                })
            }

            AgentEvent::Error(message) => {
                self.deny_active_permissions(active_perm_ids).await;
                StreamStep::Finish(PromptOutcome::Error {
                    message,
                    compacted: state.compacted,
                    saw_steering_injected: state.saw_steering_injected,
                    saw_assistant_output: state.saw_assistant_output,
                    peer_mail_injected: state.peer_mail_injected,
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
                if matches!(
                    other,
                    AgentEvent::SteeringInjected {
                        origin: SteeringOrigin::PeerMail,
                        ..
                    }
                ) {
                    state.peer_mail_injected += 1;
                }
                let sync_steering_queue = matches!(
                    other,
                    AgentEvent::SteeringInjected {
                        origin: SteeringOrigin::User,
                        ..
                    } | AgentEvent::SteeringRejected { .. }
                );
                state.saw_assistant_output |= is_assistant_output(&other);
                if self
                    .write_agent_update(tools, &mut state.tool_calls, other)
                    .await
                    == WriteStatus::Closed
                {
                    return StreamStep::Stop(WorkerControl::OutputClosed);
                }
                if sync_steering_queue
                    && self.sync_steering_queue_update(steering_tx).await == WriteStatus::Closed
                {
                    return StreamStep::Stop(WorkerControl::OutputClosed);
                }
                StreamStep::Continue
            }
        }
    }

    async fn handle_in_flight_command(
        &mut self,
        cmd: SessionCommand,
        active_request: Option<(ClientId, &Value)>,
        steering_tx: Option<&SteeringSender>,
        detach: Option<&DetachHandle>,
    ) -> Option<WorkerControl> {
        match cmd {
            SessionCommand::EnqueuePrompt {
                queued,
                cancel,
                steer_if_busy,
                wake_if_idle,
                delivery_tx,
            } => (self
                .handle_enqueue_prompt(
                    queued,
                    &cancel,
                    steer_if_busy,
                    wake_if_idle,
                    delivery_tx,
                    steering_tx,
                )
                .await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::Steer {
                id,
                reply_to,
                action,
            } => (self
                .handle_in_flight_steer(id, &reply_to, action, steering_tx)
                .await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::Rewind { id, reply_to, .. } => (self
                .send_error_to(
                    &reply_to,
                    id,
                    RpcError::invalid_request("cannot rewind while a prompt turn is active"),
                )
                .await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::DetachTask { id, reply_to } => {
                let detached = detach.is_some_and(DetachHandle::request_detach);
                let result = serde_json::to_value(SessionDetachTaskResult { detached })
                    .expect("serialize detach result");
                self.send_optional_result(&reply_to, id, result)
                    .await
                    .then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::InjectContext { id, reply_to, .. } => (self
                .send_error_to(
                    &reply_to,
                    id,
                    RpcError::invalid_request("cannot inject context while a turn is running"),
                )
                .await
                == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),

            SessionCommand::CancelSession { id, reply_to } => {
                if let Some(cancel_id) = id
                    && self.send_result_to(&reply_to, cancel_id, json!({})).await
                        == WriteStatus::Closed
                {
                    return Some(WorkerControl::OutputClosed);
                }
                Some(WorkerControl::CancelSession)
            }

            SessionCommand::CancelRequest {
                client_id,
                target_id,
            } => {
                if active_request == Some((client_id, &target_id)) {
                    return Some(WorkerControl::CancelActivePrompt);
                }
                if self
                    .in_flight_commands
                    .cancel_request(client_id, &target_id)
                {
                    return self
                        .is_worker_closed()
                        .then_some(WorkerControl::OutputClosed);
                }
                (self.cancel_queued_prompt_by_id(client_id, &target_id).await
                    == WriteStatus::Closed)
                    .then_some(WorkerControl::OutputClosed)
            }

            SessionCommand::Close { id, reply_to } => Some(WorkerControl::Close(id, reply_to)),

            SessionCommand::CheckAutoClose => {
                if let Some(state) = &mut self.auto_close {
                    state.check_pending = true;
                }
                None
            }

            SessionCommand::Shutdown => Some(WorkerControl::Shutdown),

            shared => (self.handle_shared_command(shared).await == WriteStatus::Closed)
                .then_some(WorkerControl::OutputClosed),
        }
    }

    async fn handle_in_flight_steer(
        &mut self,
        id: Option<Value>,
        reply_to: &OutboundWriter,
        action: SteeringAction,
        steering_tx: Option<&SteeringSender>,
    ) -> WriteStatus {
        let Some(tx) = steering_tx else {
            let session_id = &self.session_id;
            let msg = format!("session `{session_id}` has no active prompt to steer");
            return self
                .send_error_to(reply_to, id, RpcError::invalid_request(msg))
                .await;
        };

        let result = if tx.is_closed() {
            None
        } else {
            match action {
                SteeringAction::Enqueue { message, mode } => {
                    if tx.send(message, mode).is_err() {
                        None
                    } else {
                        if self.sync_steering_queue_update(tx).await == WriteStatus::Closed {
                            return WriteStatus::Closed;
                        }
                        Some(json!({}))
                    }
                }

                SteeringAction::PopLast => {
                    if let Some((msg, _mode)) = tx.pop_last_user() {
                        if self.sync_steering_queue_update(tx).await == WriteStatus::Closed {
                            return WriteStatus::Closed;
                        }
                        let content = encode_user_content_blocks(msg.display_content());
                        Some(json!({ "message": { "content": content } }))
                    } else {
                        Some(json!({ "message": Value::Null }))
                    }
                }

                SteeringAction::Promote => {
                    let promoted = tx.promote_user_interrupt();
                    if promoted && self.sync_steering_queue_update(tx).await == WriteStatus::Closed
                    {
                        return WriteStatus::Closed;
                    }
                    Some(json!({ "promoted": promoted }))
                }
            }
        };

        let Some(result) = result else {
            let session_id = &self.session_id;
            let msg = format!("session `{session_id}` prompt is no longer accepting steering");
            return self
                .send_error_to(reply_to, id, RpcError::invalid_request(msg))
                .await;
        };

        match id {
            Some(id) => self.send_result_to(reply_to, id, result).await,
            None => self.write_status(),
        }
    }

    async fn sync_steering_queue_update(&mut self, steering_tx: &SteeringSender) -> WriteStatus {
        let current = steering_tx.snapshot_user();
        if current == self.last_published_user_steering {
            return self.write_status();
        }
        let status = self.write_steering_queue_update(&current).await;
        self.last_published_user_steering = current;
        status
    }

    async fn clear_published_steering_queue(&mut self) -> WriteStatus {
        if self.last_published_user_steering.is_empty() {
            return self.write_status();
        }
        self.last_published_user_steering.clear();
        self.write_steering_queue_update(&[]).await
    }

    async fn handle_prompt_outcome(
        &mut self,
        outcome: PromptOutcome,
        ctx: FinishPromptTurn<'_>,
    ) -> bool {
        match outcome {
            PromptOutcome::Error {
                message,
                compacted,
                saw_steering_injected,
                saw_assistant_output,
                ..
            } => {
                if compacted || saw_steering_injected {
                    self.reload_session_messages(ctx.user_message, ctx.origin)
                        .await;
                } else if saw_assistant_output {
                    self.persist_submitted_user_message(ctx.user_message, ctx.origin)
                        .await;
                }
                if let Some(reply_to) = ctx.reply_to {
                    if self.write_turn_complete().await == WriteStatus::Closed {
                        return true;
                    }
                    self.send_error_to(reply_to, ctx.id, RpcError::internal_error(message))
                        .await
                        == WriteStatus::Closed
                } else {
                    tracing::warn!(
                        session_id = %self.session_id,
                        error = %message,
                        "out-of-band prompt turn failed"
                    );
                    if self.write_warning_notice(&message, &message).await == WriteStatus::Closed {
                        return true;
                    }
                    self.write_turn_complete().await == WriteStatus::Closed
                }
            }

            PromptOutcome::Done(done) => self.finish_prompt_turn(ctx, done).await,
        }
    }

    async fn finish_prompt_turn(
        &mut self,
        ctx: FinishPromptTurn<'_>,
        done: CompletedPromptTurn,
    ) -> bool {
        let FinishPromptTurn {
            id,
            reply_to,
            pre_turn_len,
            session_close_count_before,
            user_message,
            origin,
        } = ctx;
        let CompletedPromptTurn {
            stop_reason,
            final_messages,
            turn_usage,
            compacted,
            saw_steering_injected,
            prompt_rejected,
            control,
            ..
        } = done;

        if let Some(updated) = final_messages {
            let (updated, persist_err) = if let Some(store) = &self.session_store {
                let session_id = self.session_id.clone();
                with_session_store(store, move |guard| {
                    let err = guard
                        .append_turn_messages(&session_id, &updated, pre_turn_len, compacted)
                        .err();
                    (updated, err)
                })
                .await
            } else {
                (updated, None)
            };
            if let Some(err) = persist_err {
                if stop_reason == "cancelled" || matches!(control, WorkerControl::OutputClosed) {
                    tracing::warn!(
                        session_id = %self.session_id,
                        error = %err,
                        "failed to persist ACP turn messages"
                    );
                } else {
                    return self
                        .handle_persist_turn_error(
                            reply_to,
                            id,
                            err,
                            session_close_count_before,
                            control,
                        )
                        .await;
                }
            }
            self.maybe_update_session_title(&user_message, origin).await;
            self.messages = updated;
        } else if compacted || saw_steering_injected {
            self.reload_session_messages(user_message, origin).await;
        } else if !prompt_rejected {
            self.persist_submitted_user_message(user_message, origin)
                .await;
        }

        if matches!(control, WorkerControl::OutputClosed) {
            return true;
        }
        if !control.is_terminating() && self.write_turn_complete().await == WriteStatus::Closed {
            return true;
        }

        if let (Some(reply_to), Some(id)) = (reply_to, id) {
            let mut result = json!({ "stopReason": stop_reason });
            if let Some(usage) = turn_usage {
                result["usage"] = build_prompt_response_usage(usage);
            }
            if self.send_result_to(reply_to, id, result).await == WriteStatus::Closed {
                return true;
            }
        }

        self.finish_worker_control(session_close_count_before, control)
            .await
    }

    async fn handle_persist_turn_error(
        &mut self,
        reply_to: Option<&OutboundWriter>,
        id: Option<Value>,
        err: ox_core::session::SessionError,
        session_close_count_before: u64,
        control: WorkerControl,
    ) -> bool {
        let msg = format!("failed to persist turn messages: {err}");
        if let Some(reply_to) = reply_to {
            if !control.is_terminating() && self.write_turn_complete().await == WriteStatus::Closed
            {
                return true;
            }
            if self
                .send_error_to(reply_to, id, crate::internal_error(msg))
                .await
                == WriteStatus::Closed
            {
                return true;
            }
        } else {
            tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "failed to persist out-of-band ACP turn messages"
            );
            if self.write_warning_notice(&msg, &msg).await == WriteStatus::Closed {
                return true;
            }
            if !control.is_terminating() && self.write_turn_complete().await == WriteStatus::Closed
            {
                return true;
            }
        }
        self.finish_worker_control(session_close_count_before, control)
            .await
    }

    async fn finish_worker_control(
        &mut self,
        session_close_count_before: u64,
        control: WorkerControl,
    ) -> bool {
        match control {
            WorkerControl::Continue | WorkerControl::CancelActivePrompt => self.is_worker_closed(),

            WorkerControl::CancelSession => {
                self.in_flight_commands.cancel_all();
                self.client_router.deny_session_scoped_permissions().await;
                self.cancel_queued_prompts().await == WriteStatus::Closed
            }

            WorkerControl::OutputClosed => {
                self.cleanup_session().await;
                true
            }

            WorkerControl::Close(close_id, close_reply_to) => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                self.cleanup_session().await;
                if self.session.agent().session_close_hook_count() == session_close_count_before {
                    self.session.agent().run_session_close_hooks().await;
                }
                self.session_lease = None;
                if let Some(cid) = close_id {
                    let result = serde_json::to_value(SessionCloseResult {
                        closed: true,
                        detached: false,
                        remaining_clients: 0,
                    })
                    .expect("serialize close result");
                    _ = self.send_result_to(&close_reply_to, cid, result).await;
                }
                true
            }

            WorkerControl::Shutdown => {
                self.session_cancel.cancel();
                _ = self.cancel_queued_prompts().await;
                self.cleanup_session().await;
                true
            }
        }
    }

    async fn finalize_prompt_turn(&mut self, mut should_exit: bool) -> bool {
        if should_exit {
            self.last_published_user_steering.clear();
        } else if self.clear_published_steering_queue().await == WriteStatus::Closed {
            should_exit = true;
        }

        self.event_bus.finish_turn(self.messages.clone());
        {
            let mut meta = lock_unpoisoned(&self.runtime_meta);
            meta.is_running = false;
            meta.updated_at_ms = Timestamp::now().as_millisecond();
        }
        should_exit
    }

    async fn maybe_auto_close_idle_detached(&mut self, session_close_count_before: u64) -> bool {
        if self.drain_ready_commands().await {
            return true;
        }
        if let Some(state) = &mut self.auto_close {
            state.check_pending = false;
        }
        _ = self.enqueue_pending_mailbox_turn();
        if !self.prompt_queue.is_empty()
            || !self.in_flight_commands.is_empty()
            || self.client_router.attached_client_count() > 0
        {
            return false;
        }
        let Some(teardown_complete) = self
            .auto_close
            .as_ref()
            .and_then(|state| (state.try_claim)())
        else {
            return false;
        };
        let _teardown_guard = CallOnDrop(Some(teardown_complete));

        // Close and drain any commands buffered after `drain_ready_commands`: reply to client RPC
        // requests with an error while dropping `EnqueuePrompt` silently so `SessionHost` reloads
        // cleanly from SQLite.
        self.cmd_rx.close();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.reject_drained_command_on_auto_close(cmd).await;
        }

        self.session_cancel.cancel();
        self.cleanup_session().await;
        if self.session.agent().session_close_hook_count() == session_close_count_before {
            self.session.agent().run_session_close_hooks().await;
        }
        self.session_lease = None;
        self.on_exit = None;
        true
    }

    async fn reject_drained_command_on_auto_close(&mut self, cmd: SessionCommand) {
        let session_id = &self.session_id;
        let unknown_session_msg = format!("unknown session `{session_id}`");
        match cmd {
            SessionCommand::EnqueuePrompt { .. }
            | SessionCommand::RefreshPluginManifest { .. }
            | SessionCommand::PluginUnavailable { .. }
            | SessionCommand::PublishPluginNotice(_)
            | SessionCommand::CancelRequest { .. }
            | SessionCommand::CheckAutoClose
            | SessionCommand::Shutdown => {}

            #[cfg(test)]
            SessionCommand::RefreshCommands => {}

            SessionCommand::Steer { id, reply_to, .. } => {
                let err = RpcError::invalid_request(unknown_session_msg);
                _ = self.send_error_to(&reply_to, id, err).await;
            }

            SessionCommand::Prompt(queued) => {
                let err = RpcError::invalid_params(unknown_session_msg);
                _ = self.send_error_to(&queued.reply_to, queued.id, err).await;
            }

            SessionCommand::InvokePluginCommand(req) => {
                let err = RpcError::invalid_params(unknown_session_msg);
                _ = self.send_error_to(&req.reply_to, req.id, err).await;
            }

            SessionCommand::Rewind { id, reply_to, .. }
            | SessionCommand::Compact { id, reply_to, .. }
            | SessionCommand::Btw { id, reply_to, .. }
            | SessionCommand::DetachTask { id, reply_to }
            | SessionCommand::ContextMetadata { id, reply_to }
            | SessionCommand::InjectContext { id, reply_to, .. }
            | SessionCommand::SetMode { id, reply_to, .. }
            | SessionCommand::SetConfigOption { id, reply_to, .. }
            | SessionCommand::CancelSession { id, reply_to }
            | SessionCommand::Close { id, reply_to } => {
                let err = RpcError::invalid_params(unknown_session_msg);
                _ = self.send_error_to(&reply_to, id, err).await;
            }
        }
    }

    async fn cleanup_session(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.session_cancel.cancel();
        self.shutdown_team().await;
        if let Some(rpc) = &self.client_rpc {
            rpc.cancel_for_session(&self.session_id);
        }
        self.session.run_shutdown().await;
        if let Some(rpc) = &self.client_rpc {
            rpc.cancel_for_session(&self.session_id);
        }
        self.client_router.deny_all_permissions().await;
        self.client_router.cancel_all_elicitations().await;
        while let Ok(stale) = self.permission_rx.try_recv() {
            stale.respond(PermissionDecision::Deny);
        }
    }

    async fn shutdown_team(&mut self) {
        self.mailbox_notify = None;
        let Some(team) = self.team.take() else {
            self.team_event_rx = None;
            return;
        };
        self.client_router.deny_session_scoped_permissions().await;
        let shutdown = team.shutdown_all();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                Some(pending) = self.permission_rx.recv() => {
                    pending.respond(PermissionDecision::Deny);
                }
            }
        }
        team.mailbox().unregister(ROOT_PEER_ID);
        self.team_event_rx = None;
    }

    async fn handle_enqueue_prompt(
        &mut self,
        queued: QueuedPrompt,
        cancel: &CancellationToken,
        steer_if_busy: bool,
        wake_if_idle: bool,
        delivery_tx: Option<oneshot::Sender<EnqueueDelivery>>,
        steering_tx: Option<&SteeringSender>,
    ) -> WriteStatus {
        if cancel.is_cancelled() {
            if let Some(tx) = delivery_tx {
                _ = tx.send(EnqueueDelivery::SessionNotFound);
            }
            return match queued.id {
                Some(id) => {
                    self.send_result_to(&queued.reply_to, id, json!({ "stopReason": "cancelled" }))
                        .await
                }
                None => self.write_status(),
            };
        }
        if steer_if_busy
            && let Some(tx) = steering_tx
            && tx
                .send(
                    SteeringMessage::blocks(queued.user_message.content.clone()),
                    SteeringMode::Queue,
                )
                .is_ok()
        {
            if let Some(reply) = delivery_tx {
                _ = reply.send(EnqueueDelivery::QueuedSteering);
            }
            return self.sync_steering_queue_update(tx).await;
        }
        if !wake_if_idle {
            if let Some(tx) = delivery_tx {
                _ = tx.send(EnqueueDelivery::SessionNotFound);
            }
            return self.write_status();
        }
        self.prompt_queue.push_back(QueuedWork::Prompt(queued));
        if let Some(tx) = delivery_tx {
            _ = tx.send(EnqueueDelivery::StartedTurn);
        }
        self.write_status()
    }

    async fn cancel_queued_prompts(&mut self) -> WriteStatus {
        while let Some(work) = self.prompt_queue.pop_front() {
            if let Some((Some(id), reply_to, cancelled)) = work.into_cancel_reply()
                && self.send_result_to(&reply_to, id, cancelled).await == WriteStatus::Closed
            {
                return WriteStatus::Closed;
            }
        }
        self.write_status()
    }

    async fn cancel_queued_prompt_by_id(
        &mut self,
        client_id: ClientId,
        target_id: &Value,
    ) -> WriteStatus {
        if let Some(pos) = self
            .prompt_queue
            .iter()
            .position(|work| work.matches_request(client_id, target_id))
            && let Some(removed) = self.prompt_queue.remove(pos)
            && let Some((Some(removed_id), reply_to, cancelled)) = removed.into_cancel_reply()
        {
            return self.send_result_to(&reply_to, removed_id, cancelled).await;
        }
        self.write_status()
    }

    async fn handle_inject_context(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        content: String,
    ) -> WriteStatus {
        let msg = Message::user(content);
        let (msg, persist_err) = if let Some(store) = &self.session_store {
            let session_id = self.session_id.clone();
            with_session_store(store, move |guard| {
                let err = guard.append_message(&session_id, &msg).err();
                (msg, err)
            })
            .await
        } else {
            (msg, None)
        };
        if let Some(err) = persist_err {
            return self
                .send_error_to(
                    reply_to,
                    id,
                    crate::internal_error(format!("failed to persist injected context: {err}")),
                )
                .await;
        }
        self.messages.push(msg);
        self.event_bus.set_committed_messages(self.messages.clone());
        lock_unpoisoned(&self.runtime_meta).updated_at_ms = Timestamp::now().as_millisecond();

        let result = serde_json::to_value(SessionInjectContextResult {
            message_count: self.messages.len(),
        })
        .expect("serialize inject context result");
        match id {
            Some(id) => self.send_result_to(reply_to, id, result).await,
            None => self.write_status(),
        }
    }

    async fn handle_set_mode(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        mode_id: &str,
    ) -> WriteStatus {
        let outcome = match apply_session_mode(self.session.agent_mut(), mode_id) {
            Ok(outcome) => outcome,
            Err(err) => return self.send_error_to(reply_to, id, err).await,
        };
        self.sync_runtime_meta();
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
            Some(id) => self.send_result_to(reply_to, id, json!({})).await,
            None => self.write_status(),
        }
    }

    async fn handle_set_config_option(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        config_id: &str,
        value: &str,
    ) -> WriteStatus {
        let outcome = match apply_config_option(&mut self.session, config_id, value) {
            Ok(outcome) => outcome,
            Err(err) => return self.send_error_to(reply_to, id, err).await,
        };
        self.sync_runtime_meta();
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
                self.send_result_to(reply_to, id, json!({ "configOptions": config_options }))
                    .await
            }
            None => self.write_status(),
        }
    }

    async fn persist_submitted_user_message(
        &mut self,
        user_message: Message,
        origin: SteeringOrigin,
    ) {
        let user_message = if let Some(store) = &self.session_store {
            let session_id = self.session_id.clone();
            let (user_message, res) = with_session_store(store, move |guard| {
                let res = guard.append_message(&session_id, &user_message);
                (user_message, res)
            })
            .await;
            if let Err(err) = res {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "failed to persist ACP prompt message"
                );
            }
            user_message
        } else {
            user_message
        };
        self.maybe_update_session_title(&user_message, origin).await;
        self.messages.push(user_message);
    }

    async fn maybe_update_session_title(&mut self, user_message: &Message, origin: SteeringOrigin) {
        if !self.needs_title_update || origin == SteeringOrigin::PeerMail {
            return;
        }
        let Some(title) = derive_session_title_from_message(user_message) else {
            return;
        };
        if let Some(store) = &self.session_store {
            let session_id = self.session_id.clone();
            let title_for_db = title.clone();
            if let Err(err) = with_session_store(store, move |guard| {
                guard.update_title(&session_id, &title_for_db)
            })
            .await
            {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "failed to update ACP session title"
                );
            }
        }
        lock_unpoisoned(&self.runtime_meta).title = Some(title);
        self.needs_title_update = false;
    }

    async fn reload_session_messages(&mut self, user_message: Message, origin: SteeringOrigin) {
        self.maybe_update_session_title(&user_message, origin).await;
        let reloaded = if let Some(store) = &self.session_store {
            let session_id = self.session_id.clone();
            Some(
                with_session_store(store, move |guard| {
                    guard.load_hydrated_active_messages(&session_id)
                })
                .await,
            )
        } else {
            None
        };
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

#[derive(Default)]
pub(super) struct CitationBuffer {
    pub(super) pending: Vec<Value>,
    pub(super) wrote_text: bool,
}

#[derive(Default)]
struct ActiveTurnState {
    tool_calls: HashMap<String, InFlightToolCall>,
    compacted: bool,
    saw_steering_injected: bool,
    peer_mail_injected: usize,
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
    Close(Option<Value>, OutboundWriter),
    Shutdown,
    OutputClosed,
}

impl WorkerControl {
    const fn is_terminating(&self) -> bool {
        matches!(self, Self::Close(..) | Self::Shutdown | Self::OutputClosed)
    }
}

struct CompletedPromptTurn {
    stop_reason: &'static str,
    final_messages: Option<Vec<Message>>,
    turn_usage: Option<Usage>,
    compacted: bool,
    saw_steering_injected: bool,
    peer_mail_injected: usize,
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
        peer_mail_injected: usize,
    },
}

impl PromptOutcome {
    const fn peer_mail_injected(&self) -> usize {
        match self {
            Self::Done(done) => done.peer_mail_injected,
            Self::Error {
                peer_mail_injected, ..
            } => *peer_mail_injected,
        }
    }
}

pub(super) async fn recv_team_event(
    rx: &mut Option<mpsc::UnboundedReceiver<TeamEvent>>,
) -> Option<TeamEvent> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn cancelled_or_pending(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn await_optional_notified(wait: Pin<&mut Option<tokio::sync::futures::Notified<'_>>>) {
    match wait.as_pin_mut() {
        Some(notified) => notified.await,
        None => std::future::pending().await,
    }
}

fn is_assistant_output(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta(text) | AgentEvent::ThinkingDelta(text) if !text.is_empty()
    ) || matches!(
        event,
        AgentEvent::ToolCallStart { .. } | AgentEvent::ServerToolUse { .. }
    )
}

pub(super) fn map_stop_reason(reason: &AgentStopReason) -> &'static str {
    match reason {
        AgentStopReason::Completed(StopReason::MaxTokens) => "max_tokens",
        AgentStopReason::Completed(_) => "end_turn",
        AgentStopReason::MaxTurnsReached => "max_turn_requests",
    }
}

#[cfg(test)]
mod tests;
