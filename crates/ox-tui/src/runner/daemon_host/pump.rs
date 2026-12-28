//! Background Unix-socket pump task for [`super::DaemonRunnerHost`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMessage, SteeringMode};
use ox_core::client::{StopReason, Usage};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_core::plugin::{PluginCommandOutput, PluginError};
use ox_daemon::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD, DaemonAttachMode,
    DaemonAttachParams, DaemonAttachResult, DaemonDetachParams, DaemonFrame,
    DaemonListSessionsParams, DaemonListSessionsResult, DaemonSessionInfo, SESSION_BTW_METHOD,
    SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD, SESSION_CONTEXT_METADATA_METHOD,
    SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD, SESSION_INJECT_CONTEXT_METHOD,
    SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD, SESSION_STEERING_METHOD,
    SessionBtwParams, SessionCloseParams, SessionCloseResult, SessionCompactParams,
    SessionCompactResult, SessionContextMetadataParams, SessionContextMetadataResult,
    SessionDetachTaskParams, SessionForkParams, SessionForkResult, SessionInjectContextParams,
    SessionInvokePluginCommandResult, SessionRewindResult,
};
use ox_jsonrpc::{
    LineReader, Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse,
    write_message,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};

use super::handshake::{
    extract_modes_and_config, extract_modes_and_config_from_value, session_load_params,
    session_new_params,
};
use super::translate::{
    DaemonConfigUpdate, TranslatedSessionUpdate, build_permission_request_from_rpc,
    parse_config_options, rpc_id_to_string, translate_session_update,
};
use super::{
    ACP_CANCEL_REQUEST_METHOD, ACP_CONFIG_ID_MODEL, DaemonCommand, DaemonHostEvent,
    DaemonInvokePluginCommand, DaemonTuiExit, encode_content_blocks,
};
use crate::runner::actions::parse_plugin_view;
use crate::runner::events::{SHELL_INJECT_NOTICE_KEY, format_shell_inject_error};
use crate::runner::state::{BackgroundEvent, PluginCommandOutcome};

pub(super) struct DaemonPumpStartup {
    pub(super) replayed_from_snapshot: bool,
    pub(super) replay_expected: bool,
    pub(super) is_busy: bool,
}

enum PendingAfterNewSession {
    Prompt {
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    InjectContext {
        content: String,
    },
}

enum PendingRpcKind {
    Prompt {
        session_id: String,
    },
    NewSession,
    Btw {
        btw_id: String,
    },
    SideForkAndPrompt {
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    SidePrompt {
        session_id: String,
    },
    Compact {
        reply_tx: oneshot::Sender<std::result::Result<SessionCompactResult, String>>,
    },
    Rewind {
        reply_tx: oneshot::Sender<std::result::Result<SessionRewindResult, String>>,
    },
    Fork {
        reply_tx: oneshot::Sender<std::result::Result<SessionForkResult, String>>,
    },
    SwitchAttach {
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    SwitchLoad {
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    ListSessions {
        reply_tx: oneshot::Sender<std::result::Result<Vec<DaemonSessionInfo>, String>>,
    },
    ContextMetadata,
    InjectContext,
    InvokePluginCommand(Box<PendingPluginCommand>),
    SetConfigOption {
        session_id: String,
        config_id: String,
        requested_value: Value,
    },
    DetachAck {
        ack_tx: oneshot::Sender<()>,
    },
    CloseBeforeShutdown {
        session_id: String,
        ack_tx: oneshot::Sender<DaemonTuiExit>,
    },
    QuitAck {
        exit: DaemonTuiExit,
        ack_tx: oneshot::Sender<DaemonTuiExit>,
    },
    FireAndForget,
}

struct PendingPluginCommand {
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: Option<u64>,
    tx: mpsc::UnboundedSender<BackgroundEvent>,
}

pub(super) struct DaemonPump {
    pub(super) reader: LineReader<OwnedReadHalf>,
    pub(super) writer: OwnedWriteHalf,
    pub(super) next_id: u64,
    pub(super) buffered_frames: VecDeque<DaemonFrame>,
    pub(super) cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    pub(super) daemon_tx: mpsc::UnboundedSender<DaemonHostEvent>,
    pub(super) shared_session_id: Arc<Mutex<Option<String>>>,
    pub(super) disconnected: Arc<AtomicBool>,
    pub(super) primary_session_id: Option<String>,
    pub(super) read_only: bool,
    pub(super) untrusted: bool,
    pub(super) startup: DaemonPumpStartup,
    active_turn_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_btw_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_btw_rpc_ids: HashMap<String, u64>,
    active_side_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_side_session_id: Option<String>,
    pending_new_session: Option<Vec<PendingAfterNewSession>>,
    pending_switch_session: Option<(String, Vec<RpcNotification>)>,
    pending_rpcs: HashMap<u64, PendingRpcKind>,
}

pub(super) struct DaemonPumpInit {
    pub(super) reader: LineReader<OwnedReadHalf>,
    pub(super) writer: OwnedWriteHalf,
    pub(super) next_id: u64,
    pub(super) buffered_frames: VecDeque<DaemonFrame>,
    pub(super) cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    pub(super) daemon_tx: mpsc::UnboundedSender<DaemonHostEvent>,
    pub(super) shared_session_id: Arc<Mutex<Option<String>>>,
    pub(super) disconnected: Arc<AtomicBool>,
    pub(super) primary_session_id: Option<String>,
    pub(super) read_only: bool,
    pub(super) untrusted: bool,
    pub(super) startup: DaemonPumpStartup,
}

impl DaemonPump {
    pub(super) fn new(init: DaemonPumpInit) -> Self {
        Self {
            reader: init.reader,
            writer: init.writer,
            next_id: init.next_id,
            buffered_frames: init.buffered_frames,
            cmd_tx: init.cmd_tx,
            daemon_tx: init.daemon_tx,
            shared_session_id: init.shared_session_id,
            disconnected: init.disconnected,
            primary_session_id: init.primary_session_id,
            read_only: init.read_only,
            untrusted: init.untrusted,
            startup: init.startup,
            active_turn_streams: HashMap::new(),
            active_btw_streams: HashMap::new(),
            active_btw_rpc_ids: HashMap::new(),
            active_side_streams: HashMap::new(),
            active_side_session_id: None,
            pending_new_session: None,
            pending_switch_session: None,
            pending_rpcs: HashMap::new(),
        }
    }

    pub(super) async fn run(&mut self, mut cmd_rx: mpsc::UnboundedReceiver<DaemonCommand>) {
        if self.startup.replayed_from_snapshot && self.primary_session_id.is_some() {
            _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
        }
        while let Some(frame) = self.buffered_frames.pop_front() {
            if !self.handle_frame(frame).await {
                return;
            }
        }
        if self.startup.replay_expected && self.primary_session_id.is_some() {
            _ = self.daemon_tx.send(DaemonHostEvent::ReplayComplete {
                is_busy: self.startup.is_busy,
            });
        }

        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    if !self.handle_command(cmd).await {
                        break;
                    }
                }

                line_res = self.reader.read_line() => {
                    match line_res {
                        Ok(Some(line)) => match DaemonFrame::parse_line(&line) {
                            Ok(frame) => {
                                if !self.handle_frame(frame).await {
                                    break;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "malformed JSON-RPC frame from daemon");
                            }
                        },
                        Ok(None) => {
                            self.notify_disconnect("daemon closed connection");
                            break;
                        }
                        Err(err) => {
                            self.notify_disconnect(&format!("daemon socket error: {err}"));
                            break;
                        }
                    }
                }
            }
        }
    }

