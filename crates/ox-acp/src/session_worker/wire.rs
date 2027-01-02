//! Outbound ACP wire encoding and session update emission for [`SessionWorker`].

use std::collections::HashMap;
use std::path::Path;

use ox_core::agent::{AgentEvent, SteeringMessage, SteeringMode, SteeringOrigin};
use ox_core::catalog::ModelPricing;
use ox_core::client::Usage;
use ox_core::compaction::CompactionTrigger;
use ox_core::message::{
    AttachmentSource, ContentBlock, Message, MessageDisplay, format_citations_footer,
    format_server_tool_result, format_server_tool_summary,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginNoticeEvent, PluginNoticeSeverity};
use ox_core::subagent::TeamEvent;
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::RpcError;
use ox_protocol::session::encode_base64_attachment_block;
use serde_json::{Value, json};

use super::SessionWorker;
use crate::config::{SessionConfigOption, build_config_options};
use crate::event_bus::SessionEventBus;
use crate::permissions::{PendingAcpPermission, classify_tool_kind, format_tool_title};
use crate::updates::{
    ToolResultUpdate, build_team_update, build_tool_progress_update, build_tool_result_updates,
    build_usage_update, extract_tool_locations,
};
use crate::writer::{OutboundWriter, WriteStatus};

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

struct ToolCallResultInput<'a> {
    call_id: &'a str,
    name: &'a str,
    content: &'a str,
    is_error: bool,
    display: Option<Value>,
}

struct ToolCallStart<'a> {
    call_id: &'a str,
    name: &'a str,
    kind: &'a str,
    title: &'a str,
    arguments: Value,
    locations: Vec<Value>,
}

pub(super) enum PermissionSendStatus {
    Written(Option<String>),
    Closed,
}

/// Target for emitting `session/update` notifications: either the multi-client [`SessionEventBus`]
/// or a single [`OutboundWriter`] (used for direct history replay).
#[derive(Clone, Copy)]
pub(crate) enum UpdateSink<'a> {
    Bus(&'a SessionEventBus),
    Writer(&'a OutboundWriter),
}

impl UpdateSink<'_> {
    async fn send_session_update(self, session_id: &str, update: Value) -> WriteStatus {
        match self {
            Self::Bus(bus) => bus.publish_update(session_id, update).await,
            Self::Writer(writer) => writer
                .send_session_update(session_id, update)
                .await
                .unwrap_or(WriteStatus::Closed),
        }
    }
}

impl SessionWorker {
    pub(super) async fn send_permission_request(
        &mut self,
        pending: PendingAcpPermission,
        session_scoped: bool,
    ) -> PermissionSendStatus {
        let workdir = self.session.agent().workdir().to_path_buf();
        match self
            .client_router
            .request_permission(pending, &workdir, session_scoped)
            .await
        {
            Ok(req_id) => PermissionSendStatus::Written(req_id),
            Err(()) => {
                if self.is_worker_closed() {
                    PermissionSendStatus::Closed
                } else {
                    PermissionSendStatus::Written(None)
                }
            }
        }
    }

    pub(super) async fn write_team_event(&mut self, event: &TeamEvent) -> WriteStatus {
        if let TeamEvent::TurnCost { cost_micros, .. } = event {
            self.add_cost_micros(*cost_micros);
            let context_window = self.session.agent().config().context_window;
            self.sync_runtime_usage(context_window);
            let update = build_usage_update(
                self.latest_context_tokens,
                context_window,
                self.cumulative_cost_micros,
            );
            return self.send_session_update(update).await;
        }
        let Some(update) = build_team_update(event, self.effective_session_caps().team) else {
            return self.write_status();
        };
        self.send_session_update(update).await
    }

