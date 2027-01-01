//! Pure ACP notification and permission request translation for [`super::DaemonRunnerHost`].

use ox_core::agent::{AgentEvent, SteeringMessage, SteeringMode, SteeringOrigin};
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::config::parse_max_parallel_tool_calls;
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message, MessageDisplay};
use ox_core::permissions::{PermissionCacheTarget, PermissionDecisionScope, SessionMode};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_daemon::{AcpPromptBlock, decode_acp_content_block, decode_acp_content_blocks};
use ox_jsonrpc::Request as RpcRequest;
use ox_protocol::display::ToolDisplay;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{
    ACP_CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, ACP_CONFIG_ID_MODEL, ACP_CONFIG_ID_THOUGHT_LEVEL,
};
use crate::app::{DaemonModelOption, SessionTarget};
use crate::input::command::{DaemonCommandSpec, PluginCommandTarget};
use crate::permissions::PendingPermissionRequest;

/// Tri-state reasoning-effort delta decoded from ACP `configOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EffortUpdate {
    #[default]
    Unchanged,
    Clear,
    Set(ReasoningEffort),
}

/// Tri-state parallel tool concurrency delta decoded from ACP `configOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ConcurrencyUpdate {
    #[default]
    Unchanged,
    Unlimited,
    Limit(usize),
}

/// Decoded session configuration update from ACP `modes` and `configOptions`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DaemonConfigUpdate {
    pub(crate) model: Option<String>,
    pub(crate) model_display_name: Option<String>,
    pub(crate) context_window: Option<u64>,
    pub(crate) model_options: Vec<DaemonModelOption>,
    pub(crate) effort: EffortUpdate,
    pub(crate) max_parallel_tool_calls: ConcurrencyUpdate,
    pub(crate) mode: Option<SessionMode>,
    pub(crate) has_permission_classifier: Option<bool>,
}

impl DaemonConfigUpdate {
    pub(crate) fn merge(&mut self, other: Self) {
        if let Some(next_model) = other.model {
            if self.model.as_deref() != Some(next_model.as_str()) {
                self.model_display_name = None;
                self.context_window = None;
            }
            self.model = Some(next_model);
        }
        if other.model_display_name.is_some() {
            self.model_display_name = other.model_display_name;
        }
        if other.context_window.is_some() {
            self.context_window = other.context_window;
        }
        if !other.model_options.is_empty() {
            self.model_options = other.model_options;
        }
        if other.effort != EffortUpdate::Unchanged {
            self.effort = other.effort;
        }
        if other.max_parallel_tool_calls != ConcurrencyUpdate::Unchanged {
            self.max_parallel_tool_calls = other.max_parallel_tool_calls;
        }
        if other.mode.is_some() {
            self.mode = other.mode;
        }
        if other.has_permission_classifier.is_some() {
            self.has_permission_classifier = other.has_permission_classifier;
        }
    }
}

/// Pure translated representation of an inbound ACP `session/update` notification.
#[derive(Debug, PartialEq)]
pub(crate) enum TranslatedSessionUpdate {
    /// Update tagged with `_meta.btwId` destined for an active `/btw` stream.
    Btw { btw_id: String, event: AgentEvent },
    /// Standard turn `AgentEvent` routed to an active turn stream or out-of-band.
    Agent {
        session_id: String,
        event: AgentEvent,
    },
    /// User content chunk from history replay or another attached client.
    UserMessageChunk {
        session_id: String,
        block: ContentBlock,
        display: Option<MessageDisplay>,
        append: bool,
    },
    /// Updated pending user steering queue from the daemon.
    SteeringQueueUpdated {
        session_id: String,
        pending: Vec<SteeringMessage>,
    },
    /// Usage and cost update.
    UsageUpdate {
        session_id: String,
        used_tokens: u64,
        context_window: Option<u64>,
        cost_micros: Option<i64>,
    },
    /// Structured notice.
    Notice {
        session_id: String,
        key: Option<String>,
        level: String,
        message: Option<String>,
        started_at_ms: Option<i64>,
    },
    /// Session mode change.
    ModeUpdated {
        session_id: String,
        mode: SessionMode,
    },
    /// Config options update.
    ConfigOptionsUpdated {
        session_id: String,
        update: DaemonConfigUpdate,
    },
    /// Structured team update.
    Team(TeamEvent),
    /// Session rewound notification.
    SessionRewound {
        session_id: String,
        turn_index: usize,
        files_only: bool,
    },
    /// Slash commands advertised by the daemon for the active session.
    AvailableCommands {
        session_id: String,
        commands: Vec<DaemonCommandSpec>,
    },
    /// Turn completed on the daemon.
    TurnComplete { session_id: String },
    /// Ignored or unrecognized update kind.
    Ignored,
}