    fn set_primary_session_id(&mut self, session_id: Option<String>) {
        self.primary_session_id.clone_from(&session_id);
        *lock_unpoisoned(&self.shared_session_id) = session_id;
    }

    fn notify_disconnect(&mut self, reason: &str) {
        self.disconnected.store(true, Ordering::Release);
        self.pending_rpcs.clear();
        if let Some(queued) = self.pending_new_session.take() {
            for item in queued {
                if let PendingAfterNewSession::Prompt { event_tx, .. } = item {
                    _ = event_tx.send(AgentEvent::Error(reason.to_owned()));
                }
            }
        }
        for (_, tx) in self.active_turn_streams.drain() {
            _ = tx.send(AgentEvent::Error(reason.to_owned()));
        }
        for (_, tx) in self.active_btw_streams.drain() {
            _ = tx.send(AgentEvent::Error(reason.to_owned()));
        }
        for (_, tx) in self.active_side_streams.drain() {
            _ = tx.send(AgentEvent::Error(reason.to_owned()));
        }
        _ = self
            .daemon_tx
            .send(DaemonHostEvent::Disconnected(reason.to_owned()));
    }

    async fn send_rpc(&mut self, method: &str, params: Value, kind: PendingRpcKind) -> Result<u64> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let req = RpcRequest::new(Value::Number(id.into()), method, params);
        self.pending_rpcs.insert(id, kind);
        if let Err(err) = write_message(&mut self.writer, &req)
            .await
            .context("failed to write request to daemon")
        {
            _ = self.pending_rpcs.remove(&id);
            return Err(err);
        }
        Ok(id)
    }

    async fn send_rpc_or_disconnect(
        &mut self,
        method: &str,
        params: Value,
        kind: PendingRpcKind,
    ) -> bool {
        match self.send_rpc(method, params, kind).await {
            Ok(_) => true,
            Err(err) => {
                self.notify_disconnect(&err.to_string());
                false
            }
        }
    }

    async fn send_typed_rpc<T: serde::Serialize>(
        &mut self,
        method: &str,
        params: T,
        kind: PendingRpcKind,
    ) -> bool {
        let Ok(val) = serde_json::to_value(params) else {
            return true;
        };
        self.send_rpc_or_disconnect(method, val, kind).await
    }

    async fn send_notification_or_disconnect(&mut self, method: &str, params: Value) -> bool {
        let notification = RpcNotification::new(method, params);
        if let Err(err) = write_message(&mut self.writer, &notification)
            .await
            .context("failed to write notification to daemon")
        {
            self.notify_disconnect(&err.to_string());
            return false;
        }
        true
    }

    async fn send_response_or_disconnect(&mut self, id: Value, result: Value) -> bool {
        let resp = RpcResponse::ok(id, result);
        if let Err(err) = write_message(&mut self.writer, &resp)
            .await
            .context("failed to write response to daemon")
        {
            self.notify_disconnect(&err.to_string());
            return false;
        }
        true
    }