    pub(super) async fn write_usage_update(
        &mut self,
        usage: Usage,
        context_window: Option<u64>,
        pricing: Option<ModelPricing>,
    ) -> WriteStatus {
        self.cumulative_usage += usage;
        self.latest_context_tokens = usage.context_fill();
        if let Some(turn_cost_micros) = pricing.and_then(|rates| rates.estimate_cost_micros(&usage))
        {
            self.add_cost_micros(turn_cost_micros);
        }
        self.sync_runtime_usage(context_window);
        let update = build_usage_update(
            self.latest_context_tokens,
            context_window,
            self.cumulative_cost_micros,
        );
        self.send_session_update(update).await
    }

    pub(super) fn add_cost_micros(&mut self, delta: i64) {
        let current = self.cumulative_cost_micros.unwrap_or(0);
        self.cumulative_cost_micros = Some(current.saturating_add(delta));
    }

    pub(super) async fn write_agent_update(
        &mut self,
        tools: &ToolRegistry,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        event: AgentEvent,
    ) -> WriteStatus {
        if self.flush_citations_before_event(&event).await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }

        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    self.citation_buffer.wrote_text = true;
                }
                self.write_text_chunk("agent_message_chunk", &text).await
            }

            AgentEvent::ThinkingDelta(text) => {
                self.write_text_chunk("agent_thought_chunk", &text).await
            }

            AgentEvent::ToolCallStart {
                id,
                name,
                arguments,
                summary,
            } => {
                let start = ToolCallStartInput {
                    call_id: &id,
                    name: &name,
                    summary: summary.as_deref(),
                    arguments,
                };
                self.write_tool_call_start_event(tools, tool_calls, start)
                    .await
            }

            AgentEvent::ToolProgress {
                call_id, detail, ..
            } => {
                self.write_tool_call_progress(tool_calls, &call_id, &detail)
                    .await
            }

            AgentEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
                display,
            } => {
                let result = ToolCallResultInput {
                    call_id: &call_id,
                    name: &name,
                    content: &content,
                    is_error,
                    display,
                };
                self.write_tool_call_result_event(tool_calls, result).await
            }

            AgentEvent::ServerToolUse { id, name, input } => {
                self.write_server_tool_use(tools, tool_calls, &id, &name, input)
                    .await
            }

            AgentEvent::ServerToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                self.write_server_tool_result(tool_calls, &tool_use_id, &content, is_error)
                    .await
            }

            AgentEvent::Citation(citation) => {
                self.citation_buffer.pending.push(citation);
                self.write_status()
            }

            AgentEvent::SteeringInjected {
                message,
                mode,
                origin,
            } => self.write_steering_injected(&message, mode, origin).await,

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
                self.write_compacted_event(before_messages, after_messages, summary_chars, trigger)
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

    async fn write_text_chunk(&mut self, update_kind: &str, text: &str) -> WriteStatus {
        publish_text_chunk(
            UpdateSink::Bus(&self.event_bus),
            &self.session_id,
            update_kind,
            text,
        )
        .await
    }

    async fn write_server_tool_use(
        &mut self,
        tools: &ToolRegistry,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        call_id: &str,
        name: &str,
        input: Value,
    ) -> WriteStatus {
        let summary = format_server_tool_summary(&input);
        self.write_tool_call_start_event(
            tools,
            tool_calls,
            ToolCallStartInput {
                call_id,
                name,
                summary: summary.as_deref(),
                arguments: input,
            },
        )
        .await
    }

    async fn write_server_tool_result(
        &mut self,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        tool_use_id: &str,
        content: &Value,
        is_error: bool,
    ) -> WriteStatus {
        let rendered = format_server_tool_result(content, is_error);
        self.write_tool_call_result_event(
            tool_calls,
            ToolCallResultInput {
                call_id: tool_use_id,
                name: "server_tool",
                content: &rendered,
                is_error,
                display: None,
            },
        )
        .await
    }

    async fn write_tool_call_start_event(
        &mut self,
        tools: &ToolRegistry,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        input: ToolCallStartInput<'_>,
    ) -> WriteStatus {
        let workdir = self.session.agent().workdir();
        record_and_publish_tool_call_start(
            UpdateSink::Bus(&self.event_bus),
            &self.session_id,
            tools,
            workdir,
            tool_calls,
            input,
        )
        .await
    }

    async fn write_tool_call_progress(
        &mut self,
        tool_calls: &HashMap<String, InFlightToolCall>,
        call_id: &str,
        detail: &str,
    ) -> WriteStatus {
        let Some(in_flight) = tool_calls.get(call_id) else {
            return WriteStatus::Written;
        };
        let Some(update) = build_tool_progress_update(call_id, &in_flight.title, detail) else {
            return WriteStatus::Written;
        };
        self.send_session_update(update).await
    }

    async fn write_tool_call_result_event(
        &mut self,
        tool_calls: &mut HashMap<String, InFlightToolCall>,
        input: ToolCallResultInput<'_>,
    ) -> WriteStatus {
        let in_flight = tool_calls.remove(input.call_id);
        let title = in_flight
            .as_ref()
            .map_or_else(|| format_tool_title(input.name, None), |t| t.title.clone());
        let workdir = self.session.agent().workdir();
        let update = build_tool_result_updates(
            in_flight.as_ref().map(|t| &t.arguments),
            input.content,
            input.is_error,
            input.display,
            workdir,
        );
        publish_tool_call_result(
            UpdateSink::Bus(&self.event_bus),
            &self.session_id,
            input.call_id,
            &title,
            input.content,
            input.is_error,
            update,
        )
        .await
    }

    async fn write_steering_injected(
        &mut self,
        message: &Message,
        mode: SteeringMode,
        origin: SteeringOrigin,
    ) -> WriteStatus {
        let origin_str = match origin {
            SteeringOrigin::User => "user",
            SteeringOrigin::PeerMail => "peer_mail",
        };
        let content = encode_user_content_blocks(message.display_content());
        let mut payload = json!({
            "sessionUpdate": "steering_injected",
            "mode": mode.as_str(),
            "origin": origin_str,
            "content": content,
        });
        if let Some(display @ MessageDisplay::BackgroundNotifications { .. }) =
            message.display_metadata()
            && let Ok(display_value) = serde_json::to_value(display)
        {
            payload["display"] = display_value;
        }
        self.send_session_update(payload).await
    }

    pub(super) async fn write_steering_queue_update(
        &mut self,
        pending: &[(SteeringMessage, SteeringMode)],
    ) -> WriteStatus {
        let items: Vec<Value> = pending
            .iter()
            .map(|(msg, mode)| {
                let content = encode_user_content_blocks(msg.display_content());
                json!({
                    "mode": mode.as_str(),
                    "content": content,
                })
            })
            .collect();
        self.send_session_update(json!({
            "sessionUpdate": "steering_queue_update",
            "pending": items,
        }))
        .await
    }

    pub(super) async fn write_plugin_notice(&mut self, event: &PluginNoticeEvent) -> WriteStatus {
        if !self.effective_session_caps().notices {
            return self.write_status();
        }
        let plugin_name = &event.plugin_name;
        let notice_key = &event.params.key;
        let key = format!("plugin.notice.{plugin_name}.{notice_key}");
        let level = match event.params.severity {
            PluginNoticeSeverity::Info => "info",
            PluginNoticeSeverity::Warn => "warning",
            PluginNoticeSeverity::Error => "error",
            PluginNoticeSeverity::Accent => "accent",
        };
        let mut payload = json!({
            "sessionUpdate": "notice",
            "key": key,
            "level": level,
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(message) = &event.params.message {
                obj.insert("message".to_owned(), json!(message));
            }
            if let Some(started_at_ms) = event.params.started_at_ms {
                obj.insert("startedAtMs".to_owned(), json!(started_at_ms));
            }
        }
        self.send_session_update(payload).await
    }

    pub(super) async fn write_warning_notice(
        &mut self,
        notice_message: &str,
        fallback_text: &str,
    ) -> WriteStatus {
        if self.effective_session_caps().notices {
            self.send_session_update(json!({
                "sessionUpdate": "notice",
                "level": "warning",
                "message": notice_message,
            }))
            .await
        } else {
            publish_text_chunk(
                UpdateSink::Bus(&self.event_bus),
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

    pub(super) async fn write_compacting(
        &mut self,
        attempt: u32,
        max_attempts: u32,
    ) -> WriteStatus {
        if self.effective_session_caps().compaction {
            self.send_session_update(json!({
                "sessionUpdate": "compaction_update",
                "status": "in_progress",
                "attempt": attempt,
                "maxAttempts": max_attempts,
            }))
            .await
        } else {
            publish_text_chunk(
                UpdateSink::Bus(&self.event_bus),
                &self.session_id,
                "agent_thought_chunk",
                &format!(
                    "[compaction] Compacting conversation (attempt {attempt}/{max_attempts})..."
                ),
            )
            .await
        }
    }

    pub(super) async fn write_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger: CompactionTrigger,
    ) -> WriteStatus {
        if self.effective_session_caps().compaction {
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
            publish_text_chunk(
                UpdateSink::Bus(&self.event_bus),
                &self.session_id,
                "agent_thought_chunk",
                &format!("[compaction] Compacted {before_messages} messages to {after_messages}."),
            )
            .await
        }
    }

    pub(super) async fn write_compaction_failed(
        &mut self,
        error: &str,
        attempts: u32,
    ) -> WriteStatus {
        if self.effective_session_caps().compaction {
            self.send_session_update(json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": error,
                "attempts": attempts,
            }))
            .await
        } else {
            publish_text_chunk(
                UpdateSink::Bus(&self.event_bus),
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

    pub(super) async fn write_mode_and_config_updates(&mut self, mode: SessionMode) -> WriteStatus {
        if self.write_current_mode_update(mode).await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }
        let config_options = build_config_options(&self.session);
        self.write_config_option_update(&config_options).await
    }

    pub(super) async fn write_current_mode_update(&mut self, mode: SessionMode) -> WriteStatus {
        self.send_session_update(json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": mode.as_str(),
        }))
        .await
    }

    pub(super) async fn write_config_option_update(
        &mut self,
        config_options: &[SessionConfigOption],
    ) -> WriteStatus {
        self.send_session_update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": config_options,
        }))
        .await
    }

    pub(super) async fn write_turn_complete(&mut self) -> WriteStatus {
        if !self.daemon_mode {
            return self.write_status();
        }
        self.send_session_update(json!({ "sessionUpdate": "turn_complete" }))
            .await
    }

    async fn write_compacted_event(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger: CompactionTrigger,
    ) -> WriteStatus {
        self.citation_buffer.pending.clear();
        self.citation_buffer.wrote_text = false;
        self.latest_context_tokens = 0;
        self.sync_runtime_usage(self.session.agent().config().context_window);
        self.session.agent_mut().refresh_system_prompt();
        self.write_compacted(before_messages, after_messages, summary_chars, trigger)
            .await
    }

    async fn flush_citations_before_event(&mut self, event: &AgentEvent) -> WriteStatus {
        if !matches!(
            event,
            AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolCallStart { .. }
                | AgentEvent::ServerToolUse { .. }
                | AgentEvent::ServerToolResult { .. }
                | AgentEvent::SteeringInjected { .. }
        ) {
            return self.write_status();
        }
        let status = self.flush_pending_citations().await;
        self.citation_buffer.wrote_text = false;
        status
    }

    pub(super) async fn flush_pending_citations(&mut self) -> WriteStatus {
        if self.citation_buffer.pending.is_empty() {
            return self.write_status();
        }
        let citations = std::mem::take(&mut self.citation_buffer.pending);
        let Some(footer) = format_citations_footer(&citations) else {
            return self.write_status();
        };
        let chunk = if self.citation_buffer.wrote_text {
            format!("\n\n{footer}")
        } else {
            footer
        };
        self.citation_buffer.wrote_text = false;
        self.write_text_chunk("agent_message_chunk", &chunk).await
    }

    pub(super) async fn send_session_update(&mut self, update: Value) -> WriteStatus {
        self.event_bus
            .publish_update(&self.session_id, update)
            .await
    }

    pub(super) async fn send_result_to(
        &mut self,
        writer: &OutboundWriter,
        id: Value,
        result: Value,
    ) -> WriteStatus {
        let status = send_result_with_writer(writer, &self.session_id, id, result).await;
        if status == WriteStatus::Closed && self.is_worker_closed() {
            WriteStatus::Closed
        } else {
            WriteStatus::Written
        }
    }

    pub(super) async fn send_error_to(
        &mut self,
        writer: &OutboundWriter,
        id: Option<Value>,
        error: RpcError,
    ) -> WriteStatus {
        let status = match writer.send_error(id, error).await {
            Ok(status) => status,
            Err(err) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %format_args!("{err:#}"),
                    "failed to serialize ACP JSON-RPC error"
                );
                WriteStatus::Closed
            }
        };
        if status == WriteStatus::Closed && self.is_worker_closed() {
            WriteStatus::Closed
        } else {
            WriteStatus::Written
        }
    }

    pub(super) fn write_status(&self) -> WriteStatus {
        if self.is_worker_closed() {
            WriteStatus::Closed
        } else {
            WriteStatus::Written
        }
    }
}