/// Translates an ACP `session/update` notification `params` payload into a typed
/// [`TranslatedSessionUpdate`].
#[must_use]
pub(crate) fn translate_session_update(params: &Value) -> TranslatedSessionUpdate {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(update) = params.get("update") else {
        return TranslatedSessionUpdate::Ignored;
    };
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return TranslatedSessionUpdate::Ignored;
    };

    if let Some(btw_id) = params
        .get("_meta")
        .and_then(|meta| meta.get("btwId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return translate_btw_update(btw_id, kind, update);
    }

    match kind {
        "agent_message_chunk" => translate_text_chunk(&session_id, update, AgentEvent::TextDelta),
        "agent_thought_chunk" => {
            translate_text_chunk(&session_id, update, AgentEvent::ThinkingDelta)
        }
        "user_message_chunk" => translate_user_message_chunk(&session_id, update),
        "tool_call" => translate_tool_call_start(&session_id, update),
        "tool_call_update" => translate_tool_call_update(&session_id, update),
        "usage_update" => translate_usage_update(&session_id, update),
        "steering_injected" => translate_steering_injected(&session_id, update),
        "steering_queue_update" => translate_steering_queue_update(&session_id, update),
        "compaction_update" => translate_compaction_update(&session_id, update),
        "notice" => translate_notice_update(&session_id, update),
        "current_mode_update" => update
            .get("currentModeId")
            .and_then(Value::as_str)
            .and_then(|raw| raw.parse::<SessionMode>().ok())
            .map_or(TranslatedSessionUpdate::Ignored, |mode| {
                TranslatedSessionUpdate::ModeUpdated { session_id, mode }
            }),
        "config_option_update" => translate_config_option_update(&session_id, update),
        "team_update" => translate_team_update(update).map_or(
            TranslatedSessionUpdate::Ignored,
            TranslatedSessionUpdate::Team,
        ),
        "session_rewound" => translate_session_rewound(&session_id, update),
        "available_commands_update" => translate_available_commands_update(&session_id, update),
        "turn_complete" => TranslatedSessionUpdate::TurnComplete { session_id },
        _ => TranslatedSessionUpdate::Ignored,
    }
}

/// Parses a `session/request_permission` JSON-RPC request into a [`PendingPermissionRequest`]
/// and returns `(request, allow_always_offered, decision_rx, scope_rx)`.
#[must_use]
pub(crate) fn build_permission_request_from_rpc(
    req: &RpcRequest,
    primary_session_id: Option<&str>,
) -> Option<(
    PendingPermissionRequest,
    bool,
    oneshot::Receiver<PermissionDecision>,
    oneshot::Receiver<PermissionDecisionScope>,
)> {
    let rpc_id = req.id.as_ref()?;
    let request_id_str = rpc_id_to_string(rpc_id);
    let params = req.params.as_ref()?;
    let session_id = params.get("sessionId").and_then(Value::as_str);
    let target = match (session_id, primary_session_id) {
        (Some(sid), Some(primary)) if sid != primary => SessionTarget::Attached(sid.to_owned()),
        _ => SessionTarget::Root,
    };

    let tool_call = params.get("toolCall")?;
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let (tool_name, _) =
        parse_tool_name_and_summary(tool_call.get("name").and_then(Value::as_str), title);
    let arguments = tool_call
        .get("rawInput")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let reason = tool_call
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("content"))
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let allow_always_offered =
        params
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|opts| {
                opts.iter()
                    .any(|o| o.get("optionId").and_then(Value::as_str) == Some("allow_always"))
            });

    let (reply_tx, reply_rx) = oneshot::channel();
    let (scope_tx, scope_rx) = oneshot::channel();
    let mut pending = PendingPermissionRequest::new(tool_name, arguments, reason, reply_tx)
        .with_target(target)
        .with_request_id(request_id_str)
        .with_scope_reply(scope_tx);
    if !allow_always_offered {
        pending = pending.with_cache_target(PermissionCacheTarget::Uncacheable);
    }

    Some((pending, allow_always_offered, reply_rx, scope_rx))
}