    async fn handle_command(&mut self, cmd: DaemonCommand) -> bool {
        match cmd {
            DaemonCommand::StartPrompt {
                session_id,
                cwd,
                prompt,
                event_tx,
            } => {
                self.cmd_start_prompt(session_id, cwd, prompt, event_tx)
                    .await
            }
            DaemonCommand::SendSteering {
                session_id,
                message,
                mode,
            } => self.cmd_send_steering(session_id, &message, mode).await,
            DaemonCommand::CancelTurn { session_id } => self.cmd_cancel_turn(session_id).await,
            DaemonCommand::DetachTask { session_id } => self.cmd_detach_task(session_id).await,
            DaemonCommand::SetMode { session_id, mode } => {
                self.cmd_set_mode(session_id, mode).await
            }
            DaemonCommand::SetConfigOption {
                session_id,
                config_id,
                value,
            } => {
                self.cmd_set_config_option(session_id, config_id, value)
                    .await
            }
            DaemonCommand::StartBtw {
                session_id,
                prompt,
                btw_id,
                event_tx,
            } => {
                self.cmd_start_btw(session_id, prompt, btw_id, event_tx)
                    .await
            }
            DaemonCommand::CancelBtw { btw_id } => self.cmd_cancel_btw(&btw_id).await,
            DaemonCommand::StartCompact {
                session_id,
                focus,
                reply_tx,
            } => self.cmd_start_compact(session_id, focus, reply_tx).await,
            DaemonCommand::Rewind { params, reply_tx } => self.cmd_rewind(params, reply_tx).await,
            DaemonCommand::ForkSession { params, reply_tx } => {
                self.cmd_fork_session(params, reply_tx).await
            }
            DaemonCommand::StartSideTurn {
                session_id,
                source_session_id,
                cwd,
                prompt,
                event_tx,
            } => {
                self.cmd_start_side_turn(session_id, source_session_id, cwd, prompt, event_tx)
                    .await
            }
            DaemonCommand::CancelSideTurn { session_id } => {
                self.cmd_cancel_side_turn(session_id).await
            }
            DaemonCommand::SwitchSession {
                old_session_id,
                new_session_id,
                cwd,
                reply_tx,
            } => {
                self.cmd_switch_session(old_session_id, new_session_id, cwd, reply_tx)
                    .await
            }
            DaemonCommand::DetachSession { session_id } => {
                self.cmd_detach_session(session_id).await
            }
            DaemonCommand::ListSessions { cwd, reply_tx } => {
                self.cmd_list_sessions(cwd, reply_tx).await
            }
            DaemonCommand::PermissionResponse { rpc_id, option_id } => {
                self.cmd_permission_response(rpc_id, option_id).await
            }
            DaemonCommand::QueryContextMetadata { session_id } => {
                self.cmd_query_context_metadata(session_id).await
            }
            DaemonCommand::InjectContext {
                session_id,
                cwd,
                content,
            } => self.cmd_inject_context(session_id, cwd, content).await,
            DaemonCommand::InvokePluginCommand(cmd) => self.cmd_invoke_plugin_command(*cmd).await,
            DaemonCommand::DetachAndClose { session_id, ack_tx } => {
                self.cmd_detach_and_close(session_id, ack_tx).await
            }
            DaemonCommand::CloseAndShutdown { session_id, ack_tx } => {
                self.cmd_close_and_shutdown(session_id, ack_tx).await
            }
        }
    }

    async fn cmd_set_mode(
        &mut self,
        session_id: String,
        mode: ox_core::permissions::SessionMode,
    ) -> bool {
        self.send_rpc_or_disconnect(
            "session/set_mode",
            json!({ "sessionId": session_id, "modeId": mode.as_str() }),
            PendingRpcKind::FireAndForget,
        )
        .await
    }

    async fn cmd_set_config_option(
        &mut self,
        session_id: String,
        config_id: String,
        value: Value,
    ) -> bool {
        let requested_value = value.clone();
        self.send_rpc_or_disconnect(
            "session/set_config_option",
            json!({ "sessionId": session_id, "configId": config_id, "value": value }),
            PendingRpcKind::SetConfigOption {
                session_id,
                config_id,
                requested_value,
            },
        )
        .await
    }

    async fn cmd_start_compact(
        &mut self,
        session_id: String,
        focus: Option<String>,
        reply_tx: oneshot::Sender<std::result::Result<SessionCompactResult, String>>,
    ) -> bool {
        self.send_typed_rpc(
            SESSION_COMPACT_METHOD,
            SessionCompactParams { session_id, focus },
            PendingRpcKind::Compact { reply_tx },
        )
        .await
    }

    async fn cmd_rewind(
        &mut self,
        params: ox_daemon::SessionRewindParams,
        reply_tx: oneshot::Sender<std::result::Result<SessionRewindResult, String>>,
    ) -> bool {
        self.send_typed_rpc(
            SESSION_REWIND_METHOD,
            params,
            PendingRpcKind::Rewind { reply_tx },
        )
        .await
    }

    async fn cmd_fork_session(
        &mut self,
        params: SessionForkParams,
        reply_tx: oneshot::Sender<std::result::Result<SessionForkResult, String>>,
    ) -> bool {
        self.send_typed_rpc(
            SESSION_FORK_METHOD,
            params,
            PendingRpcKind::Fork { reply_tx },
        )
        .await
    }

    async fn cmd_list_sessions(
        &mut self,
        cwd: Option<PathBuf>,
        reply_tx: oneshot::Sender<std::result::Result<Vec<DaemonSessionInfo>, String>>,
    ) -> bool {
        self.send_typed_rpc(
            DAEMON_LIST_SESSIONS_METHOD,
            DaemonListSessionsParams { cwd },
            PendingRpcKind::ListSessions { reply_tx },
        )
        .await
    }

    async fn cmd_permission_response(&mut self, rpc_id: Value, option_id: String) -> bool {
        self.send_response_or_disconnect(
            rpc_id,
            json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
        )
        .await
    }

    async fn cmd_query_context_metadata(&mut self, session_id: String) -> bool {
        self.send_typed_rpc(
            SESSION_CONTEXT_METADATA_METHOD,
            SessionContextMetadataParams { session_id },
            PendingRpcKind::ContextMetadata,
        )
        .await
    }

    async fn cmd_inject_context(
        &mut self,
        session_id: Option<String>,
        cwd: String,
        content: String,
    ) -> bool {
        let target_sid = session_id.or_else(|| self.primary_session_id.clone());
        if let Some(sid) = target_sid {
            self.send_typed_rpc(
                SESSION_INJECT_CONTEXT_METHOD,
                SessionInjectContextParams {
                    session_id: sid,
                    content,
                },
                PendingRpcKind::InjectContext,
            )
            .await
        } else {
            self.enqueue_after_new_session(cwd, PendingAfterNewSession::InjectContext { content })
                .await
        }
    }

