//! Outbound daemon command dispatch for [`super::DaemonPump`].

use std::path::PathBuf;

use ox_core::agent::{AgentEvent, SteeringMessage, SteeringMode};
use ox_core::permissions::SessionMode;
use ox_daemon::{
    DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD, DaemonAttachMode,
    DaemonAttachParams, DaemonDetachParams, DaemonListSessionsParams, DaemonSessionInfo,
    SESSION_BTW_METHOD, SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD,
    SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD,
    SESSION_STEERING_METHOD, SessionBtwParams, SessionCloseParams, SessionCompactParams,
    SessionCompactResult, SessionContextMetadataParams, SessionDetachTaskParams, SessionForkParams,
    SessionForkResult, SessionInjectContextParams, SessionRewindParams, SessionRewindResult,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::super::handshake::{session_load_params, session_new_params};
use super::super::{
    ACP_CANCEL_REQUEST_METHOD, DaemonCommand, DaemonInvokePluginCommand, DaemonTuiExit,
    encode_content_blocks,
};
use super::{DaemonPump, PendingAfterNewSession, PendingPluginCommand, PendingRpcKind};

impl DaemonPump {
    pub(super) async fn handle_command(&mut self, cmd: DaemonCommand) -> bool {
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

    async fn cmd_set_mode(&mut self, session_id: String, mode: SessionMode) -> bool {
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
        params: SessionRewindParams,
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

    pub(super) async fn cmd_query_context_metadata(&mut self, session_id: String) -> bool {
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

    pub(super) async fn send_prompt_on_session(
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
}
