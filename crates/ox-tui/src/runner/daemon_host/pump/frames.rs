//! Inbound daemon frame handling for [`super::DaemonPump`].

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMessage};
use ox_core::client::{StopReason, Usage};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_core::plugin::{PluginCommandOutput, PluginError};
use ox_daemon::{
    DaemonAttachResult, DaemonFrame, DaemonListSessionsResult, SessionCloseResult,
    SessionCompactResult, SessionContextMetadataResult, SessionForkResult,
    SessionInvokePluginCommandResult, SessionRewindResult,
};
use ox_jsonrpc::{Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::super::handshake::{extract_modes_and_config, extract_modes_and_config_from_value};
use super::super::translate::{
    DaemonConfigUpdate, TranslatedSessionUpdate, build_permission_request_from_rpc,
    decode_acp_content_array, parse_config_options, rpc_id_to_string, translate_session_update,
};
use super::super::{
    ACP_CANCEL_REQUEST_METHOD, ACP_CONFIG_ID_MODEL, DaemonCommand, DaemonHostEvent, DaemonTuiExit,
};
use super::{DaemonPump, PendingAfterNewSession, PendingPluginCommand, PendingRpcKind};
use crate::runner::actions::parse_plugin_view;
use crate::runner::events::{SHELL_INJECT_NOTICE_KEY, format_shell_inject_error};
use crate::runner::state::{BackgroundEvent, PluginCommandOutcome};

impl DaemonPump {
    pub(super) async fn handle_frame(&mut self, frame: DaemonFrame) -> bool {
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

    fn send_primary(&self, session_id: &str, event: DaemonHostEvent) {
        if self.is_primary_session(session_id) {
            _ = self.daemon_tx.send(event);
        }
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
                } else {
                    self.send_primary(&session_id, DaemonHostEvent::OutOfBandAgentEvent { event });
                }
            }

            TranslatedSessionUpdate::UserMessageChunk {
                session_id,
                block,
                display,
                append,
            } => self.send_primary(
                &session_id,
                DaemonHostEvent::UserMessageChunk {
                    block,
                    display,
                    append,
                },
            ),

            TranslatedSessionUpdate::SteeringQueueUpdated {
                session_id,
                pending,
            } => self.send_primary(
                &session_id,
                DaemonHostEvent::SteeringQueueUpdated { pending },
            ),

            TranslatedSessionUpdate::UsageUpdate {
                session_id,
                used_tokens,
                context_window,
                cost_micros,
            } => self.send_primary(
                &session_id,
                DaemonHostEvent::UsageUpdate {
                    used_tokens,
                    context_window,
                    cost_micros,
                },
            ),

            TranslatedSessionUpdate::Notice {
                session_id,
                key,
                level,
                message,
                started_at_ms,
            } => self.send_primary(
                &session_id,
                DaemonHostEvent::Notice {
                    key,
                    level,
                    message,
                    started_at_ms,
                },
            ),

            TranslatedSessionUpdate::ModeUpdated { session_id, mode } => {
                self.send_primary(&session_id, DaemonHostEvent::ModeUpdated { mode });
            }

            TranslatedSessionUpdate::ConfigOptionsUpdated { session_id, update } => {
                self.send_primary(&session_id, DaemonHostEvent::ConfigOptionsUpdated(update));
            }

            TranslatedSessionUpdate::Team(event) => {
                _ = self.daemon_tx.send(DaemonHostEvent::TeamEvent(event));
            }

            TranslatedSessionUpdate::SessionRewound {
                session_id,
                turn_index,
                files_only,
            } => self.send_primary(
                &session_id,
                DaemonHostEvent::SessionRewound {
                    turn_index,
                    files_only,
                },
            ),

            TranslatedSessionUpdate::AvailableCommands {
                session_id,
                commands,
            } => self.send_primary(&session_id, DaemonHostEvent::AvailableCommands(commands)),

            TranslatedSessionUpdate::TurnComplete { session_id } => {
                if !self.active_turn_streams.contains_key(&session_id) {
                    self.send_primary(&session_id, DaemonHostEvent::TurnComplete);
                }
            }

            TranslatedSessionUpdate::Ignored => {}
        }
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

    #[expect(
        clippy::too_many_lines,
        reason = "single exhaustive response dispatch keeps every PendingRpcKind variant compiler-checked"
    )]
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
            PendingRpcKind::Compact {
                compact_id,
                reply_tx,
            } => {
                _ = self.active_compact_rpc_ids.remove(&compact_id);
                _ = reply_tx.send(decode_rpc_result::<SessionCompactResult>(resp));
            }
            PendingRpcKind::Rewind { reply_tx } => {
                _ = reply_tx.send(decode_rpc_result::<SessionRewindResult>(resp));
            }
            PendingRpcKind::Fork { reply_tx } => {
                _ = reply_tx.send(decode_rpc_result::<SessionForkResult>(resp));
            }
            PendingRpcKind::SwitchAttach {
                old_session_id,
                new_session_id,
                cwd,
                reply_tx,
            } => {
                return self
                    .resp_switch_attach(old_session_id, new_session_id, cwd, reply_tx, resp)
                    .await;
            }
            PendingRpcKind::SwitchLoad {
                old_session_id,
                new_session_id,
                reply_tx,
            } => {
                return self
                    .resp_switch_load(old_session_id, new_session_id, reply_tx, resp)
                    .await;
            }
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
                    return self.query_context_metadata(sid).await;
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
            PendingRpcKind::RecallSteering { session_id } => {
                self.resp_recall_steering(&session_id, &resp);
            }
            PendingRpcKind::PromoteSteering { session_id } => {
                self.resp_promote_steering(&session_id, &resp);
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
        let Some((res, sid)) = resp.result.as_ref().and_then(|res| {
            let sid = res.get("sessionId").and_then(Value::as_str)?;
            Some((res, sid.to_owned()))
        }) else {
            self.fail_pending_new_session(queued, "session/new response missing sessionId");
            return true;
        };
        self.set_primary_session_id(Some(sid.clone()));
        _ = self.daemon_tx.send(DaemonHostEvent::SessionBound {
            session_id: sid.clone(),
        });
        let extracted = extract_modes_and_config_from_value(res);
        _ = self
            .daemon_tx
            .send(DaemonHostEvent::ConfigOptionsUpdated(extracted));
        if !self.query_context_metadata(sid.clone()).await {
            return false;
        }
        for item in queued {
            let ok = match item {
                PendingAfterNewSession::Prompt { prompt, event_tx } => {
                    self.send_prompt_on_session(sid.clone(), prompt, event_tx)
                        .await
                }
                PendingAfterNewSession::InjectContext { content } => {
                    self.send_inject_context(sid.clone(), content).await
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
        if event_tx.is_closed() {
            return self.close_session_if_last(sid).await;
        }
        _ = self.daemon_tx.send(DaemonHostEvent::SideSessionBound {
            session_id: sid.clone(),
        });
        self.send_side_prompt(sid, prompt, event_tx).await
    }

    async fn resp_switch_attach(
        &mut self,
        old_session_id: Option<String>,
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
            if !self.detach_previous_session(old_session_id).await {
                return false;
            }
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
            self.send_switch_load(old_session_id, new_session_id, &cwd, reply_tx)
                .await
        }
    }

    async fn resp_switch_load(
        &mut self,
        old_session_id: Option<String>,
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
        resp: RpcResponse,
    ) -> bool {
        let buffered = self
            .pending_switch_session
            .take()
            .map(|(_, frames)| frames)
            .unwrap_or_default();
        if let Some(err) = resp.error {
            _ = reply_tx.send(Err(err.message));
            return true;
        }
        self.set_primary_session_id(Some(new_session_id));
        if !self.detach_previous_session(old_session_id).await {
            return false;
        }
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
        true
    }

    fn resp_inject_context(&self, resp: RpcResponse) {
        if let Some(err) = resp.error {
            self.emit_shell_inject_error(&err.message);
        }
    }

    fn resp_recall_steering(&self, session_id: &str, resp: &RpcResponse) {
        if !self.is_primary_session(session_id) {
            return;
        }
        if resp.error.is_none()
            && let Some(content) = resp
                .result
                .as_ref()
                .and_then(|res| res.get("message"))
                .and_then(|msg| msg.get("content"))
                .and_then(Value::as_array)
        {
            let blocks = decode_acp_content_array(content);
            let message = SteeringMessage::blocks(blocks);
            if !message.is_empty() {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::SteeringRecalled { message });
            }
        }
    }

    fn resp_promote_steering(&self, session_id: &str, resp: &RpcResponse) {
        if !self.is_primary_session(session_id) {
            return;
        }
        if let Some(err) = &resp.error {
            let error = &err.message;
            tracing::warn!(
                session_id = %session_id,
                error = %error,
                "daemon steering promote failed"
            );
            _ = self.daemon_tx.send(DaemonHostEvent::Notice {
                key: None,
                level: "warn".to_owned(),
                message: Some(format!("Could not send queued steering: {error}")),
                started_at_ms: None,
            });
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
            resolved_model = parsed
                .model_display_name
                .clone()
                .or_else(|| parsed.model.clone());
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
            return self.query_context_metadata(session_id.to_owned()).await;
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

    fn is_primary_session(&self, session_id: &str) -> bool {
        self.primary_session_id.as_deref() == Some(session_id)
    }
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

fn parse_prompt_stop_reason(result: &Value) -> AgentStopReason {
    match result.get("stopReason").and_then(Value::as_str) {
        Some("max_tokens") => AgentStopReason::Completed(StopReason::MaxTokens),
        Some("max_turn_requests") => AgentStopReason::MaxTurnsReached,
        _ => AgentStopReason::Completed(StopReason::EndTurn),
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
                    description: res.description,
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

fn decode_rpc_result<T: serde::de::DeserializeOwned>(
    resp: RpcResponse,
) -> std::result::Result<T, String> {
    if let Some(err) = resp.error {
        return Err(err.message);
    }
    let val = resp.result.unwrap_or(Value::Null);
    serde_json::from_value(val).map_err(|err| format!("failed to decode daemon response: {err}"))
}