    async fn cmd_invoke_plugin_command(&mut self, cmd: DaemonInvokePluginCommand) -> bool {
        let DaemonInvokePluginCommand {
            params,
            viewport,
            resize_generation,
            tx,
        } = cmd;
        let plugin = params.plugin.clone();
        let command = params.command.clone();
        let args = params.args.clone();
        self.send_typed_rpc(
            SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
            params,
            PendingRpcKind::InvokePluginCommand(Box::new(PendingPluginCommand {
                plugin,
                command,
                args,
                viewport,
                resize_generation,
                tx,
            })),
        )
        .await
    }

    async fn cmd_start_prompt(
        &mut self,
        session_id: Option<String>,
        cwd: String,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        let target_sid = session_id.or_else(|| self.primary_session_id.clone());
        if let Some(sid) = target_sid {
            self.send_prompt_on_session(sid, prompt, event_tx).await
        } else {
            self.enqueue_after_new_session(cwd, PendingAfterNewSession::Prompt { prompt, event_tx })
                .await
        }
    }

    async fn enqueue_after_new_session(
        &mut self,
        cwd: String,
        item: PendingAfterNewSession,
    ) -> bool {
        if let Some(queue) = self.pending_new_session.as_mut() {
            queue.push(item);
            return true;
        }
        self.pending_new_session = Some(vec![item]);
        self.send_rpc_or_disconnect(
            "session/new",
            session_new_params(&cwd, self.untrusted),
            PendingRpcKind::NewSession,
        )
        .await
    }

    async fn send_prompt_on_session(
        &mut self,
        sid: String,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.active_turn_streams.insert(sid.clone(), event_tx);
        if let Err(err) = self
            .send_rpc(
                "session/prompt",
                json!({ "sessionId": sid, "prompt": prompt }),
                PendingRpcKind::Prompt {
                    session_id: sid.clone(),
                },
            )
            .await
        {
            if let Some(tx) = self.active_turn_streams.remove(&sid) {
                _ = tx.send(AgentEvent::Error(err.to_string()));
            }
            self.notify_disconnect(&err.to_string());
            return false;
        }
        true
    }

    async fn cmd_send_steering(
        &mut self,
        session_id: String,
        message: &SteeringMessage,
        mode: SteeringMode,
    ) -> bool {
        let mode_str = match mode {
            SteeringMode::Queue => "queue",
            SteeringMode::Interrupt => "interrupt",
        };
        let blocks = encode_content_blocks(&message.content);
        self.send_notification_or_disconnect(
            SESSION_STEERING_METHOD,
            json!({ "sessionId": session_id, "mode": mode_str, "prompt": blocks }),
        )
        .await
    }

    async fn cmd_cancel_turn(&mut self, session_id: Option<String>) -> bool {
        let Some(sid) = session_id.or_else(|| self.primary_session_id.clone()) else {
            return true;
        };
        self.send_notification_or_disconnect("session/cancel", json!({ "sessionId": sid }))
            .await
    }

    async fn cmd_detach_task(&mut self, session_id: String) -> bool {
        let Ok(params) = serde_json::to_value(SessionDetachTaskParams { session_id }) else {
            return true;
        };
        self.send_notification_or_disconnect(SESSION_DETACH_TASK_METHOD, params)
            .await
    }

    async fn cmd_start_btw(
        &mut self,
        session_id: String,
        prompt: String,
        btw_id: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.active_btw_streams.insert(btw_id.clone(), event_tx);
        let Ok(params) = serde_json::to_value(SessionBtwParams {
            session_id,
            prompt,
            btw_id: btw_id.clone(),
        }) else {
            return true;
        };
        match self
            .send_rpc(
                SESSION_BTW_METHOD,
                params,
                PendingRpcKind::Btw {
                    btw_id: btw_id.clone(),
                },
            )
            .await
        {
            Ok(rpc_id) => {
                self.active_btw_rpc_ids.insert(btw_id, rpc_id);
                true
            }
            Err(err) => {
                if let Some(tx) = self.active_btw_streams.remove(&btw_id) {
                    _ = tx.send(AgentEvent::Error(err.to_string()));
                }
                self.notify_disconnect(&err.to_string());
                false
            }
        }
    }

    async fn cmd_cancel_btw(&mut self, btw_id: &str) -> bool {
        let Some(rpc_id) = self.active_btw_rpc_ids.remove(btw_id) else {
            return true;
        };
        self.send_notification_or_disconnect(
            ACP_CANCEL_REQUEST_METHOD,
            json!({ "requestId": rpc_id }),
        )
        .await
    }

    async fn cmd_start_side_turn(
        &mut self,
        session_id: Option<String>,
        source_session_id: Option<String>,
        cwd: String,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        if let Some(sid) = session_id {
            self.active_side_session_id = Some(sid.clone());
            self.active_side_streams.insert(sid.clone(), event_tx);
            let blocks = vec![json!({ "type": "text", "text": prompt })];
            self.send_rpc_or_disconnect(
                "session/prompt",
                json!({ "sessionId": sid, "prompt": blocks }),
                PendingRpcKind::SidePrompt { session_id: sid },
            )
            .await
        } else if let Some(source) = source_session_id.or_else(|| self.primary_session_id.clone()) {
            let params = SessionForkParams {
                session_id: source,
                cwd: Some(PathBuf::from(cwd)),
                mcp_servers: None,
                read_only: true,
                untrusted: self.untrusted,
            };
            self.send_typed_rpc(
                SESSION_FORK_METHOD,
                params,
                PendingRpcKind::SideForkAndPrompt { prompt, event_tx },
            )
            .await
        } else {
            _ = event_tx.send(AgentEvent::Error(
                "no active daemon session to fork for /side".to_owned(),
            ));
            true
        }
    }

