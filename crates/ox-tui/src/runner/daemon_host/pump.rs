//! Background Unix-socket pump task for [`super::DaemonRunnerHost`].

mod commands;
mod frames;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use ox_core::agent::AgentEvent;
use ox_daemon::{
    DAEMON_DETACH_METHOD, DaemonDetachParams, DaemonFrame, DaemonSessionInfo, SESSION_CLOSE_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_INJECT_CONTEXT_METHOD, SessionCloseParams,
    SessionCompactResult, SessionContextMetadataParams, SessionForkResult,
    SessionInjectContextParams, SessionRewindResult,
};
use ox_jsonrpc::{
    LineReader, Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse,
    write_message,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};

use super::handshake::{StartupReplay, session_load_params};
use super::{DaemonCommand, DaemonHostEvent, DaemonTuiExit};
use crate::runner::state::BackgroundEvent;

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
        compact_id: u64,
        reply_tx: oneshot::Sender<std::result::Result<SessionCompactResult, String>>,
    },
    Rewind {
        reply_tx: oneshot::Sender<std::result::Result<SessionRewindResult, String>>,
    },
    Fork {
        reply_tx: oneshot::Sender<std::result::Result<SessionForkResult, String>>,
    },
    SwitchAttach {
        old_session_id: Option<String>,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    SwitchLoad {
        old_session_id: Option<String>,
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
    RecallSteering {
        session_id: String,
    },
    PromoteSteering {
        session_id: String,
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
    reader: LineReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    buffered_frames: VecDeque<DaemonFrame>,
    cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    daemon_tx: mpsc::UnboundedSender<DaemonHostEvent>,
    shared_session_id: Arc<Mutex<Option<String>>>,
    disconnected: Arc<AtomicBool>,
    primary_session_id: Option<String>,
    read_only: bool,
    untrusted: bool,
    replay: StartupReplay,
    active_turn_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_btw_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_btw_rpc_ids: HashMap<String, u64>,
    active_compact_rpc_ids: HashMap<u64, u64>,
    active_side_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_side_session_id: Option<String>,
    side_session_id: Option<String>,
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
    pub(super) replay: StartupReplay,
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
            replay: init.replay,
            active_turn_streams: HashMap::new(),
            active_btw_streams: HashMap::new(),
            active_btw_rpc_ids: HashMap::new(),
            active_compact_rpc_ids: HashMap::new(),
            active_side_streams: HashMap::new(),
            active_side_session_id: None,
            side_session_id: None,
            pending_new_session: None,
            pending_switch_session: None,
            pending_rpcs: HashMap::new(),
        }
    }

    pub(super) async fn run(&mut self, mut cmd_rx: mpsc::UnboundedReceiver<DaemonCommand>) {
        if let StartupReplay::Expected {
            replayed_from_snapshot: true,
            ..
        } = self.replay
            && self.primary_session_id.is_some()
        {
            _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
        }
        while let Some(frame) = self.buffered_frames.pop_front() {
            if !self.handle_frame(frame).await {
                return;
            }
        }
        if let StartupReplay::Expected { is_busy, .. } = self.replay
            && self.primary_session_id.is_some()
        {
            _ = self
                .daemon_tx
                .send(DaemonHostEvent::ReplayComplete { is_busy });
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

    async fn send_prompt_on_session(
        &mut self,
        sid: String,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.active_turn_streams.insert(sid.clone(), event_tx);
        self.send_rpc_or_disconnect(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": prompt }),
            PendingRpcKind::Prompt { session_id: sid },
        )
        .await
    }

    async fn send_side_prompt(
        &mut self,
        sid: String,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.side_session_id = Some(sid.clone());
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

    async fn close_session_if_last(&mut self, session_id: String) -> bool {
        if self.read_only {
            return true;
        }
        self.send_typed_rpc(
            SESSION_CLOSE_METHOD,
            SessionCloseParams {
                session_id,
                if_last_client: true,
            },
            PendingRpcKind::FireAndForget,
        )
        .await
    }

    async fn send_switch_load(
        &mut self,
        old_session_id: Option<String>,
        new_session_id: String,
        cwd: &str,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    ) -> bool {
        self.pending_switch_session = Some((new_session_id.clone(), Vec::new()));
        self.send_rpc_or_disconnect(
            "session/load",
            session_load_params(&new_session_id, cwd, self.untrusted),
            PendingRpcKind::SwitchLoad {
                old_session_id,
                new_session_id,
                reply_tx,
            },
        )
        .await
    }

    async fn detach_previous_session(&mut self, old_session_id: Option<String>) -> bool {
        let Some(old_id) = old_session_id else {
            return true;
        };
        self.send_typed_rpc(
            DAEMON_DETACH_METHOD,
            DaemonDetachParams { session_id: old_id },
            PendingRpcKind::FireAndForget,
        )
        .await
    }

    async fn query_context_metadata(&mut self, session_id: String) -> bool {
        self.send_typed_rpc(
            SESSION_CONTEXT_METADATA_METHOD,
            SessionContextMetadataParams { session_id },
            PendingRpcKind::ContextMetadata,
        )
        .await
    }

    async fn send_inject_context(&mut self, session_id: String, content: String) -> bool {
        self.send_typed_rpc(
            SESSION_INJECT_CONTEXT_METHOD,
            SessionInjectContextParams {
                session_id,
                content,
            },
            PendingRpcKind::InjectContext,
        )
        .await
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
}