pub(super) async fn send_result_with_writer(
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

pub(crate) async fn publish_text_chunk(
    sink: UpdateSink<'_>,
    session_id: &str,
    session_update: &str,
    text: &str,
) -> WriteStatus {
    if text.is_empty() {
        return WriteStatus::Written;
    }
    sink.send_session_update(
        session_id,
        json!({
            "sessionUpdate": session_update,
            "content": { "type": "text", "text": text },
        }),
    )
    .await
}

pub(crate) async fn publish_user_message_chunks(
    sink: UpdateSink<'_>,
    session_id: &str,
    message: &Message,
) -> WriteStatus {
    let mut chunk_idx = 0usize;
    for block in message.display_content() {
        if publish_user_content_chunk(
            sink,
            session_id,
            block,
            message.display_metadata(),
            &mut chunk_idx,
        )
        .await
            == WriteStatus::Closed
        {
            return WriteStatus::Closed;
        }
    }
    WriteStatus::Written
}

pub(crate) async fn publish_user_content_chunk(
    sink: UpdateSink<'_>,
    session_id: &str,
    block: &ContentBlock,
    display: Option<&MessageDisplay>,
    chunk_idx: &mut usize,
) -> WriteStatus {
    let Some(content) = encode_user_content_block(block) else {
        return WriteStatus::Written;
    };
    let mut update = json!({
        "sessionUpdate": "user_message_chunk",
        "content": content,
    });
    if *chunk_idx > 0 {
        update["append"] = json!(true);
    } else if let Some(display @ MessageDisplay::BackgroundNotifications { .. }) = display
        && let Ok(display_value) = serde_json::to_value(display)
    {
        update["display"] = display_value;
    }
    *chunk_idx += 1;
    sink.send_session_update(session_id, update).await
}

pub(crate) async fn record_and_publish_tool_call_start(
    sink: UpdateSink<'_>,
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
    publish_tool_call_start(
        sink,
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

async fn publish_tool_call_start(
    sink: UpdateSink<'_>,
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
    sink.send_session_update(session_id, update).await
}

pub(crate) async fn publish_tool_call_result(
    sink: UpdateSink<'_>,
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
    sink.send_session_update(session_id, update).await
}

/// Encodes an inline base64 user attachment into its ACP `session/prompt` content block JSON.
#[must_use]
pub fn encode_user_attachment_content(
    media_type: &str,
    filename: Option<&str>,
    source: &AttachmentSource,
) -> Option<Value> {
    let AttachmentSource::Base64 { data } = source else {
        return None;
    };
    Some(encode_base64_attachment_block(media_type, filename, data))
}

pub(crate) fn encode_user_content_block(block: &ContentBlock) -> Option<Value> {
    match block {
        ContentBlock::Text { text, .. } if !text.is_empty() => Some(json!({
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

pub(crate) fn encode_user_content_blocks(blocks: &[ContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(encode_user_content_block)
        .collect()
}