    async fn cmd_cancel_side_turn(&mut self, session_id: Option<String>) -> bool {
        let Some(sid) = session_id.or_else(|| self.active_side_session_id.clone()) else {
            return true;
        };
        self.send_notification_or_disconnect("session/cancel", json!({ "sessionId": sid }))
            .await
    }

    async fn cmd_switch_session(
        &mut self,
        old_session_id: Option<String>,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    ) -> bool {
        if let Some(old_id) = old_session_id
            && old_id != new_session_id
            && !self
                .send_typed_rpc(
                    DAEMON_DETACH_METHOD,
                    DaemonDetachParams { session_id: old_id },
                    PendingRpcKind::FireAndForget,
                )
                .await
        {
            return false;
        }
        self.pending_switch_session = Some((new_session_id.clone(), Vec::new()));
        if self.untrusted {
            return self
                .send_rpc_or_disconnect(
                    "session/load",
                    session_load_params(&new_session_id, &cwd, true),
                    PendingRpcKind::SwitchLoad {
                        new_session_id,
                        reply_tx,
                    },
                )
                .await;
        }
        let mode = if self.read_only {
            DaemonAttachMode::Observer
        } else {
            DaemonAttachMode::Interactive
        };
        let attach_params = DaemonAttachParams {
            session_id: new_session_id.clone(),
            mode,
            after_seq: None,
        };
        self.send_typed_rpc(
            DAEMON_ATTACH_METHOD,
            attach_params,
            PendingRpcKind::SwitchAttach {
                new_session_id,
                cwd,
                reply_tx,
            },
        )
        .await
    }

    async fn cmd_detach_session(&mut self, session_id: Option<String>) -> bool {
        let target = session_id.or_else(|| self.primary_session_id.clone());
        self.set_primary_session_id(None);
        if let Some(sid) = target {
            return self
                .send_typed_rpc(
                    DAEMON_DETACH_METHOD,
                    DaemonDetachParams { session_id: sid },
                    PendingRpcKind::FireAndForget,
                )
                .await;
        }
        true
    }

    async fn cmd_detach_and_close(
        &mut self,
        session_id: Option<String>,
        ack_tx: oneshot::Sender<()>,
    ) -> bool {
        if let Some(sid) = session_id.or_else(|| self.primary_session_id.clone())
            && !self
                .send_typed_rpc(
                    DAEMON_DETACH_METHOD,
                    DaemonDetachParams { session_id: sid },
                    PendingRpcKind::FireAndForget,
                )
                .await
        {
            return false;
        }
        self.send_rpc_or_disconnect("shutdown", json!({}), PendingRpcKind::DetachAck { ack_tx })
            .await
    }

    async fn cmd_close_and_shutdown(
        &mut self,
        session_id: Option<String>,
        ack_tx: oneshot::Sender<DaemonTuiExit>,
    ) -> bool {
        if let Some(sid) = session_id.or_else(|| self.primary_session_id.clone()) {
            return self
                .send_typed_rpc(
                    SESSION_CLOSE_METHOD,
                    SessionCloseParams {
                        session_id: sid.clone(),
                        if_last_client: true,
                    },
                    PendingRpcKind::CloseBeforeShutdown {
                        session_id: sid,
                        ack_tx,
                    },
                )
                .await;
        }
        self.send_rpc_or_disconnect(
            "shutdown",
            json!({}),
            PendingRpcKind::QuitAck {
                exit: DaemonTuiExit::default(),
                ack_tx,
            },
        )
        .await
    }

    async fn handle_frame(&mut self, frame: DaemonFrame) -> bool {
        match frame {
            DaemonFrame::Notification(notification) => self.handle_notification(&notification),
            DaemonFrame::Request(req) => self.handle_server_request(&req),
            DaemonFrame::Response(resp) => return self.handle_response(resp).await,
        }
        true
    }

    fn handle_notification(&mut self, notification: &RpcNotification) {
        if notification.method == "session/update"
            && let Some((pending_sid, buffer)) = self.pending_switch_session.as_mut()
            && notification
                .params
                .as_ref()
                .and_then(|p| p.get("sessionId"))
                .and_then(Value::as_str)
                == Some(pending_sid.as_str())
        {
            buffer.push(notification.clone());
            return;
        }
        self.dispatch_notification(notification);
    }

    fn dispatch_notification(&mut self, notification: &RpcNotification) {
        let Some(params) = notification.params.as_ref() else {
            return;
        };
        if notification.method == ACP_CANCEL_REQUEST_METHOD {
            if let Some(req_id) = params.get("requestId").map(rpc_id_to_string) {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::CancelPermissionRequest { request_id: req_id });
            }
            return;
        }
        if notification.method != "session/update" {
            return;
        }