pub(super) fn parse_config_options(options: &[Value]) -> DaemonConfigUpdate {
    let mut parsed = DaemonConfigUpdate::default();
    let mut has_model_option = false;
    let mut has_thought_level = false;

    for opt in options {
        let Some(id) = opt.get("id").and_then(Value::as_str) else {
            continue;
        };
        let current = opt.get("currentValue").and_then(Value::as_str);
        match id {
            ACP_CONFIG_ID_MODEL => {
                has_model_option = true;
                if let Some(val) = current.filter(|v| !v.is_empty()) {
                    parsed.model = Some(val.to_owned());
                }
                if let Some(meta) = opt.get("_meta") {
                    parsed.model_display_name = trimmed_non_empty(meta, "displayName");
                    parsed.context_window = meta
                        .get("contextWindow")
                        .and_then(Value::as_u64)
                        .filter(|&w| w > 0);
                }
                if let Some(entries) = opt.get("options").and_then(Value::as_array) {
                    parsed.model_options = entries
                        .iter()
                        .filter_map(|item| {
                            let value = item
                                .get("value")
                                .and_then(Value::as_str)
                                .filter(|v| !v.is_empty())?;
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|v| !v.is_empty())
                                .unwrap_or(value);
                            let description = trimmed_non_empty(item, "description");
                            let display_name = item
                                .get("_meta")
                                .and_then(|meta| trimmed_non_empty(meta, "displayName"))
                                .or_else(|| (name != value).then(|| name.to_owned()));
                            Some(DaemonModelOption {
                                value: value.to_owned(),
                                name: name.to_owned(),
                                description,
                                display_name,
                            })
                        })
                        .collect();
                }
            }
            ACP_CONFIG_ID_THOUGHT_LEVEL => {
                has_thought_level = true;
                if let Some(val) = current {
                    if val == "default" {
                        parsed.effort = EffortUpdate::Clear;
                    } else if let Ok(effort) =
                        serde_json::from_value::<ReasoningEffort>(Value::String(val.to_owned()))
                    {
                        parsed.effort = EffortUpdate::Set(effort);
                    }
                }
            }
            ACP_CONFIG_ID_MAX_PARALLEL_TOOL_CALLS => {
                if let Some(val) = current
                    && let Ok(limit) = parse_max_parallel_tool_calls(val)
                {
                    parsed.max_parallel_tool_calls = match limit {
                        Some(n) => ConcurrencyUpdate::Limit(n),
                        None => ConcurrencyUpdate::Unlimited,
                    };
                }
            }
            "mode" => {
                if let Some(val) = current {
                    parsed.mode = val.parse::<SessionMode>().ok();
                }
                if let Some(entries) = opt.get("options").and_then(Value::as_array) {
                    parsed.has_permission_classifier = Some(entries.iter().any(|item| {
                        item.get("value").and_then(Value::as_str)
                            == Some(SessionMode::Auto.as_str())
                    }));
                }
            }
            _ => {}
        }
    }

    if has_model_option && !has_thought_level && parsed.effort == EffortUpdate::Unchanged {
        parsed.effort = EffortUpdate::Clear;
    }

    parsed
}

pub(super) fn rpc_id_to_string(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn trimmed_non_empty(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn translate_btw_update(btw_id: &str, kind: &str, update: &Value) -> TranslatedSessionUpdate {
    let text = extract_chunk_text(update).unwrap_or_default();
    let event = match kind {
        "agent_message_chunk" if !text.is_empty() => Some(AgentEvent::TextDelta(text)),
        "agent_thought_chunk" if !text.is_empty() => Some(AgentEvent::ThinkingDelta(text)),
        _ => None,
    };
    event.map_or(TranslatedSessionUpdate::Ignored, |event| {
        TranslatedSessionUpdate::Btw {
            btw_id: btw_id.to_owned(),
            event,
        }
    })
}

fn translate_text_chunk(
    session_id: &str,
    update: &Value,
    wrap: impl FnOnce(String) -> AgentEvent,
) -> TranslatedSessionUpdate {
    extract_chunk_text(update).filter(|t| !t.is_empty()).map_or(
        TranslatedSessionUpdate::Ignored,
        |text| TranslatedSessionUpdate::Agent {
            session_id: session_id.to_owned(),
            event: wrap(text),
        },
    )
}

fn translate_notice_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let key = update
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned);
    let level = update
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info")
        .to_owned();
    let message = update
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    let started_at_ms = update.get("startedAtMs").and_then(Value::as_i64);
    if message.is_none() && key.is_none() {
        TranslatedSessionUpdate::Ignored
    } else {
        TranslatedSessionUpdate::Notice {
            session_id: session_id.to_owned(),
            key,
            level,
            message,
            started_at_ms,
        }
    }
}

