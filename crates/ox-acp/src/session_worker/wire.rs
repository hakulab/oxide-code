//! Outbound ACP wire encoding and session update emission for [`SessionWorker`].

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use ox_core::agent::{AgentEvent, SteeringMode};
use ox_core::catalog::ModelPricing;
use ox_core::client::Usage;
use ox_core::compaction::CompactionTrigger;
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::permissions::SessionMode;
use ox_core::subagent::TeamEvent;
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::{Request as RpcRequest, RpcError};
use serde_json::{Value, json};

use super::SessionWorker;
use super::registry::permission_options_for;
use crate::config::{SessionConfigOption, build_config_options};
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

impl SessionWorker {
    pub(super) async fn send_permission_request(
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

    pub(super) async fn write_team_event(&mut self, event: &TeamEvent) -> WriteStatus {
        let Some(update) = build_team_update(event, self.client_session_caps.team) else {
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
        if let Some(turn_cost) = pricing.and_then(|rates| rates.estimate_cost_usd(&usage)) {
            let total = ((self.cumulative_cost_usd.unwrap_or(0.0) + turn_cost) * 1_000_000.0)
                .round()
                / 1_000_000.0;
            self.cumulative_cost_usd = Some(total);
        }
        let update = build_usage_update(usage, context_window, self.cumulative_cost_usd);
        self.send_session_update(update).await
    }

    pub(super) async fn write_agent_update(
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
                self.write_tool_call_result_event(
                    tool_calls,
                    ToolCallResultInput {
                        call_id: &call_id,
                        name: &name,
                        content: &content,
                        is_error,
                        display,
                    },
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
        write_tool_call_result(
            &self.writer,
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

    pub(super) async fn write_compacted(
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

    pub(super) async fn write_compaction_failed(
        &mut self,
        error: &str,
        attempts: u32,
    ) -> WriteStatus {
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

    pub(super) async fn send_session_update(&mut self, update: Value) -> WriteStatus {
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

    pub(super) async fn send_result(&mut self, id: Value, result: Value) -> WriteStatus {
        send_result_with_writer(&self.writer, &self.session_id, id, result).await
    }

    pub(super) async fn send_error(&mut self, id: Option<Value>, error: RpcError) -> WriteStatus {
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

    pub(super) fn write_status(&self) -> WriteStatus {
        if self.writer.is_closed() {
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