        let (_, translated) = translate_session_update(params);
        self.dispatch_session_update(translated);
    }

    fn dispatch_session_update(&mut self, translated: TranslatedSessionUpdate) {
        match translated {
            TranslatedSessionUpdate::Btw { btw_id, event } => {
                if let Some(tx) = self.active_btw_streams.get(&btw_id) {
                    _ = tx.send(event);
                }
            }

            TranslatedSessionUpdate::Agent { session_id, event } => {
                if let Some(tx) = self.active_side_streams.get(&session_id) {
                    _ = tx.send(event);
                } else if let Some(tx) = self.active_turn_streams.get(&session_id) {
                    _ = tx.send(event);
                } else if self.is_primary_session(&session_id) {
                    _ = self
                        .daemon_tx
                        .send(DaemonHostEvent::OutOfBandAgentEvent { event });
                }
            }

            TranslatedSessionUpdate::UserMessageChunk { session_id, text } => {
                if self.is_primary_session(&session_id) {
                    _ = self
                        .daemon_tx
                        .send(DaemonHostEvent::UserMessageChunk { text });
                }
            }

            TranslatedSessionUpdate::UsageUpdate {
                session_id,
                used_tokens,
                context_window,
                cost_micros,
            } => {
                if self.is_primary_session(&session_id) {
                    _ = self.daemon_tx.send(DaemonHostEvent::UsageUpdate {
                        used_tokens,
                        context_window,
                        cost_micros,
                    });
                }
            }

            TranslatedSessionUpdate::Notice {
                session_id,
                key,
                level,
                message,
                started_at_ms,
            } => {
                if self.is_primary_session(&session_id) {
                    _ = self.daemon_tx.send(DaemonHostEvent::Notice {
                        key,
                        level,
                        message,
                        started_at_ms,
                    });
                }
            }

            TranslatedSessionUpdate::ModeUpdated { session_id, mode } => {
                if self.is_primary_session(&session_id) {
                    _ = self.daemon_tx.send(DaemonHostEvent::ModeUpdated { mode });
                }
            }

            TranslatedSessionUpdate::ConfigOptionsUpdated { session_id, update } => {
                if self.is_primary_session(&session_id) {
                    _ = self
                        .daemon_tx
                        .send(DaemonHostEvent::ConfigOptionsUpdated(update));
                }
            }

            TranslatedSessionUpdate::Team(event) => {
                _ = self.daemon_tx.send(DaemonHostEvent::TeamEvent(event));
            }

            TranslatedSessionUpdate::SessionRewound {
                session_id,
                turn_index,
                files_only,
            } => {
                if self.is_primary_session(&session_id) {
                    _ = self.daemon_tx.send(DaemonHostEvent::SessionRewound {
                        turn_index,
                        files_only,
                    });
                }
            }

            TranslatedSessionUpdate::AvailableCommands {
                session_id,
                commands,
            } => {
                if self.is_primary_session(&session_id) {
                    _ = self
                        .daemon_tx
                        .send(DaemonHostEvent::AvailableCommands(commands));
                }
            }

            TranslatedSessionUpdate::Ignored => {}
        }
    }

    fn is_primary_session(&self, session_id: &str) -> bool {
        self.primary_session_id.as_deref() == Some(session_id)
    }

    fn handle_server_request(&mut self, req: &RpcRequest) {
        if req.method != "session/request_permission" || self.read_only {
            return;
        }
        let Some(rpc_id) = req.id.clone() else {
            return;
        };
        let Some((pending, allow_always_offered, reply_rx, scope_rx)) =
            build_permission_request_from_rpc(req, self.primary_session_id.as_deref())
        else {
            return;
        };
        if self
            .daemon_tx
            .send(DaemonHostEvent::PermissionRequest(pending))
            .is_err()
        {
            return;
        }
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let Ok(decision) = reply_rx.await else {
                return;
            };
            let scope = scope_rx.await.unwrap_or(PermissionDecisionScope::Once);
            let option_id = match (decision, scope, allow_always_offered) {
                (PermissionDecision::Allow, PermissionDecisionScope::Session, true) => {
                    "allow_always"
                }
                (PermissionDecision::Allow, _, _) => "allow_once",
                (PermissionDecision::Deny | PermissionDecision::Ask, _, _) => "reject_once",
            };
            _ = cmd_tx.send(DaemonCommand::PermissionResponse {
                rpc_id,
                option_id: option_id.to_owned(),
            });
        });
    }

    async fn handle_response(&mut self, resp: RpcResponse) -> bool {
        let Some(id_num) = resp.id.as_u64() else {
            return true;
        };
        let Some(kind) = self.pending_rpcs.remove(&id_num) else {
            return true;
        };

        match kind {
            PendingRpcKind::Prompt { session_id } => {
                finish_prompt_stream(self.active_turn_streams.remove(&session_id), resp);
            }
            PendingRpcKind::NewSession => {
                return self.resp_new_session(resp).await;
            }
            PendingRpcKind::Btw { btw_id } => {
                _ = self.active_btw_rpc_ids.remove(&btw_id);
                finish_prompt_stream(self.active_btw_streams.remove(&btw_id), resp);
            }
            PendingRpcKind::SideForkAndPrompt { prompt, event_tx } => {
                return self.resp_side_fork_and_prompt(prompt, event_tx, resp).await;
            }
            PendingRpcKind::SidePrompt { session_id } => {
                if self.active_side_session_id.as_deref() == Some(session_id.as_str()) {
                    self.active_side_session_id = None;
                }
                finish_prompt_stream(self.active_side_streams.remove(&session_id), resp);
            }
            PendingRpcKind::Compact { reply_tx } => {
                _ = reply_tx.send(decode_rpc_result::<SessionCompactResult>(resp));
            }
            PendingRpcKind::Rewind { reply_tx } => {
                _ = reply_tx.send(decode_rpc_result::<SessionRewindResult>(resp));
            }
            PendingRpcKind::Fork { reply_tx } => {
                _ = reply_tx.send(decode_rpc_result::<SessionForkResult>(resp));
            }
            PendingRpcKind::SwitchAttach {
                new_session_id,
                cwd,
                reply_tx,
            } => {
                return self
                    .resp_switch_attach(new_session_id, cwd, reply_tx, resp)
                    .await;
            }
            PendingRpcKind::SwitchLoad {
                new_session_id,
                reply_tx,
            } => self.resp_switch_load(new_session_id, reply_tx, resp),
            PendingRpcKind::ListSessions { reply_tx } => {
                let res = decode_rpc_result::<DaemonListSessionsResult>(resp).map(|r| r.sessions);
                _ = reply_tx.send(res);
            }
            PendingRpcKind::ContextMetadata => {
                if let Ok(meta) = decode_rpc_result::<SessionContextMetadataResult>(resp) {
                    _ = self.daemon_tx.send(DaemonHostEvent::ContextMetadata(meta));
                }
            }
            PendingRpcKind::InjectContext => {
                self.resp_inject_context(resp);
            }
            PendingRpcKind::InvokePluginCommand(pending) => {
                if resp_invoke_plugin_command(*pending, resp)
                    && let Some(sid) = self.primary_session_id.clone()
                {
                    return self.cmd_query_context_metadata(sid).await;
                }
            }
            PendingRpcKind::SetConfigOption {
                session_id,
                config_id,
                requested_value,
            } => {
                return self
                    .resp_set_config_option(&session_id, &config_id, &requested_value, resp)
                    .await;
            }
            PendingRpcKind::DetachAck { ack_tx } => {
                _ = ack_tx.send(());
                return false;
            }
            PendingRpcKind::CloseBeforeShutdown { session_id, ack_tx } => {
                return self
                    .resp_close_before_shutdown(session_id, ack_tx, resp)
                    .await;
            }
            PendingRpcKind::QuitAck { exit, ack_tx } => {
                _ = ack_tx.send(exit);
                return false;
            }
            PendingRpcKind::FireAndForget => {}
        }

        true
    }

    async fn resp_new_session(&mut self, resp: RpcResponse) -> bool {
        let queued = self.pending_new_session.take().unwrap_or_default();
        if let Some(err) = resp.error {
            self.fail_pending_new_session(queued, &err.message);
            return true;
        }
        let Some(sid) = resp
            .result
            .as_ref()
            .and_then(|r| r.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            self.fail_pending_new_session(queued, "session/new response missing sessionId");
            return true;
        };
        self.set_primary_session_id(Some(sid.clone()));
        _ = self.daemon_tx.send(DaemonHostEvent::SessionBound {
            session_id: sid.clone(),
        });
        for item in queued {
            let ok = match item {
                PendingAfterNewSession::Prompt { prompt, event_tx } => {
                    self.send_prompt_on_session(sid.clone(), prompt, event_tx)
                        .await
                }
                PendingAfterNewSession::InjectContext { content } => {
                    self.send_typed_rpc(
                        SESSION_INJECT_CONTEXT_METHOD,
                        SessionInjectContextParams {
                            session_id: sid.clone(),
                            content,
                        },
                        PendingRpcKind::InjectContext,
                    )
                    .await
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn fail_pending_new_session(&self, queued: Vec<PendingAfterNewSession>, message: &str) {
        for item in queued {
            match item {
                PendingAfterNewSession::Prompt { event_tx, .. } => {
                    _ = event_tx.send(AgentEvent::Error(message.to_owned()));
                }
                PendingAfterNewSession::InjectContext { .. } => {
                    self.emit_shell_inject_error(message);
                }
            }
        }
    }

    async fn resp_side_fork_and_prompt(
        &mut self,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        resp: RpcResponse,
    ) -> bool {
        if let Some(err) = resp.error {
            _ = event_tx.send(AgentEvent::Error(err.message));
            return true;
        }
        let Some(sid) = resp
            .result
            .as_ref()
            .and_then(|r| r.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            _ = event_tx.send(AgentEvent::Error(
                "session/fork response missing sessionId".to_owned(),
            ));
            return true;
        };
        self.active_side_session_id = Some(sid.clone());
        self.active_side_streams.insert(sid.clone(), event_tx);
        let blocks = vec![json!({ "type": "text", "text": prompt })];
        self.send_rpc_or_disconnect(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": blocks }),
            PendingRpcKind::SidePrompt { session_id: sid },
        )
        .await
    }

    async fn resp_switch_attach(
        &mut self,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
        resp: RpcResponse,
    ) -> bool {
        if let Some(res) = resp.result.filter(|_| resp.error.is_none()) {
            let buffered = self
                .pending_switch_session
                .take()
                .map(|(_, frames)| frames)
                .unwrap_or_default();
            self.set_primary_session_id(Some(new_session_id));
            let mut is_busy = false;
            if let Ok(attached) = serde_json::from_value::<DaemonAttachResult>(res) {
                is_busy = attached.state != "idle";
                if attached.replayed_from == "snapshot" {
                    _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
                }
                for notification in &buffered {
                    self.dispatch_notification(notification);
                }
                let extracted =
                    extract_modes_and_config(Some(&attached.modes), Some(&attached.config_options));
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::ConfigOptionsUpdated(extracted));
            } else {
                for notification in &buffered {
                    self.dispatch_notification(notification);
                }
            }
            _ = self
                .daemon_tx
                .send(DaemonHostEvent::ReplayComplete { is_busy });
            _ = reply_tx.send(Ok(()));
            true
        } else {
            self.pending_switch_session = Some((new_session_id.clone(), Vec::new()));
            self.send_rpc_or_disconnect(
                "session/load",
                session_load_params(&new_session_id, &cwd, self.untrusted),
                PendingRpcKind::SwitchLoad {
                    new_session_id,
                    reply_tx,
                },
            )
            .await
        }
    }

    fn resp_switch_load(
        &mut self,
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
        resp: RpcResponse,
    ) {
        let buffered = self
            .pending_switch_session
            .take()
            .map(|(_, frames)| frames)
            .unwrap_or_default();
        if let Some(err) = resp.error {
            _ = reply_tx.send(Err(err.message));
            return;
        }
        self.set_primary_session_id(Some(new_session_id));
        _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
        for notification in &buffered {
            self.dispatch_notification(notification);
        }
        if let Some(res) = resp.result {
            let extracted = extract_modes_and_config_from_value(&res);
            _ = self
                .daemon_tx
                .send(DaemonHostEvent::ConfigOptionsUpdated(extracted));
        }
        _ = self
            .daemon_tx
            .send(DaemonHostEvent::ReplayComplete { is_busy: false });
        _ = reply_tx.send(Ok(()));
    }

    fn resp_inject_context(&self, resp: RpcResponse) {
        if let Some(err) = resp.error {
            self.emit_shell_inject_error(&err.message);
        }
    }

    fn emit_shell_inject_error(&self, err: &str) {
        _ = self.daemon_tx.send(DaemonHostEvent::Notice {
            key: Some(SHELL_INJECT_NOTICE_KEY.to_owned()),
            level: "error".to_owned(),
            message: Some(format_shell_inject_error(err)),
            started_at_ms: None,
        });
    }

    async fn resp_set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        requested_value: &Value,
        resp: RpcResponse,
    ) -> bool {
        if !self.is_primary_session(session_id) {
            return true;
        }

        if let Some(err) = resp.error {
            if config_id == ACP_CONFIG_ID_MODEL {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::ModelSwitchResult(Err(err.message)));
            }
            return true;
        }

        let mut resolved_model = None;
        if let Some(opts) = resp
            .result
            .as_ref()
            .and_then(|r| r.get("configOptions"))
            .and_then(Value::as_array)
        {
            let parsed = parse_config_options(opts);
            resolved_model.clone_from(&parsed.model);
            _ = self
                .daemon_tx
                .send(DaemonHostEvent::ConfigOptionsUpdated(parsed));
        } else if config_id == ACP_CONFIG_ID_MODEL
            && let Some(val) = requested_value.as_str().filter(|v| !v.is_empty())
        {
            resolved_model = Some(val.to_owned());
            _ = self
                .daemon_tx
                .send(DaemonHostEvent::ConfigOptionsUpdated(DaemonConfigUpdate {
                    model: Some(val.to_owned()),
                    ..DaemonConfigUpdate::default()
                }));
        }

        if config_id == ACP_CONFIG_ID_MODEL {
            let resolved = resolved_model
                .or_else(|| requested_value.as_str().map(str::to_owned))
                .unwrap_or_default();
            if !resolved.is_empty() {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::ModelSwitchResult(Ok(resolved)));
            }
            return self.cmd_query_context_metadata(session_id.to_owned()).await;
        }

        true
    }

    async fn resp_close_before_shutdown(
        &mut self,
        session_id: String,
        ack_tx: oneshot::Sender<DaemonTuiExit>,
        resp: RpcResponse,
    ) -> bool {
        let exit = match decode_rpc_result::<SessionCloseResult>(resp) {
            Ok(res) if res.detached => DaemonTuiExit {
                detached_session_id: Some(session_id),
                detached_other_clients: res.remaining_clients,
            },
            _ => DaemonTuiExit::default(),
        };
        self.send_rpc_or_disconnect(
            "shutdown",
            json!({}),
            PendingRpcKind::QuitAck { exit, ack_tx },
        )
        .await
    }
}