fn translate_session_rewound(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let turn_index = update
        .get("turnIndex")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let files_only = update
        .get("filesOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    TranslatedSessionUpdate::SessionRewound {
        session_id: session_id.to_owned(),
        turn_index,
        files_only,
    }
}

fn translate_available_commands_update(
    session_id: &str,
    update: &Value,
) -> TranslatedSessionUpdate {
    let Some(entries) = update.get("availableCommands").and_then(Value::as_array) else {
        return TranslatedSessionUpdate::Ignored;
    };
    let commands = entries
        .iter()
        .filter_map(|entry| {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(|raw| raw.strip_prefix('/').unwrap_or(raw))
                .filter(|raw| !raw.is_empty())?
                .to_owned();
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let usage = entry
                .get("input")
                .and_then(|input| input.get("hint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|hint| !hint.is_empty())
                .map(str::to_owned);
            let meta = entry.get("_meta");
            let plugin_target = meta.and_then(|meta| {
                let plugin = meta
                    .get("plugin")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let command = meta
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                Some(PluginCommandTarget {
                    plugin: plugin.to_owned(),
                    command: command.to_owned(),
                })
            });
            let requires_args = meta
                .and_then(|meta| meta.get("requiresArgs"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(DaemonCommandSpec {
                name,
                description,
                usage,
                requires_args,
                plugin_target,
            })
        })
        .collect();
    TranslatedSessionUpdate::AvailableCommands {
        session_id: session_id.to_owned(),
        commands,
    }
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    content.as_str().map(str::to_owned)
}

fn translate_tool_call_start(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (name, summary) =
        parse_tool_name_and_summary(update.get("name").and_then(Value::as_str), title);
    let arguments = update.get("rawInput").cloned().unwrap_or_else(|| json!({}));
    TranslatedSessionUpdate::Agent {
        session_id: session_id.to_owned(),
        event: AgentEvent::ToolCallStart {
            id,
            name,
            arguments,
            summary,
        },
    }
}

fn translate_tool_call_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (name, _) = parse_tool_name_and_summary(update.get("name").and_then(Value::as_str), title);
    let status = update
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("in_progress");

    match status {
        "completed" | "failed" => {
            let is_error = status == "failed";
            let content = extract_tool_result_text(update);
            let display = extract_tool_result_display(update);
            TranslatedSessionUpdate::Agent {
                session_id: session_id.to_owned(),
                event: AgentEvent::ToolResult {
                    call_id,
                    name,
                    content,
                    is_error,
                    display,
                },
            }
        }
        _ => {
            let detail = extract_progress_detail(title).unwrap_or_else(|| title.to_owned());
            TranslatedSessionUpdate::Agent {
                session_id: session_id.to_owned(),
                event: AgentEvent::ToolProgress {
                    call_id,
                    name,
                    detail,
                },
            }
        }
    }
}

fn parse_tool_name_and_summary(
    explicit_name: Option<&str>,
    title: &str,
) -> (String, Option<String>) {
    if let Some(name) = explicit_name.filter(|n| !n.is_empty()) {
        let prefix = format!("{name}: ");
        let summary = title
            .strip_prefix(&prefix)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return (name.to_owned(), summary);
    }
    if let Some((head, tail)) = title.split_once(": ") {
        let summary = tail.trim();
        let summary = (!summary.is_empty()).then(|| summary.to_owned());
        (head.trim().to_owned(), summary)
    } else {
        (title.trim().to_owned(), None)
    }
}

fn extract_progress_detail(title: &str) -> Option<String> {
    let start = title.rfind(" (")?;
    let rest = &title[start + 2..];
    let detail = rest.strip_suffix(')')?.trim();
    (!detail.is_empty()).then(|| detail.to_owned())
}

fn extract_tool_result_text(update: &Value) -> String {
    if let Some(raw) = update.get("rawOutput").and_then(Value::as_str) {
        return raw.to_owned();
    }
    if let Some(items) = update.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = items
            .iter()
            .filter_map(|item| {
                item.get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    String::new()
}

fn extract_tool_result_display(update: &Value) -> Option<Value> {
    let items = update.get("content").and_then(Value::as_array)?;
    let mut blocks = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("diff") {
            let path = item.get("path").and_then(Value::as_str).map(str::to_owned);
            let old_text = item
                .get("oldText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let new_text = item
                .get("newText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            blocks.push(json!({
                "type": "diff",
                "path": path,
                "old_text": old_text,
                "new_text": new_text,
                "content": "",
            }));
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let val = json!({ "blocks": blocks });
    ToolDisplay::from_value(val.clone()).ok().map(|_| val)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "USD float to micro-dollars integer conversion for display"
)]
fn translate_usage_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let used_tokens = update.get("used").and_then(Value::as_u64).unwrap_or(0);
    let context_window = update
        .get("size")
        .and_then(Value::as_u64)
        .filter(|&size| size > 0);
    let cost_micros = update
        .get("cost")
        .and_then(|c| c.get("amount"))
        .and_then(Value::as_f64)
        .map(|usd| (usd * 1_000_000.0).round() as i64);
    TranslatedSessionUpdate::UsageUpdate {
        session_id: session_id.to_owned(),
        used_tokens,
        context_window,
        cost_micros,
    }
}

pub(super) fn acp_block_to_content_block(block: AcpPromptBlock) -> Option<ContentBlock> {
    match block {
        AcpPromptBlock::Text { text } => (!text.is_empty()).then_some(ContentBlock::Text { text }),
        AcpPromptBlock::Base64Attachment {
            media_type,
            filename,
            data,
        } => Some(ContentBlock::Attachment {
            media_type,
            filename,
            source: AttachmentSource::Base64 { data },
        }),
        AcpPromptBlock::FileLink { .. } => None,
    }
}

pub(super) fn decode_acp_content_array(values: &[Value]) -> Vec<ContentBlock> {
    decode_acp_content_blocks(values)
        .into_iter()
        .filter_map(acp_block_to_content_block)
        .collect()
}

fn translate_user_message_chunk(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let Some(content) = update.get("content") else {
        return TranslatedSessionUpdate::Ignored;
    };
    let block = decode_acp_content_block(content)
        .and_then(acp_block_to_content_block)
        .or_else(|| {
            content
                .as_str()
                .filter(|text| !text.is_empty())
                .map(|text| ContentBlock::Text {
                    text: text.to_owned(),
                })
        });
    let Some(block) = block else {
        return TranslatedSessionUpdate::Ignored;
    };
    let display = update
        .get("display")
        .and_then(|value| serde_json::from_value::<MessageDisplay>(value.clone()).ok());
    let append = update
        .get("append")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    TranslatedSessionUpdate::UserMessageChunk {
        session_id: session_id.to_owned(),
        block,
        display,
        append,
    }
}

fn translate_steering_injected(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let mode = match update.get("mode").and_then(Value::as_str) {
        Some("interrupt") => SteeringMode::Interrupt,
        _ => SteeringMode::Queue,
    };
    let origin = match update.get("origin").and_then(Value::as_str) {
        Some("peer_mail") => SteeringOrigin::PeerMail,
        _ => SteeringOrigin::User,
    };
    let blocks = update
        .get("content")
        .and_then(Value::as_array)
        .map(|arr| decode_acp_content_array(arr))
        .unwrap_or_default();
    let mut message = Message::user_blocks(blocks);
    if let Some(display) = update
        .get("display")
        .and_then(|value| serde_json::from_value::<MessageDisplay>(value.clone()).ok())
    {
        message = message.with_display(display);
    }
    TranslatedSessionUpdate::Agent {
        session_id: session_id.to_owned(),
        event: AgentEvent::SteeringInjected {
            message,
            mode,
            origin,
        },
    }
}

fn translate_steering_queue_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let Some(entries) = update.get("pending").and_then(Value::as_array) else {
        return TranslatedSessionUpdate::Ignored;
    };
    let pending = entries
        .iter()
        .filter_map(|item| {
            let content = item.get("content").and_then(Value::as_array)?;
            let blocks = decode_acp_content_array(content);
            let message = SteeringMessage::blocks(blocks);
            (!message.is_empty()).then_some(message)
        })
        .collect();
    TranslatedSessionUpdate::SteeringQueueUpdated {
        session_id: session_id.to_owned(),
        pending,
    }
}

fn translate_compaction_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let status = update
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let event = match status {
        "in_progress" => AgentEvent::Compacting {
            attempt: update
                .get("attempt")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
            max_attempts: update
                .get("maxAttempts")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
        },
        "completed" => {
            let trigger = match update.get("trigger").and_then(Value::as_str) {
                Some("manual") => CompactionTrigger::Manual,
                _ => CompactionTrigger::Auto,
            };
            AgentEvent::Compacted {
                before_messages: update
                    .get("beforeMessages")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                after_messages: update
                    .get("afterMessages")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                summary_chars: update
                    .get("summaryChars")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                trigger,
                messages: Vec::new(),
            }
        }
        "failed" => AgentEvent::CompactionFailed {
            error: update
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("compaction failed")
                .to_owned(),
            attempts: update
                .get("attempts")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
        },
        _ => return TranslatedSessionUpdate::Ignored,
    };
    TranslatedSessionUpdate::Agent {
        session_id: session_id.to_owned(),
        event,
    }
}

fn translate_config_option_update(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let Some(options) = update.get("configOptions").and_then(Value::as_array) else {
        return TranslatedSessionUpdate::Ignored;
    };
    TranslatedSessionUpdate::ConfigOptionsUpdated {
        session_id: session_id.to_owned(),
        update: parse_config_options(options),
    }
}

fn translate_team_update(update: &Value) -> Option<TeamEvent> {
    let event_kind = update.get("event").and_then(Value::as_str)?;
    let name = update.get("name").and_then(Value::as_str)?.to_owned();
    match event_kind {
        "spawned" => {
            let description = update
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let profile = update
                .get("profile")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let model = update
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let reasoning_effort = update
                .get("reasoningEffort")
                .and_then(|val| serde_json::from_value(val.clone()).ok());
            let context_window = update.get("contextWindow").and_then(Value::as_u64);
            let lifecycle = match update.get("lifecycle").and_then(Value::as_str) {
                Some("persistent") => SpawnLifecycle::Persistent,
                _ => SpawnLifecycle::OneShot,
            };
            let state = parse_teammate_state(
                update
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("running"),
                update.get("error").and_then(Value::as_str),
            );
            let turns = update
                .get("turns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let session_id = update
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(TeamEvent::Spawned(TeammateSnapshot {
                name,
                description,
                profile,
                model,
                reasoning_effort,
                context_window,
                usage: Usage::default(),
                lifecycle,
                state,
                turns,
                session_id,
            }))
        }

        "state_changed" => {
            let model = update
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let state = parse_teammate_state(
                update
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("running"),
                update.get("error").and_then(Value::as_str),
            );
            let turns = update
                .get("turns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let session_id = update
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(TeamEvent::StateChanged {
                name,
                model,
                state,
                turns,
                session_id,
            })
        }

        "agent_event" => translate_team_agent_event(name, update),

        _ => None,
    }
}

fn translate_team_agent_event(name: String, update: &Value) -> Option<TeamEvent> {
    let kind = update.get("kind").and_then(Value::as_str)?;
    let agent_event = match kind {
        "text_delta" => {
            AgentEvent::TextDelta(update.get("text").and_then(Value::as_str)?.to_owned())
        }
        "thinking_delta" => {
            AgentEvent::ThinkingDelta(update.get("text").and_then(Value::as_str)?.to_owned())
        }
        "tool_call_start" => AgentEvent::ToolCallStart {
            id: update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: update
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            arguments: json!({}),
            summary: update
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "tool_result" => AgentEvent::ToolResult {
            call_id: update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: update
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            content: String::new(),
            is_error: update
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            display: None,
        },
        "error" => AgentEvent::Error(
            update
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("subagent error")
                .to_owned(),
        ),
        "prompt_rejected" => AgentEvent::PromptRejected {
            reason: update
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("prompt rejected")
                .to_owned(),
        },
        _ => return None,
    };
    Some(TeamEvent::AgentEvent {
        name,
        event: agent_event,
    })
}

fn parse_teammate_state(state: &str, error: Option<&str>) -> TeammateState {
    match state {
        "waiting" => TeammateState::Waiting,
        "completed" => TeammateState::Completed,
        "cancelled" => TeammateState::Cancelled,
        "failed" => TeammateState::Failed(error.unwrap_or("failed").to_owned()),
        _ => TeammateState::Running,
    }
}