fn resp_invoke_plugin_command(pending: PendingPluginCommand, resp: RpcResponse) -> bool {
    let PendingPluginCommand {
        plugin,
        command,
        args,
        viewport,
        resize_generation,
        tx,
    } = pending;
    let mut manifest_refreshed = false;
    let outcome = match decode_rpc_result::<SessionInvokePluginCommandResult>(resp) {
        Ok(res) => {
            manifest_refreshed = res.manifest_refreshed;
            let parsed_view = parse_plugin_view(&plugin, &command, res.view.clone());
            PluginCommandOutcome {
                plugin,
                command,
                args,
                viewport,
                resize_generation,
                parsed_view,
                refreshed_prompt_sections: None,
                result: Ok(PluginCommandOutput {
                    mode: res.mode,
                    content: res.content,
                    description: None,
                    view: res.view,
                    manifest: None,
                }),
            }
        }
        Err(msg) => PluginCommandOutcome {
            plugin,
            command,
            args,
            viewport,
            resize_generation,
            parsed_view: None,
            refreshed_prompt_sections: None,
            result: Err(PluginError::Protocol(msg)),
        },
    };
    _ = tx.send(BackgroundEvent::PluginCommand(Box::new(outcome)));
    manifest_refreshed
}

fn finish_prompt_stream(tx: Option<mpsc::UnboundedSender<AgentEvent>>, resp: RpcResponse) {
    let Some(tx) = tx else {
        return;
    };
    if let Some(err) = resp.error {
        _ = tx.send(AgentEvent::Error(err.message));
    } else {
        let result = resp.result.unwrap_or(Value::Null);
        let usage = parse_prompt_usage(&result);
        if usage.context_fill() > 0 {
            _ = tx.send(AgentEvent::TurnUsage(usage));
        }
        _ = tx.send(AgentEvent::Done {
            messages: Vec::new(),
            reason: parse_prompt_stop_reason(&result),
            turns: 1,
        });
    }
}

fn decode_rpc_result<T: serde::de::DeserializeOwned>(
    resp: RpcResponse,
) -> std::result::Result<T, String> {
    if let Some(err) = resp.error {
        return Err(err.message);
    }
    let val = resp.result.unwrap_or(Value::Null);
    serde_json::from_value(val).map_err(|err| format!("failed to decode daemon response: {err}"))
}

fn parse_prompt_stop_reason(result: &Value) -> AgentStopReason {
    match result.get("stopReason").and_then(Value::as_str) {
        Some("max_tokens") => AgentStopReason::Completed(StopReason::MaxTokens),
        Some("max_turn_requests") => AgentStopReason::MaxTurnsReached,
        _ => AgentStopReason::Completed(StopReason::EndTurn),
    }
}

fn parse_prompt_usage(result: &Value) -> Usage {
    let Some(u) = result.get("usage") else {
        return Usage::default();
    };
    Usage {
        input_tokens: u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
        reasoning_tokens: u.get("thoughtTokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens: u
            .get("cachedReadTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: u
            .get("cachedWriteTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}
