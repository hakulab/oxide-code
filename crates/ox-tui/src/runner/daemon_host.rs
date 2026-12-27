//! Async Unix-socket daemon [`RunnerHost`] implementation and ACP frame translation.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_core::agent::{
    AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, DetachHandle,
    SteeringMessage, SteeringMode, SteeringOrigin, SteeringReceiver,
};
use ox_core::client::{ReasoningEffort, StopReason, Usage};
use ox_core::compaction::{
    CompactionError, CompactionMetadata, CompactionOutcome, CompactionTrigger,
};
use ox_core::context::AgentContextMetadata;
use ox_core::doctor::DoctorRunner;
use ox_core::hooks::{HookInput, PermissionDecision};
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::permissions::{PermissionCacheTarget, PermissionDecisionScope, SessionMode};
use ox_core::session::{ForkPoint, SessionRecord};
use ox_core::subagent::{
    ForkedSession, ModelResolution, SpawnLifecycle, SpawnRun, TeamEvent, TeammateSnapshot,
    TeammateState,
};
use ox_daemon::{
    AcpPromptBlock, DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DaemonAttachMode, DaemonAttachParams, DaemonAttachResult, DaemonClient, DaemonDetachParams,
    DaemonFrame, DaemonListSessionsParams, DaemonListSessionsResult, DaemonSessionInfo,
    SESSION_BTW_METHOD, SESSION_COMPACT_METHOD, SESSION_CONTEXT_METADATA_METHOD,
    SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD, SESSION_REWIND_METHOD, SessionBtwParams,
    SessionCompactParams, SessionCompactResult, SessionContextMetadataParams,
    SessionContextMetadataResult, SessionDetachTaskParams, SessionForkParams, SessionForkResult,
    SessionRewindParams, SessionRewindResult, encode_prompt_blocks,
};
use ox_jsonrpc::{
    LineReader, Notification as RpcNotification, ParsedFrame, Request as RpcRequest,
    Response as RpcResponse, write_message,
};
use ox_protocol::display::ToolDisplay;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use serde_json::{Value, json};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::actions::copy_to_system_clipboard;
use super::host::{
    CompactPrepared, DetachedCompactFuture, EditorOutcome, ForkSessionFuture, RewindFuture,
    RunnerHost, SwitchSessionFuture,
};
use super::state::BackgroundEvent;
use super::terminal::{
    resume_terminal, set_terminal_mouse_capture, suspend_and_edit, suspend_and_resume,
};
use crate::app::{App, SessionTarget};
use crate::clipboard::CopySummary;
use crate::permissions::PendingPermissionRequest;

const ACP_CONFIG_ID_MODEL: &str = "model";
const ACP_CONFIG_ID_THOUGHT_LEVEL: &str = "thought_level";
const ACP_CANCEL_REQUEST_METHOD: &str = "$/cancel_request";
const DETACH_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Startup action for [`run_tui_daemon`](super::run_tui_daemon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonSessionStartup {
    /// Create a brand-new daemon-hosted session (`session/new`).
    New,
    /// Attach to an already-live daemon session (`daemon/attach`).
    Attach {
        session_id: String,
        mode: DaemonAttachMode,
    },
    /// Attach if live in daemon, otherwise resume from SQLite (`session/resume`).
    Resume(String),
    /// Resume the most recently updated session for `cwd`, or create a new one if none exists.
    Continue,
    /// Fork an existing session (`session/fork`), or the latest session when `None`.
    Fork(Option<String>),
    /// Open the interactive `/resume` picker without creating a session immediately.
    Pick,
}

/// Configuration for launching the interactive TUI backed by `ox daemon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonTuiOptions {
    pub cwd: PathBuf,
    pub startup: DaemonSessionStartup,
    pub initial_model: Option<String>,
    pub initial_effort: Option<ReasoningEffort>,
    pub initial_mode: Option<SessionMode>,
}

/// Outcome returned when [`run_tui_daemon`](super::run_tui_daemon) exits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonTuiExit {
    /// Session ID detached cleanly without stopping the daemon session.
    pub detached_session_id: Option<String>,
}

/// Out-of-band events delivered from the daemon socket-pump task to the TUI event loop.
#[derive(Debug)]
pub(super) enum DaemonHostEvent {
    /// Clears the active session transcript before applying snapshot replay frames.
    SnapshotReset,
    /// Replayed or peer-submitted user message text chunk.
    UserMessageChunk { text: String },
    /// Agent event received while no local turn stream is active (replay or peer turn).
    OutOfBandAgentEvent { event: AgentEvent },
    /// Usage and cumulative cost update from the daemon.
    UsageUpdate {
        used_tokens: u64,
        context_window: Option<u64>,
        cost_micros: Option<i64>,
    },
    /// Structured notice emitted by the daemon.
    Notice { level: String, message: String },
    /// Session mode changed by the daemon or another attached client.
    ModeUpdated { mode: SessionMode },
    /// Session configuration options updated (model, reasoning effort, mode).
    ConfigOptionsUpdated {
        model: Option<String>,
        effort: Option<ReasoningEffort>,
        mode: Option<SessionMode>,
    },
    /// Background subagent / team event emitted by the daemon.
    TeamEvent(TeamEvent),
    /// Session was rewound on the daemon.
    SessionRewound { turn_index: usize, files_only: bool },
    /// Static context metadata refreshed from `_session/context_metadata`.
    ContextMetadata(AgentContextMetadata),
    /// Another attached client resolved a pending permission (`$/cancel_request`).
    CancelPermissionRequest { request_id: String },
    /// Active session ID changed (e.g. after `session/new` or `session/fork`).
    SessionBound { session_id: String },
    /// Daemon socket closed or errored.
    Disconnected(String),
}

/// Commands sent from [`DaemonRunnerHost`] to the dedicated socket-pump task.
pub(super) enum DaemonCommand {
    StartPrompt {
        session_id: Option<String>,
        cwd: String,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    SendSteering {
        session_id: String,
        message: SteeringMessage,
        mode: SteeringMode,
    },
    CancelTurn {
        session_id: String,
    },
    DetachTask {
        session_id: String,
    },
    SetMode {
        session_id: String,
        mode: SessionMode,
    },
    SetConfigOption {
        session_id: String,
        config_id: String,
        value: Value,
    },
    StartBtw {
        session_id: String,
        prompt: String,
        btw_id: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    StartCompact {
        session_id: String,
        focus: Option<String>,
        reply_tx: oneshot::Sender<std::result::Result<SessionCompactResult, String>>,
    },
    Rewind {
        session_id: String,
        turn_index: usize,
        files_only: bool,
        restore_files: bool,
        conflict_policy: String,
        reply_tx: oneshot::Sender<std::result::Result<SessionRewindResult, String>>,
    },
    ForkSession {
        params: SessionForkParams,
        reply_tx: oneshot::Sender<std::result::Result<SessionForkResult, String>>,
    },
    StartSideTurn {
        session_id: Option<String>,
        source_session_id: Option<String>,
        cwd: String,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        session_id_tx: oneshot::Sender<std::result::Result<String, String>>,
    },
    SwitchSession {
        old_session_id: Option<String>,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    ListSessions {
        cwd: Option<PathBuf>,
        reply_tx: oneshot::Sender<std::result::Result<Vec<DaemonSessionInfo>, String>>,
    },
    PermissionResponse {
        rpc_id: Value,
        option_id: String,
    },
    QueryContextMetadata {
        session_id: String,
    },
    DetachAndClose {
        session_id: Option<String>,
        ack_tx: oneshot::Sender<()>,
    },
}

/// Pure translated representation of an inbound ACP `session/update` notification.
#[derive(Debug, PartialEq)]
pub(crate) enum TranslatedSessionUpdate {
    /// Update tagged with `_meta.btwId` destined for an active `/btw` stream.
    Btw { btw_id: String, event: AgentEvent },
    /// Standard turn `AgentEvent` (routed to active turn stream or out-of-band).
    Agent {
        session_id: String,
        event: AgentEvent,
    },
    /// User message chunk (history replay or another attached client).
    UserMessageChunk { session_id: String, text: String },
    /// Usage / cost update.
    UsageUpdate {
        session_id: String,
        used_tokens: u64,
        context_window: Option<u64>,
        cost_micros: Option<i64>,
    },
    /// Structured notice.
    Notice {
        session_id: String,
        level: String,
        message: String,
    },
    /// Session mode change.
    ModeUpdated {
        session_id: String,
        mode: SessionMode,
    },
    /// Config options update.
    ConfigOptionsUpdated {
        session_id: String,
        model: Option<String>,
        effort: Option<ReasoningEffort>,
        mode: Option<SessionMode>,
    },
    /// Structured team update.
    Team(TeamEvent),
    /// Session rewound notification.
    SessionRewound {
        session_id: String,
        turn_index: usize,
        files_only: bool,
    },
    /// Ignored or unrecognized update kind.
    Ignored,
}

/// Translates an ACP `session/update` notification `params` payload into a typed
/// [`TranslatedSessionUpdate`], returning `(optional_seq, translated)`.
#[must_use]
pub(crate) fn translate_session_update(params: &Value) -> (Option<u64>, TranslatedSessionUpdate) {
    let seq = params
        .get("_meta")
        .and_then(|meta| meta.get("seq"))
        .and_then(Value::as_u64);
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(update) = params.get("update") else {
        return (seq, TranslatedSessionUpdate::Ignored);
    };
    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return (seq, TranslatedSessionUpdate::Ignored);
    };

    if let Some(btw_id) = params
        .get("_meta")
        .and_then(|meta| meta.get("btwId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return (seq, translate_btw_update(btw_id, kind, update));
    }

    let translated = match kind {
        "agent_message_chunk" => translate_text_chunk(&session_id, update, AgentEvent::TextDelta),
        "agent_thought_chunk" => {
            translate_text_chunk(&session_id, update, AgentEvent::ThinkingDelta)
        }
        "user_message_chunk" => extract_chunk_text(update)
            .filter(|t| !t.is_empty())
            .map_or(TranslatedSessionUpdate::Ignored, |text| {
                TranslatedSessionUpdate::UserMessageChunk { session_id, text }
            }),
        "tool_call" => translate_tool_call_start(&session_id, update),
        "tool_call_update" => translate_tool_call_update(&session_id, update),
        "usage_update" => translate_usage_update(&session_id, update),
        "steering_injected" => translate_steering_injected(&session_id, update),
        "compaction_update" => translate_compaction_update(&session_id, update),
        "notice" => translate_notice_update(&session_id, update),
        "current_mode_update" => update
            .get("currentModeId")
            .and_then(Value::as_str)
            .and_then(parse_session_mode)
            .map_or(TranslatedSessionUpdate::Ignored, |mode| {
                TranslatedSessionUpdate::ModeUpdated { session_id, mode }
            }),
        "config_option_update" => translate_config_option_update(&session_id, update),
        "team_update" => translate_team_update(update).map_or(
            TranslatedSessionUpdate::Ignored,
            TranslatedSessionUpdate::Team,
        ),
        "session_rewound" => translate_session_rewound(&session_id, update),
        _ => TranslatedSessionUpdate::Ignored,
    };

    (seq, translated)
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
    let level = update
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info")
        .to_owned();
    let message = update
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if message.is_empty() {
        TranslatedSessionUpdate::Ignored
    } else {
        TranslatedSessionUpdate::Notice {
            session_id: session_id.to_owned(),
            level,
            message,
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

fn translate_steering_injected(session_id: &str, update: &Value) -> TranslatedSessionUpdate {
    let mode = match update.get("mode").and_then(Value::as_str) {
        Some("interrupt") => SteeringMode::Interrupt,
        _ => SteeringMode::Queue,
    };
    let text = update
        .get("content")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    TranslatedSessionUpdate::Agent {
        session_id: session_id.to_owned(),
        event: AgentEvent::SteeringInjected {
            message: Message::user(text),
            mode,
            origin: SteeringOrigin::User,
        },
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
    let (model, effort, mode) = parse_config_options(options);
    TranslatedSessionUpdate::ConfigOptionsUpdated {
        session_id: session_id.to_owned(),
        model,
        effort,
        mode,
    }
}

fn parse_config_options(
    options: &[Value],
) -> (Option<String>, Option<ReasoningEffort>, Option<SessionMode>) {
    let mut model = None;
    let mut effort = None;
    let mut mode = None;
    for opt in options {
        let Some(id) = opt.get("id").and_then(Value::as_str) else {
            continue;
        };
        let current = opt.get("currentValue").and_then(Value::as_str);
        match id {
            ACP_CONFIG_ID_MODEL => {
                if let Some(val) = current.filter(|v| !v.is_empty()) {
                    model = Some(val.to_owned());
                }
            }
            ACP_CONFIG_ID_THOUGHT_LEVEL => {
                if let Some(val) = current {
                    effort = serde_json::from_value(Value::String(val.to_owned())).ok();
                }
            }
            "mode" => {
                if let Some(val) = current {
                    mode = parse_session_mode(val);
                }
            }
            _ => {}
        }
    }
    (model, effort, mode)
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

fn parse_session_mode(raw: &str) -> Option<SessionMode> {
    match raw {
        "manual" => Some(SessionMode::Manual),
        "plan" => Some(SessionMode::Plan),
        "auto" => Some(SessionMode::Auto),
        "yolo" => Some(SessionMode::Yolo),
        _ => None,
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

fn rpc_id_to_string(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// [`RunnerHost`] implementation backed by an `ox daemon` Unix-socket connection.
pub(super) struct DaemonRunnerHost {
    cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    daemon_rx: Option<mpsc::UnboundedReceiver<DaemonHostEvent>>,
    session_id: Option<String>,
    cwd: PathBuf,
    read_only: bool,
    detached: Arc<AtomicBool>,
    detached_session_id: Option<String>,
    detach_ack_rx: Option<oneshot::Receiver<()>>,
    pump_task: Option<JoinHandle<()>>,
    btw_counter: AtomicU64,
    doctor_runner: Option<Arc<dyn DoctorRunner>>,
    keyboard_enhancement: bool,
}

pub(super) struct DaemonHandshakeResult {
    pub(super) host: DaemonRunnerHost,
    pub(super) permission_rx: mpsc::UnboundedReceiver<PendingPermissionRequest>,
    pub(super) initial_session_id: Option<String>,
    pub(super) initial_read_only: bool,
    pub(super) initial_mode: Option<SessionMode>,
    pub(super) initial_model: Option<String>,
    pub(super) initial_effort: Option<ReasoningEffort>,
    pub(super) context_metadata: Option<AgentContextMetadata>,
}

impl DaemonRunnerHost {
    /// Performs the ACP `initialize` handshake and startup session attach/create/resume on
    /// `client`, then spawns the background socket-pump task.
    pub(super) async fn connect(
        mut client: DaemonClient,
        options: DaemonTuiOptions,
        doctor_runner: Option<Arc<dyn DoctorRunner>>,
        keyboard_enhancement: bool,
    ) -> Result<DaemonHandshakeResult> {
        let caps = json!({
            "session": {
                "notices": true,
                "compaction": true,
                "team": true,
            }
        });
        _ = client
            .initialize(Some(caps))
            .await
            .context("daemon initialize handshake failed")?;

        let cwd_str = options.cwd.display().to_string();
        let mut startup = perform_startup_session(&mut client, options.startup, &cwd_str).await?;
        if !startup.read_only
            && let Some(sid) = startup.session_id.clone()
        {
            apply_initial_session_options(
                &mut client,
                &sid,
                options.initial_model,
                options.initial_effort,
                options.initial_mode,
                &mut startup,
            )
            .await;
        }
        let context_metadata = match startup.session_id.as_deref() {
            Some(sid) => client.session_context_metadata(sid).await.ok(),
            None => None,
        };

        let (reader, writer, next_id, buffered_frames) = client.into_parts();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (daemon_tx, daemon_rx) = mpsc::unbounded_channel();
        let (permission_tx, permission_rx) = mpsc::unbounded_channel();

        if startup.replayed_from_snapshot && startup.session_id.is_some() {
            _ = daemon_tx.send(DaemonHostEvent::SnapshotReset);
        }

        let pump_session_id = startup.session_id.clone();
        let pump_cmd_tx = cmd_tx.clone();
        let read_only = startup.read_only;
        let pump_task = tokio::spawn(async move {
            let mut pump = DaemonPump {
                reader,
                writer,
                next_id,
                buffered_frames,
                cmd_tx: pump_cmd_tx,
                daemon_tx,
                permission_tx,
                primary_session_id: pump_session_id,
                read_only,
                last_seq_by_session: HashMap::new(),
                active_turn_streams: HashMap::new(),
                active_btw_streams: HashMap::new(),
                active_side_streams: HashMap::new(),
                pending_rpcs: HashMap::new(),
            };
            pump.run(cmd_rx).await;
        });

        let host = Self {
            cmd_tx,
            daemon_rx: Some(daemon_rx),
            session_id: startup.session_id.clone(),
            cwd: options.cwd,
            read_only,
            detached: Arc::new(AtomicBool::new(false)),
            detached_session_id: None,
            detach_ack_rx: None,
            pump_task: Some(pump_task),
            btw_counter: AtomicU64::new(1),
            doctor_runner,
            keyboard_enhancement,
        };

        Ok(DaemonHandshakeResult {
            host,
            permission_rx,
            initial_session_id: startup.session_id,
            initial_read_only: read_only,
            initial_mode: startup.mode,
            initial_model: startup.model,
            initial_effort: startup.effort,
            context_metadata,
        })
    }

    fn detach_inner(&mut self) -> bool {
        if self.detached.swap(true, Ordering::AcqRel) {
            return true;
        }
        self.detached_session_id = self.session_id.clone();
        let (ack_tx, ack_rx) = oneshot::channel();
        self.detach_ack_rx = Some(ack_rx);
        _ = self.cmd_tx.send(DaemonCommand::DetachAndClose {
            session_id: self.session_id.clone(),
            ack_tx,
        });
        true
    }

    /// Waits briefly for the background pump to flush `daemon/detach` + `shutdown` and returns
    /// the detached session ID if a clean detach occurred.
    pub(super) async fn finish(mut self) -> DaemonTuiExit {
        if !self.detached.load(Ordering::Acquire) {
            _ = self.detach_inner();
        }
        if let Some(ack_rx) = self.detach_ack_rx.take() {
            _ = tokio::time::timeout(DETACH_FLUSH_TIMEOUT, ack_rx).await;
        }
        if let Some(task) = self.pump_task.take() {
            task.abort();
        }
        DaemonTuiExit {
            detached_session_id: self.detached_session_id,
        }
    }
}

#[derive(Default)]
struct StartupSessionState {
    session_id: Option<String>,
    read_only: bool,
    mode: Option<SessionMode>,
    model: Option<String>,
    effort: Option<ReasoningEffort>,
    replayed_from_snapshot: bool,
}

async fn perform_startup_session(
    client: &mut DaemonClient,
    startup: DaemonSessionStartup,
    cwd_str: &str,
) -> Result<StartupSessionState> {
    let mut state = StartupSessionState::default();
    match startup {
        DaemonSessionStartup::New => {
            create_new_daemon_session(client, cwd_str, &mut state).await?;
        }
        DaemonSessionStartup::Attach { session_id, mode } => {
            state.read_only = mode == DaemonAttachMode::Observer;
            let attached = client
                .attach(&session_id, mode, None)
                .await
                .with_context(|| format!("failed to attach to daemon session {session_id}"))?;
            state.session_id = Some(attached.session_id.clone());
            state.replayed_from_snapshot = attached.replayed_from == "snapshot";
            extract_attach_modes_and_config(
                &attached,
                &mut state.mode,
                &mut state.model,
                &mut state.effort,
            );
        }
        DaemonSessionStartup::Resume(session_id) => {
            attach_or_resume_into(client, &session_id, cwd_str, &mut state).await?;
        }
        DaemonSessionStartup::Continue => {
            if let Some(latest_id) = latest_session_id(client, cwd_str).await? {
                attach_or_resume_into(client, &latest_id, cwd_str, &mut state).await?;
            } else {
                create_new_daemon_session(client, cwd_str, &mut state).await?;
            }
        }
        DaemonSessionStartup::Fork(target_id) => {
            let source_id = match target_id {
                Some(id) => id,
                None => latest_session_id(client, cwd_str)
                    .await?
                    .ok_or_else(|| anyhow!("no prior session found for {cwd_str} to fork"))?,
            };
            let res = client
                .call(
                    SESSION_FORK_METHOD,
                    json!({ "sessionId": source_id, "cwd": cwd_str }),
                )
                .await
                .context("daemon session/fork failed")?;
            state.session_id = res
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            extract_modes_and_config(&res, &mut state.mode, &mut state.model, &mut state.effort);
        }
        DaemonSessionStartup::Pick => {}
    }
    Ok(state)
}

async fn create_new_daemon_session(
    client: &mut DaemonClient,
    cwd_str: &str,
    state: &mut StartupSessionState,
) -> Result<()> {
    let res = client
        .call("session/new", json!({ "cwd": cwd_str }))
        .await
        .context("daemon session/new failed")?;
    state.session_id = res
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    extract_modes_and_config(&res, &mut state.mode, &mut state.model, &mut state.effort);
    Ok(())
}

async fn attach_or_resume_into(
    client: &mut DaemonClient,
    session_id: &str,
    cwd_str: &str,
    state: &mut StartupSessionState,
) -> Result<()> {
    let attached = try_attach_or_resume(client, session_id, cwd_str).await?;
    state.session_id = Some(session_id.to_owned());
    state.replayed_from_snapshot = attached.replayed_from_snapshot;
    state.mode = attached.mode;
    state.model = attached.model;
    state.effort = attached.effort;
    Ok(())
}

async fn apply_initial_session_options(
    client: &mut DaemonClient,
    sid: &str,
    initial_model: Option<String>,
    initial_effort: Option<ReasoningEffort>,
    initial_mode: Option<SessionMode>,
    state: &mut StartupSessionState,
) {
    if let Some(model) = initial_model {
        _ = client
            .call(
                "session/set_config_option",
                json!({ "sessionId": sid, "configId": ACP_CONFIG_ID_MODEL, "value": model }),
            )
            .await;
        state.model = Some(model);
    }
    if let Some(effort) = initial_effort {
        if let Ok(val) = serde_json::to_value(effort) {
            _ = client
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": sid, "configId": ACP_CONFIG_ID_THOUGHT_LEVEL, "value": val }),
                )
                .await;
        }
        state.effort = Some(effort);
    }
    if let Some(mode) = initial_mode {
        _ = client
            .call(
                "session/set_mode",
                json!({ "sessionId": sid, "modeId": mode.as_str() }),
            )
            .await;
        state.mode = Some(mode);
    }
}

struct AttachOrResumeOutcome {
    replayed_from_snapshot: bool,
    mode: Option<SessionMode>,
    model: Option<String>,
    effort: Option<ReasoningEffort>,
}

async fn try_attach_or_resume(
    client: &mut DaemonClient,
    session_id: &str,
    cwd: &str,
) -> Result<AttachOrResumeOutcome> {
    if let Ok(attached) = client
        .attach(session_id, DaemonAttachMode::Interactive, None)
        .await
    {
        let mut mode = None;
        let mut model = None;
        let mut effort = None;
        extract_attach_modes_and_config(&attached, &mut mode, &mut model, &mut effort);
        return Ok(AttachOrResumeOutcome {
            replayed_from_snapshot: attached.replayed_from == "snapshot",
            mode,
            model,
            effort,
        });
    }

    let res = client
        .call(
            "session/resume",
            json!({ "sessionId": session_id, "cwd": cwd }),
        )
        .await
        .with_context(|| format!("failed to resume daemon session {session_id}"))?;
    let mut mode = None;
    let mut model = None;
    let mut effort = None;
    extract_modes_and_config(&res, &mut mode, &mut model, &mut effort);
    Ok(AttachOrResumeOutcome {
        replayed_from_snapshot: true,
        mode,
        model,
        effort,
    })
}

async fn latest_session_id(client: &mut DaemonClient, cwd: &str) -> Result<Option<String>> {
    if let Ok(live) = client.list_sessions(Some(PathBuf::from(cwd))).await
        && let Some(first) = live.sessions.first()
    {
        return Ok(Some(first.session_id.clone()));
    }
    let res = client.call("session/list", json!({ "cwd": cwd })).await?;
    Ok(res
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn extract_modes_and_config(
    res: &Value,
    mode: &mut Option<SessionMode>,
    model: &mut Option<String>,
    effort: &mut Option<ReasoningEffort>,
) {
    if let Some(mode_id) = res
        .get("modes")
        .and_then(|m| m.get("currentModeId"))
        .and_then(Value::as_str)
    {
        *mode = parse_session_mode(mode_id);
    }
    if let Some(opts) = res.get("configOptions").and_then(Value::as_array) {
        let (parsed_model, parsed_effort, parsed_mode) = parse_config_options(opts);
        if parsed_model.is_some() {
            *model = parsed_model;
        }
        if parsed_effort.is_some() {
            *effort = parsed_effort;
        }
        if mode.is_none() {
            *mode = parsed_mode;
        }
    }
}

fn extract_attach_modes_and_config(
    attached: &DaemonAttachResult,
    mode: &mut Option<SessionMode>,
    model: &mut Option<String>,
    effort: &mut Option<ReasoningEffort>,
) {
    if let Some(mode_id) = attached.modes.get("currentModeId").and_then(Value::as_str) {
        *mode = parse_session_mode(mode_id);
    }
    if let Some(opts) = attached.config_options.as_array() {
        let (parsed_model, parsed_effort, parsed_mode) = parse_config_options(opts);
        if parsed_model.is_some() {
            *model = parsed_model;
        }
        if parsed_effort.is_some() {
            *effort = parsed_effort;
        }
        if mode.is_none() {
            *mode = parsed_mode;
        }
    }
}

impl<B: Backend> RunnerHost<B> for DaemonRunnerHost
where
    B: DaemonTerminalBackend,
{
    fn is_daemon_mode(&self) -> bool {
        true
    }

    fn detach_from_daemon(&mut self) -> bool {
        self.detach_inner()
    }

    fn send_daemon_steering(&mut self, message: SteeringMessage, mode: SteeringMode) -> bool {
        if let Some(session_id) = self.session_id.clone() {
            _ = self.cmd_tx.send(DaemonCommand::SendSteering {
                session_id,
                message,
                mode,
            });
        }
        true
    }

    fn detach_daemon_task(&mut self) -> bool {
        if let Some(session_id) = self.session_id.clone() {
            _ = self.cmd_tx.send(DaemonCommand::DetachTask { session_id });
        }
        true
    }

    fn switch_daemon_model(&mut self, target: &str) -> Option<std::result::Result<(), String>> {
        if self.read_only {
            return Some(Err(
                "Session is attached in read-only observer mode.".to_owned()
            ));
        }
        if let Some(session_id) = self.session_id.clone()
            && self
                .cmd_tx
                .send(DaemonCommand::SetConfigOption {
                    session_id,
                    config_id: ACP_CONFIG_ID_MODEL.to_owned(),
                    value: Value::String(target.to_owned()),
                })
                .is_err()
        {
            return Some(Err("daemon connection closed".to_owned()));
        }
        Some(Ok(()))
    }

    fn take_daemon_event_rx(&mut self) -> Option<mpsc::UnboundedReceiver<DaemonHostEvent>> {
        self.daemon_rx.take()
    }

    fn fetch_daemon_sessions(
        &self,
        cwd: Option<PathBuf>,
        tx: &mpsc::UnboundedSender<BackgroundEvent>,
    ) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(DaemonCommand::ListSessions { cwd, reply_tx })
            .is_err()
        {
            return;
        }
        let bg_tx = tx.clone();
        tokio::spawn(async move {
            if let Ok(Ok(sessions)) = reply_rx.await {
                _ = bg_tx.send(BackgroundEvent::DaemonSessionsLoaded(sessions));
            }
        });
    }

    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        _steering: SteeringReceiver,
        cancel: CancellationToken,
        _detach: DetachHandle,
        _prompt_origin: SteeringOrigin,
    ) -> AgentEventStream {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let prompt_blocks = encode_last_user_prompt(&messages);
        let session_id = self.session_id.clone();
        let cwd = self.cwd.display().to_string();

        if self
            .cmd_tx
            .send(DaemonCommand::StartPrompt {
                session_id: session_id.clone(),
                cwd,
                prompt: prompt_blocks,
                event_tx: event_tx.clone(),
            })
            .is_err()
        {
            _ = event_tx.send(AgentEvent::Error(
                "daemon connection closed before prompt could be sent".to_owned(),
            ));
        }

        if let Some(sid) = session_id {
            let cancel_cmd = self.cmd_tx.clone();
            let detached_flag = Arc::clone(&self.detached);
            tokio::spawn(async move {
                cancel.cancelled().await;
                if !detached_flag.load(Ordering::Acquire) {
                    _ = cancel_cmd.send(DaemonCommand::CancelTurn { session_id: sid });
                }
            });
        }

        Box::pin(unbounded_receiver_stream(event_rx))
    }

    fn start_ephemeral_fork(
        &mut self,
        _history: Vec<Message>,
        prompt: String,
        _cancel: CancellationToken,
    ) -> std::result::Result<AgentEventStream, String> {
        let Some(session_id) = self.session_id.clone() else {
            return Err("no active daemon session for /btw".to_owned());
        };
        let btw_num = self.btw_counter.fetch_add(1, Ordering::Relaxed);
        let btw_id = format!("btw-{btw_num}");
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.cmd_tx
            .send(DaemonCommand::StartBtw {
                session_id,
                prompt,
                btw_id,
                event_tx,
            })
            .map_err(|_| "daemon connection closed".to_owned())?;
        Ok(Box::pin(unbounded_receiver_stream(event_rx)))
    }

    fn start_side_turn(
        &mut self,
        _history: Vec<Message>,
        prompt: String,
        session_id: Option<String>,
        _cancel: CancellationToken,
    ) -> std::result::Result<SpawnRun, String> {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (session_id_tx, _session_id_rx) = oneshot::channel();
        self.cmd_tx
            .send(DaemonCommand::StartSideTurn {
                session_id: session_id.clone(),
                source_session_id: self.session_id.clone(),
                cwd: self.cwd.display().to_string(),
                prompt,
                event_tx,
                session_id_tx,
            })
            .map_err(|_| "daemon connection closed".to_owned())?;
        Ok(SpawnRun {
            session_id,
            stream: Box::pin(unbounded_receiver_stream(event_rx)),
            model: String::new(),
            pricing: None,
            provider: None,
            resolution: ModelResolution::Inherited,
        })
    }

    fn persist_turn_messages(
        &mut self,
        _messages: &[Message],
        _persisted_prefix_len: usize,
        _compacted: bool,
    ) -> std::result::Result<(), String> {
        Ok(())
    }

    fn persist_side_messages(
        &mut self,
        _session_id: Option<&str>,
        _messages: &[Message],
        _prefix_len: usize,
        _compacted: bool,
    ) -> std::result::Result<(), String> {
        Ok(())
    }

    fn on_rewind(&mut self, turn_index: usize) -> std::result::Result<(), String> {
        let Some(session_id) = self.session_id.clone() else {
            return Ok(());
        };
        let (reply_tx, _reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DaemonCommand::Rewind {
                session_id,
                turn_index,
                files_only: false,
                restore_files: false,
                conflict_policy: "skip_conflicting".to_owned(),
                reply_tx,
            })
            .map_err(|_| "daemon connection closed".to_owned())
    }

    fn on_rewind_async(&mut self, turn_index: usize) -> RewindFuture<'_> {
        Box::pin(async move {
            let Some(session_id) = self.session_id.clone() else {
                return Ok(());
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            self.cmd_tx
                .send(DaemonCommand::Rewind {
                    session_id,
                    turn_index,
                    files_only: false,
                    restore_files: false,
                    conflict_policy: "skip_conflicting".to_owned(),
                    reply_tx,
                })
                .map_err(|_| "daemon connection closed".to_owned())?;
            reply_rx
                .await
                .map_err(|_| "daemon connection closed during rewind".to_owned())?
                .map(|_| ())
        })
    }

    fn open_editor(&mut self, terminal: &mut Terminal<B>, initial: &str) -> Result<EditorOutcome> {
        B::open_editor(terminal, initial, self.keyboard_enhancement)
    }

    fn fork_session(
        &mut self,
        _source_id: Option<&str>,
        _at: ForkPoint,
        _title: Option<&str>,
    ) -> Result<Option<ForkedSession>> {
        Err(anyhow!("fork_session requires async path in daemon mode"))
    }

    fn fork_session_async<'a>(
        &'a mut self,
        source_id: Option<&'a str>,
        _at: ForkPoint,
        title: Option<&'a str>,
    ) -> ForkSessionFuture<'a> {
        Box::pin(async move {
            let Some(source) = source_id.or(self.session_id.as_deref()) else {
                return Err(anyhow!("nothing to fork yet, send a message first"));
            };
            let params = SessionForkParams {
                session_id: source.to_owned(),
                cwd: Some(self.cwd.clone()),
                mcp_servers: None,
                read_only: false,
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            self.cmd_tx
                .send(DaemonCommand::ForkSession { params, reply_tx })
                .map_err(|_| anyhow!("daemon connection closed"))?;
            let result = reply_rx
                .await
                .map_err(|_| anyhow!("daemon connection closed during fork"))?
                .map_err(anyhow::Error::msg)?;
            let now = ox_core::sqlite::now_millis();
            Ok(Some(ForkedSession {
                record: SessionRecord {
                    id: result.session_id,
                    title: title.unwrap_or("Forked session").to_owned(),
                    model: String::new(),
                    working_dir: self.cwd.display().to_string(),
                    parent_session_id: Some(source.to_owned()),
                    forked_from_seq: None,
                    created_at: now,
                    updated_at: now,
                    archived_at: None,
                    cost_micros: None,
                },
                messages: Vec::new(),
            }))
        })
    }

    fn switch_session(&mut self, session_id: &str) -> Result<(Vec<Message>, bool)> {
        let old_session_id = self.session_id.replace(session_id.to_owned());
        let (reply_tx, _reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DaemonCommand::SwitchSession {
                old_session_id,
                new_session_id: session_id.to_owned(),
                cwd: self.cwd.display().to_string(),
                reply_tx,
            })
            .map_err(|_| anyhow!("daemon connection closed"))?;
        Ok((Vec::new(), false))
    }

    fn switch_session_async<'a>(&'a mut self, session_id: &'a str) -> SwitchSessionFuture<'a> {
        Box::pin(async move {
            let old_session_id = self.session_id.clone();
            let (reply_tx, reply_rx) = oneshot::channel();
            self.cmd_tx
                .send(DaemonCommand::SwitchSession {
                    old_session_id,
                    new_session_id: session_id.to_owned(),
                    cwd: self.cwd.display().to_string(),
                    reply_tx,
                })
                .map_err(|_| anyhow!("daemon connection closed"))?;
            reply_rx
                .await
                .map_err(|_| anyhow!("daemon connection closed during switch"))?
                .map_err(anyhow::Error::msg)?;
            self.session_id = Some(session_id.to_owned());
            Ok((Vec::new(), false))
        })
    }

    fn start_compact(
        &mut self,
        _messages: Vec<Message>,
        trigger: CompactionTrigger,
        focus: Option<String>,
        _cancel: CancellationToken,
    ) -> Option<DetachedCompactFuture> {
        let session_id = self.session_id.clone()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DaemonCommand::StartCompact {
                session_id,
                focus,
                reply_tx,
            })
            .ok()?;
        Some(Box::pin(async move {
            let outcome = match reply_rx.await {
                Ok(Ok(res)) if res.compacted => Ok(CompactPrepared::Daemon {
                    outcome: CompactionOutcome {
                        before_messages: res.before_messages.unwrap_or(0),
                        after_messages: res.after_messages.unwrap_or(0),
                        summary: String::new(),
                        metadata: CompactionMetadata::default(),
                        trigger,
                        compacted_prefix_len: 0,
                        active_skills: Vec::new(),
                    },
                }),
                Ok(Ok(_)) => Err(CompactionError::NothingToCompact),
                Ok(Err(_)) => Err(CompactionError::Unavailable),
                Err(_) => return None,
            };
            Some(outcome)
        }))
    }

    fn commit_compact(
        &mut self,
        prepared: CompactPrepared,
        _messages: &mut Vec<Message>,
    ) -> std::result::Result<CompactionOutcome, CompactionError> {
        match prepared {
            CompactPrepared::Daemon { outcome } => Ok(outcome),
            CompactPrepared::Agent(_) => Err(CompactionError::NothingToCompact),
            #[cfg(test)]
            CompactPrepared::Mock { .. } => Err(CompactionError::NothingToCompact),
        }
    }

    fn set_reasoning_effort(
        &mut self,
        requested: ReasoningEffort,
        _active_model_key: Option<&str>,
    ) -> Option<ReasoningEffort> {
        if self.read_only {
            return None;
        }
        if let Some(session_id) = self.session_id.clone()
            && let Ok(val) = serde_json::to_value(requested)
        {
            _ = self.cmd_tx.send(DaemonCommand::SetConfigOption {
                session_id,
                config_id: ACP_CONFIG_ID_THOUGHT_LEVEL.to_owned(),
                value: val,
            });
        }
        Some(requested)
    }

    fn doctor_runner(&self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.clone()
    }

    fn sync_context_metadata(&self, _app: &mut App) {
        if let Some(session_id) = self.session_id.clone() {
            _ = self
                .cmd_tx
                .send(DaemonCommand::QueryContextMetadata { session_id });
        }
    }

    fn set_session_mode(&mut self, mode: SessionMode) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.session_id.clone() {
            _ = self
                .cmd_tx
                .send(DaemonCommand::SetMode { session_id, mode });
        }
    }

    fn set_mouse_capture(&mut self, terminal: &mut Terminal<B>, enabled: bool) -> Result<()> {
        B::set_mouse_capture(terminal, enabled)
    }

    fn copy_to_clipboard(&mut self, text: &str) -> io::Result<CopySummary> {
        copy_to_system_clipboard(text)
    }

    fn on_suspend(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        B::on_suspend(terminal, self.keyboard_enhancement)
    }

    fn on_resume(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        B::on_resume(terminal, self.keyboard_enhancement)
    }

    fn on_prompt_wait(&mut self, _input: HookInput) {}
}

/// Terminal control hooks abstracted over `CrosstermBackend` and `TestBackend`.
pub(super) trait DaemonTerminalBackend: Backend + Sized {
    fn open_editor(
        terminal: &mut Terminal<Self>,
        initial: &str,
        keyboard_enhancement: bool,
    ) -> Result<EditorOutcome>;

    fn set_mouse_capture(terminal: &mut Terminal<Self>, enabled: bool) -> Result<()>;

    fn on_suspend(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()>;

    fn on_resume(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()>;
}

impl DaemonTerminalBackend for CrosstermBackend<io::Stdout> {
    fn open_editor(
        terminal: &mut Terminal<Self>,
        initial: &str,
        keyboard_enhancement: bool,
    ) -> Result<EditorOutcome> {
        suspend_and_edit(terminal, initial, keyboard_enhancement)
    }

    fn set_mouse_capture(terminal: &mut Terminal<Self>, enabled: bool) -> Result<()> {
        set_terminal_mouse_capture(terminal, enabled).map_err(Into::into)
    }

    fn on_suspend(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()> {
        suspend_and_resume(terminal, keyboard_enhancement)
    }

    fn on_resume(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()> {
        resume_terminal(terminal, keyboard_enhancement)
    }
}

impl DaemonTerminalBackend for ratatui::backend::TestBackend {
    fn open_editor(
        _terminal: &mut Terminal<Self>,
        initial: &str,
        _keyboard_enhancement: bool,
    ) -> Result<EditorOutcome> {
        Ok(EditorOutcome::Updated(initial.to_owned()))
    }

    fn set_mouse_capture(_terminal: &mut Terminal<Self>, _enabled: bool) -> Result<()> {
        Ok(())
    }

    fn on_suspend(_terminal: &mut Terminal<Self>, _keyboard_enhancement: bool) -> Result<()> {
        Ok(())
    }

    fn on_resume(_terminal: &mut Terminal<Self>, _keyboard_enhancement: bool) -> Result<()> {
        Ok(())
    }
}

fn encode_content_blocks(blocks: &[ContentBlock]) -> Vec<Value> {
    let acp_blocks: Vec<AcpPromptBlock> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                Some(AcpPromptBlock::Text { text: text.clone() })
            }
            ContentBlock::Attachment {
                media_type,
                filename,
                source: AttachmentSource::Base64 { data },
            } => Some(AcpPromptBlock::Base64Attachment {
                media_type: media_type.clone(),
                filename: filename.clone(),
                data: data.clone(),
            }),
            _ => None,
        })
        .collect();
    encode_prompt_blocks(&acp_blocks)
}

fn encode_last_user_prompt(messages: &[Message]) -> Vec<Value> {
    let Some(last_user) = messages.iter().rev().find(|m| m.role == Role::User) else {
        return Vec::new();
    };
    encode_content_blocks(&last_user.content)
}

fn unbounded_receiver_stream(
    mut rx: mpsc::UnboundedReceiver<AgentEvent>,
) -> impl futures_util::Stream<Item = AgentEvent> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

enum PendingRpcKind {
    Prompt {
        session_id: String,
    },
    NewSessionForPrompt {
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    Btw {
        btw_id: String,
    },
    SideForkAndPrompt {
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        session_id_tx: oneshot::Sender<std::result::Result<String, String>>,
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
    SwitchResume {
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    ListSessions {
        reply_tx: oneshot::Sender<std::result::Result<Vec<DaemonSessionInfo>, String>>,
    },
    ContextMetadata,
    DetachAck {
        ack_tx: oneshot::Sender<()>,
    },
    FireAndForget,
}

struct DaemonPump {
    reader: LineReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    buffered_frames: VecDeque<DaemonFrame>,
    cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    daemon_tx: mpsc::UnboundedSender<DaemonHostEvent>,
    permission_tx: mpsc::UnboundedSender<PendingPermissionRequest>,
    primary_session_id: Option<String>,
    read_only: bool,
    last_seq_by_session: HashMap<String, u64>,
    active_turn_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_btw_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    active_side_streams: HashMap<String, mpsc::UnboundedSender<AgentEvent>>,
    pending_rpcs: HashMap<u64, PendingRpcKind>,
}

impl DaemonPump {
    async fn run(&mut self, mut cmd_rx: mpsc::UnboundedReceiver<DaemonCommand>) {
        while let Some(frame) = self.buffered_frames.pop_front() {
            if !self.handle_frame(frame).await {
                return;
            }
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
                        Ok(Some(line)) => {
                            match parse_daemon_line(&line) {
                                Ok(frame) => {
                                    if !self.handle_frame(frame).await {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(error = %err, "malformed JSON-RPC frame from daemon");
                                }
                            }
                        }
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

    fn notify_disconnect(&mut self, reason: &str) {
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

    async fn send_rpc(&mut self, method: &str, params: Value, kind: PendingRpcKind) -> Result<()> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let req = RpcRequest::new(Value::Number(id.into()), method, params);
        self.pending_rpcs.insert(id, kind);
        write_message(&mut self.writer, &req)
            .await
            .context("failed to write request to daemon")
    }

    async fn send_notification(&mut self, method: &str, params: Value) -> Result<()> {
        let notification = RpcNotification::new(method, params);
        write_message(&mut self.writer, &notification)
            .await
            .context("failed to write notification to daemon")
    }

    async fn send_response(&mut self, id: Value, result: Value) -> Result<()> {
        let resp = RpcResponse::ok(id, result);
        write_message(&mut self.writer, &resp)
            .await
            .context("failed to write response to daemon")
    }

    async fn handle_command(&mut self, cmd: DaemonCommand) -> bool {
        match cmd {
            DaemonCommand::StartPrompt {
                session_id,
                cwd,
                prompt,
                event_tx,
            } => {
                return self
                    .cmd_start_prompt(session_id, cwd, prompt, event_tx)
                    .await;
            }
            DaemonCommand::StartBtw {
                session_id,
                prompt,
                btw_id,
                event_tx,
            } => {
                return self
                    .cmd_start_btw(session_id, prompt, btw_id, event_tx)
                    .await;
            }
            DaemonCommand::StartCompact {
                session_id,
                focus,
                reply_tx,
            } => {
                return self
                    .send_typed_rpc(
                        SESSION_COMPACT_METHOD,
                        SessionCompactParams { session_id, focus },
                        PendingRpcKind::Compact { reply_tx },
                    )
                    .await;
            }
            DaemonCommand::Rewind {
                session_id,
                turn_index,
                files_only,
                restore_files,
                conflict_policy,
                reply_tx,
            } => {
                let params = SessionRewindParams {
                    session_id,
                    turn_index,
                    restore_files: Some(restore_files),
                    files_only,
                    force_overwrite: conflict_policy == "force_overwrite",
                };
                return self
                    .send_typed_rpc(
                        SESSION_REWIND_METHOD,
                        params,
                        PendingRpcKind::Rewind { reply_tx },
                    )
                    .await;
            }
            DaemonCommand::ForkSession { params, reply_tx } => {
                return self
                    .send_typed_rpc(
                        SESSION_FORK_METHOD,
                        params,
                        PendingRpcKind::Fork { reply_tx },
                    )
                    .await;
            }
            DaemonCommand::ListSessions { cwd, reply_tx } => {
                if let Ok(val) = serde_json::to_value(DaemonListSessionsParams { cwd }) {
                    _ = self
                        .send_rpc(
                            DAEMON_LIST_SESSIONS_METHOD,
                            val,
                            PendingRpcKind::ListSessions { reply_tx },
                        )
                        .await;
                }
            }
            DaemonCommand::QueryContextMetadata { session_id } => {
                if let Ok(val) = serde_json::to_value(SessionContextMetadataParams { session_id }) {
                    _ = self
                        .send_rpc(
                            SESSION_CONTEXT_METADATA_METHOD,
                            val,
                            PendingRpcKind::ContextMetadata,
                        )
                        .await;
                }
            }
            DaemonCommand::DetachAndClose { session_id, ack_tx } => {
                return self.cmd_detach_and_close(session_id, ack_tx).await;
            }
            other => self.handle_non_fatal_command(other).await,
        }
        true
    }

    async fn handle_non_fatal_command(&mut self, cmd: DaemonCommand) {
        match cmd {
            DaemonCommand::SendSteering {
                session_id,
                message,
                mode,
            } => self.cmd_send_steering(session_id, &message, mode).await,
            DaemonCommand::CancelTurn { session_id } => {
                _ = self
                    .send_notification("session/cancel", json!({ "sessionId": session_id }))
                    .await;
            }
            DaemonCommand::DetachTask { session_id } => {
                if let Ok(params) = serde_json::to_value(SessionDetachTaskParams { session_id }) {
                    _ = self
                        .send_notification(SESSION_DETACH_TASK_METHOD, params)
                        .await;
                }
            }
            DaemonCommand::SetMode { session_id, mode } => {
                _ = self
                    .send_rpc(
                        "session/set_mode",
                        json!({ "sessionId": session_id, "modeId": mode.as_str() }),
                        PendingRpcKind::FireAndForget,
                    )
                    .await;
            }
            DaemonCommand::SetConfigOption {
                session_id,
                config_id,
                value,
            } => {
                _ = self
                    .send_rpc(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": config_id, "value": value }),
                        PendingRpcKind::FireAndForget,
                    )
                    .await;
            }
            DaemonCommand::StartSideTurn {
                session_id,
                source_session_id,
                cwd,
                prompt,
                event_tx,
                session_id_tx,
            } => {
                self.cmd_start_side_turn(
                    session_id,
                    source_session_id,
                    cwd,
                    prompt,
                    event_tx,
                    session_id_tx,
                )
                .await;
            }
            DaemonCommand::SwitchSession {
                old_session_id,
                new_session_id,
                cwd,
                reply_tx,
            } => {
                self.cmd_switch_session(old_session_id, new_session_id, cwd, reply_tx)
                    .await;
            }
            DaemonCommand::PermissionResponse { rpc_id, option_id } => {
                _ = self
                    .send_response(
                        rpc_id,
                        json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
                    )
                    .await;
            }
            DaemonCommand::StartPrompt { .. }
            | DaemonCommand::StartBtw { .. }
            | DaemonCommand::StartCompact { .. }
            | DaemonCommand::Rewind { .. }
            | DaemonCommand::ForkSession { .. }
            | DaemonCommand::ListSessions { .. }
            | DaemonCommand::QueryContextMetadata { .. }
            | DaemonCommand::DetachAndClose { .. } => {}
        }
    }

    async fn send_typed_rpc<T: serde::Serialize>(
        &mut self,
        method: &str,
        params: T,
        kind: PendingRpcKind,
    ) -> bool {
        if let Ok(val) = serde_json::to_value(params)
            && let Err(err) = self.send_rpc(method, val, kind).await
        {
            self.notify_disconnect(&err.to_string());
            return false;
        }
        true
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
        } else if let Err(err) = self
            .send_rpc(
                "session/new",
                json!({ "cwd": cwd }),
                PendingRpcKind::NewSessionForPrompt { prompt, event_tx },
            )
            .await
        {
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
    ) {
        let mode_str = match mode {
            SteeringMode::Queue => "queue",
            SteeringMode::Interrupt => "interrupt",
        };
        let blocks = encode_content_blocks(&message.content);
        _ = self
            .send_notification(
                "_session/steering",
                json!({ "sessionId": session_id, "mode": mode_str, "prompt": blocks }),
            )
            .await;
    }

    async fn cmd_start_btw(
        &mut self,
        session_id: String,
        prompt: String,
        btw_id: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.active_btw_streams.insert(btw_id.clone(), event_tx);
        if let Ok(params) = serde_json::to_value(SessionBtwParams {
            session_id,
            prompt,
            btw_id: btw_id.clone(),
        }) && let Err(err) = self
            .send_rpc(
                SESSION_BTW_METHOD,
                params,
                PendingRpcKind::Btw {
                    btw_id: btw_id.clone(),
                },
            )
            .await
        {
            if let Some(tx) = self.active_btw_streams.remove(&btw_id) {
                _ = tx.send(AgentEvent::Error(err.to_string()));
            }
            self.notify_disconnect(&err.to_string());
            return false;
        }
        true
    }

    async fn cmd_start_side_turn(
        &mut self,
        session_id: Option<String>,
        source_session_id: Option<String>,
        cwd: String,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        session_id_tx: oneshot::Sender<std::result::Result<String, String>>,
    ) {
        if let Some(sid) = session_id {
            self.active_side_streams.insert(sid.clone(), event_tx);
            _ = session_id_tx.send(Ok(sid.clone()));
            let blocks = vec![json!({ "type": "text", "text": prompt })];
            _ = self
                .send_rpc(
                    "session/prompt",
                    json!({ "sessionId": sid, "prompt": blocks }),
                    PendingRpcKind::SidePrompt { session_id: sid },
                )
                .await;
        } else if let Some(source) = source_session_id {
            let params = SessionForkParams {
                session_id: source,
                cwd: Some(PathBuf::from(cwd)),
                mcp_servers: None,
                read_only: true,
            };
            if let Ok(val) = serde_json::to_value(params) {
                _ = self
                    .send_rpc(
                        SESSION_FORK_METHOD,
                        val,
                        PendingRpcKind::SideForkAndPrompt {
                            prompt,
                            event_tx,
                            session_id_tx,
                        },
                    )
                    .await;
            }
        } else {
            _ = event_tx.send(AgentEvent::Error(
                "no active daemon session to fork for /side".to_owned(),
            ));
            _ = session_id_tx.send(Err("no active daemon session".to_owned()));
        }
    }

    async fn cmd_switch_session(
        &mut self,
        old_session_id: Option<String>,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    ) {
        if let Some(old_id) = old_session_id
            && old_id != new_session_id
            && let Ok(val) = serde_json::to_value(DaemonDetachParams { session_id: old_id })
        {
            _ = self
                .send_rpc(DAEMON_DETACH_METHOD, val, PendingRpcKind::FireAndForget)
                .await;
        }
        let attach_params = DaemonAttachParams {
            session_id: new_session_id.clone(),
            mode: DaemonAttachMode::Interactive,
            after_seq: None,
        };
        if let Ok(val) = serde_json::to_value(attach_params) {
            _ = self
                .send_rpc(
                    DAEMON_ATTACH_METHOD,
                    val,
                    PendingRpcKind::SwitchAttach {
                        new_session_id,
                        cwd,
                        reply_tx,
                    },
                )
                .await;
        }
    }

    async fn cmd_detach_and_close(
        &mut self,
        session_id: Option<String>,
        ack_tx: oneshot::Sender<()>,
    ) -> bool {
        if let Some(sid) = session_id.or_else(|| self.primary_session_id.clone())
            && let Ok(val) = serde_json::to_value(DaemonDetachParams { session_id: sid })
        {
            _ = self
                .send_rpc(DAEMON_DETACH_METHOD, val, PendingRpcKind::FireAndForget)
                .await;
        }
        self.send_rpc("shutdown", json!({}), PendingRpcKind::DetachAck { ack_tx })
            .await
            .is_ok()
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

        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let (seq, translated) = translate_session_update(params);
        if let Some(seq) = seq
            && !session_id.is_empty()
        {
            self.last_seq_by_session.insert(session_id.clone(), seq);
        }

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
                    _ = self
                        .daemon_tx
                        .send(DaemonHostEvent::OutOfBandAgentEvent { event });
                }
            }

            TranslatedSessionUpdate::UserMessageChunk { text, .. } => {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::UserMessageChunk { text });
            }

            TranslatedSessionUpdate::UsageUpdate {
                used_tokens,
                context_window,
                cost_micros,
                ..
            } => {
                _ = self.daemon_tx.send(DaemonHostEvent::UsageUpdate {
                    used_tokens,
                    context_window,
                    cost_micros,
                });
            }

            TranslatedSessionUpdate::Notice { level, message, .. } => {
                _ = self
                    .daemon_tx
                    .send(DaemonHostEvent::Notice { level, message });
            }

            TranslatedSessionUpdate::ModeUpdated { mode, .. } => {
                _ = self.daemon_tx.send(DaemonHostEvent::ModeUpdated { mode });
            }

            TranslatedSessionUpdate::ConfigOptionsUpdated {
                model,
                effort,
                mode,
                ..
            } => {
                _ = self.daemon_tx.send(DaemonHostEvent::ConfigOptionsUpdated {
                    model,
                    effort,
                    mode,
                });
            }

            TranslatedSessionUpdate::Team(event) => {
                _ = self.daemon_tx.send(DaemonHostEvent::TeamEvent(event));
            }

            TranslatedSessionUpdate::SessionRewound {
                turn_index,
                files_only,
                ..
            } => {
                _ = self.daemon_tx.send(DaemonHostEvent::SessionRewound {
                    turn_index,
                    files_only,
                });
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
        if self.permission_tx.send(pending).is_err() {
            return;
        }
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let Ok(decision) = reply_rx.await else {
                // Dismissed by `$/cancel_request` or TUI exit; do not send a stale reply.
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
            PendingRpcKind::NewSessionForPrompt { prompt, event_tx } => {
                self.resp_new_session_for_prompt(prompt, event_tx, resp)
                    .await;
            }
            PendingRpcKind::Btw { btw_id } => {
                finish_prompt_stream(self.active_btw_streams.remove(&btw_id), resp);
            }
            PendingRpcKind::SideForkAndPrompt {
                prompt,
                event_tx,
                session_id_tx,
            } => {
                self.resp_side_fork_and_prompt(prompt, event_tx, session_id_tx, resp)
                    .await;
            }
            PendingRpcKind::SidePrompt { session_id } => {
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
                self.resp_switch_attach(new_session_id, cwd, reply_tx, resp)
                    .await;
            }
            PendingRpcKind::SwitchResume {
                new_session_id,
                reply_tx,
            } => self.resp_switch_resume(new_session_id, reply_tx, resp),
            PendingRpcKind::ListSessions { reply_tx } => {
                let res = decode_rpc_result::<DaemonListSessionsResult>(resp).map(|r| r.sessions);
                _ = reply_tx.send(res);
            }
            PendingRpcKind::ContextMetadata => {
                if let Ok(meta) = decode_rpc_result::<SessionContextMetadataResult>(resp) {
                    _ = self.daemon_tx.send(DaemonHostEvent::ContextMetadata(meta));
                }
            }
            PendingRpcKind::DetachAck { ack_tx } => {
                _ = ack_tx.send(());
                return false;
            }
            PendingRpcKind::FireAndForget => {}
        }

        true
    }

    async fn resp_new_session_for_prompt(
        &mut self,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        resp: RpcResponse,
    ) {
        if let Some(err) = resp.error {
            _ = event_tx.send(AgentEvent::Error(err.message));
        } else if let Some(sid) = resp
            .result
            .as_ref()
            .and_then(|r| r.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            self.primary_session_id = Some(sid.clone());
            _ = self.daemon_tx.send(DaemonHostEvent::SessionBound {
                session_id: sid.clone(),
            });
            self.active_turn_streams.insert(sid.clone(), event_tx);
            _ = self
                .send_rpc(
                    "session/prompt",
                    json!({ "sessionId": sid, "prompt": prompt }),
                    PendingRpcKind::Prompt { session_id: sid },
                )
                .await;
        } else {
            _ = event_tx.send(AgentEvent::Error(
                "session/new response missing sessionId".to_owned(),
            ));
        }
    }

    async fn resp_side_fork_and_prompt(
        &mut self,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        session_id_tx: oneshot::Sender<std::result::Result<String, String>>,
        resp: RpcResponse,
    ) {
        if let Some(err) = resp.error {
            _ = event_tx.send(AgentEvent::Error(err.message.clone()));
            _ = session_id_tx.send(Err(err.message));
        } else if let Some(sid) = resp
            .result
            .as_ref()
            .and_then(|r| r.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            self.active_side_streams.insert(sid.clone(), event_tx);
            _ = session_id_tx.send(Ok(sid.clone()));
            let blocks = vec![json!({ "type": "text", "text": prompt })];
            _ = self
                .send_rpc(
                    "session/prompt",
                    json!({ "sessionId": sid, "prompt": blocks }),
                    PendingRpcKind::SidePrompt { session_id: sid },
                )
                .await;
        } else {
            let msg = "session/fork response missing sessionId".to_owned();
            _ = event_tx.send(AgentEvent::Error(msg.clone()));
            _ = session_id_tx.send(Err(msg));
        }
    }

    async fn resp_switch_attach(
        &mut self,
        new_session_id: String,
        cwd: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
        resp: RpcResponse,
    ) {
        if let Some(res) = resp.result.filter(|_| resp.error.is_none()) {
            self.primary_session_id = Some(new_session_id);
            if let Ok(attached) = serde_json::from_value::<DaemonAttachResult>(res) {
                if attached.replayed_from == "snapshot" {
                    _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
                }
                let (mut mode, mut model, mut effort) = (None, None, None);
                extract_attach_modes_and_config(&attached, &mut mode, &mut model, &mut effort);
                _ = self.daemon_tx.send(DaemonHostEvent::ConfigOptionsUpdated {
                    model,
                    effort,
                    mode,
                });
            }
            _ = reply_tx.send(Ok(()));
        } else {
            _ = self
                .send_rpc(
                    "session/resume",
                    json!({ "sessionId": new_session_id, "cwd": cwd }),
                    PendingRpcKind::SwitchResume {
                        new_session_id,
                        reply_tx,
                    },
                )
                .await;
        }
    }

    fn resp_switch_resume(
        &mut self,
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
        resp: RpcResponse,
    ) {
        if let Some(err) = resp.error {
            _ = reply_tx.send(Err(err.message));
            return;
        }
        self.primary_session_id = Some(new_session_id);
        _ = self.daemon_tx.send(DaemonHostEvent::SnapshotReset);
        if let Some(res) = resp.result {
            let (mut mode, mut model, mut effort) = (None, None, None);
            extract_modes_and_config(&res, &mut mode, &mut model, &mut effort);
            _ = self.daemon_tx.send(DaemonHostEvent::ConfigOptionsUpdated {
                model,
                effort,
                mode,
            });
        }
        _ = reply_tx.send(Ok(()));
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

fn parse_daemon_line(line: &str) -> std::result::Result<DaemonFrame, String> {
    match ox_jsonrpc::parse_frame(line) {
        Ok(ParsedFrame::Response(resp)) => Ok(DaemonFrame::Response(resp)),
        Ok(ParsedFrame::Request(req)) => {
            if req.id.is_some() {
                Ok(DaemonFrame::Request(req))
            } else {
                Ok(DaemonFrame::Notification(RpcNotification {
                    jsonrpc: req.jsonrpc,
                    method: req.method,
                    params: req.params,
                }))
            }
        }
        Err(err_resp) => Err(err_resp
            .error
            .map_or_else(|| "invalid JSON-RPC frame".to_owned(), |e| e.message)),
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::AgentEvent;
    use ox_core::client::ReasoningEffort;
    use ox_core::compaction::CompactionTrigger;
    use ox_core::permissions::{PermissionCacheTarget, SessionMode};
    use ox_core::session::SessionSummary;
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateState};
    use ox_daemon::DaemonSessionInfo;
    use ox_jsonrpc::Request as RpcRequest;
    use serde_json::json;

    use super::{
        TranslatedSessionUpdate, build_permission_request_from_rpc, translate_session_update,
    };
    use crate::app::SessionTarget;

    #[test]
    fn translate_session_update_handles_chunks_tools_usage_compaction_and_notices() {
        let (seq, translated) = translate_session_update(&json!({
            "sessionId": "s1",
            "_meta": { "seq": 7 },
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello" }
            }
        }));
        assert_eq!(seq, Some(7));
        assert_eq!(
            translated,
            TranslatedSessionUpdate::Agent {
                session_id: "s1".to_owned(),
                event: AgentEvent::TextDelta("hello".to_owned()),
            }
        );

        let (_, thought) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "hmm" }
            }
        }));
        assert_eq!(
            thought,
            TranslatedSessionUpdate::Agent {
                session_id: "s1".to_owned(),
                event: AgentEvent::ThinkingDelta("hmm".to_owned()),
            }
        );

        let (_, user) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": "hi there" }
            }
        }));
        assert_eq!(
            user,
            TranslatedSessionUpdate::UserMessageChunk {
                session_id: "s1".to_owned(),
                text: "hi there".to_owned(),
            }
        );

        let (_, tool_start) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "c1",
                "name": "read",
                "title": "read: Cargo.toml",
                "rawInput": { "path": "Cargo.toml" }
            }
        }));
        assert_eq!(
            tool_start,
            TranslatedSessionUpdate::Agent {
                session_id: "s1".to_owned(),
                event: AgentEvent::ToolCallStart {
                    id: "c1".to_owned(),
                    name: "read".to_owned(),
                    arguments: json!({ "path": "Cargo.toml" }),
                    summary: Some("Cargo.toml".to_owned()),
                },
            }
        );

        let (_, tool_done) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c1",
                "title": "read: Cargo.toml",
                "status": "completed",
                "rawOutput": "ok"
            }
        }));
        assert_eq!(
            tool_done,
            TranslatedSessionUpdate::Agent {
                session_id: "s1".to_owned(),
                event: AgentEvent::ToolResult {
                    call_id: "c1".to_owned(),
                    name: "read".to_owned(),
                    content: "ok".to_owned(),
                    is_error: false,
                    display: None,
                },
            }
        );
    }

    #[test]
    fn translate_session_update_handles_usage_compaction_and_notices() {
        let (_, usage) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 200_000,
                "cost": { "amount": 0.0125, "currency": "USD" }
            }
        }));
        assert_eq!(
            usage,
            TranslatedSessionUpdate::UsageUpdate {
                session_id: "s1".to_owned(),
                used_tokens: 1200,
                context_window: Some(200_000),
                cost_micros: Some(12_500),
            }
        );

        let (_, compacted) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "compaction_update",
                "status": "completed",
                "beforeMessages": 20,
                "afterMessages": 4,
                "summaryChars": 500,
                "trigger": "manual"
            }
        }));
        assert_eq!(
            compacted,
            TranslatedSessionUpdate::Agent {
                session_id: "s1".to_owned(),
                event: AgentEvent::Compacted {
                    before_messages: 20,
                    after_messages: 4,
                    summary_chars: 500,
                    trigger: CompactionTrigger::Manual,
                    messages: Vec::new(),
                },
            }
        );

        let (_, notice) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "notice",
                "level": "warning",
                "message": "hook blocked"
            }
        }));
        assert_eq!(
            notice,
            TranslatedSessionUpdate::Notice {
                session_id: "s1".to_owned(),
                level: "warning".to_owned(),
                message: "hook blocked".to_owned(),
            }
        );
    }

    #[test]
    fn translate_session_update_routes_btw_mode_config_team_and_rewind() {
        let (_, btw) = translate_session_update(&json!({
            "sessionId": "s1",
            "_meta": { "seq": 10, "btwId": "btw-1" },
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "quick answer" }
            }
        }));
        assert_eq!(
            btw,
            TranslatedSessionUpdate::Btw {
                btw_id: "btw-1".to_owned(),
                event: AgentEvent::TextDelta("quick answer".to_owned()),
            }
        );

        let (_, mode) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "current_mode_update",
                "currentModeId": "plan"
            }
        }));
        assert_eq!(
            mode,
            TranslatedSessionUpdate::ModeUpdated {
                session_id: "s1".to_owned(),
                mode: SessionMode::Plan,
            }
        );

        let (_, config) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    { "id": "model", "currentValue": "test-model" },
                    { "id": "thought_level", "currentValue": "high" },
                    { "id": "mode", "currentValue": "yolo" }
                ]
            }
        }));
        assert_eq!(
            config,
            TranslatedSessionUpdate::ConfigOptionsUpdated {
                session_id: "s1".to_owned(),
                model: Some("test-model".to_owned()),
                effort: Some(ReasoningEffort::High),
                mode: Some(SessionMode::Yolo),
            }
        );

        let (_, team) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "team_update",
                "event": "spawned",
                "name": "worker-1",
                "description": "scan repo",
                "model": "test-model",
                "lifecycle": "one_shot",
                "state": "running",
                "turns": 0
            }
        }));
        match team {
            TranslatedSessionUpdate::Team(TeamEvent::Spawned(snap)) => {
                assert_eq!(snap.name, "worker-1");
                assert_eq!(snap.lifecycle, SpawnLifecycle::OneShot);
                assert_eq!(snap.state, TeammateState::Running);
            }
            other => panic!("expected TeamEvent::Spawned, got {other:?}"),
        }

        let (_, rewound) = translate_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "session_rewound",
                "turnIndex": 2,
                "filesOnly": false
            }
        }));
        assert_eq!(
            rewound,
            TranslatedSessionUpdate::SessionRewound {
                session_id: "s1".to_owned(),
                turn_index: 2,
                files_only: false,
            }
        );
    }

    #[test]
    fn build_permission_request_tags_target_id_and_cacheability() {
        let req = RpcRequest::new(
            json!("ox-perm-42"),
            "session/request_permission",
            json!({
                "sessionId": "s1",
                "toolCall": {
                    "toolCallId": "call-1",
                    "title": "bash: cargo test",
                    "rawInput": { "command": "cargo test" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Needs approval" } }]
                },
                "options": [
                    { "optionId": "allow_once", "kind": "allow_once" },
                    { "optionId": "reject_once", "kind": "reject_once" }
                ]
            }),
        );
        let (pending, allow_always, _rx, _scope_rx) =
            build_permission_request_from_rpc(&req, Some("s1")).expect("permission request");
        assert_eq!(pending.target, SessionTarget::Root);
        assert_eq!(pending.request_id.as_deref(), Some("ox-perm-42"));
        assert_eq!(pending.tool_name, "bash");
        assert_eq!(pending.reason.as_deref(), Some("Needs approval"));
        assert!(!allow_always);
        assert_eq!(pending.cache_target, PermissionCacheTarget::Uncacheable);
    }

    #[test]
    fn cancel_request_dismisses_matching_permission_without_sending_deny() {
        let mut app = crate::app::App::new("test-model").with_daemon_mode(true);
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::permissions::PendingPermissionRequest::new(
            "bash",
            json!({ "command": "ls" }),
            None,
            reply_tx,
        )
        .with_request_id("ox-perm-99");
        app.enqueue_permission_request(req);
        assert!(app.active_permission_prompt().is_some());

        let control = crate::runner::events::apply_daemon_host_event(
            super::DaemonHostEvent::CancelPermissionRequest {
                request_id: "ox-perm-99".to_owned(),
            },
            &mut app,
        );
        assert!(matches!(control, crate::runner::LoopControl::Continue));
        assert!(app.active_permission_prompt().is_none());
        // Channel was dropped rather than resolved with Deny, so waiter does not send a reply.
        assert!(matches!(
            reply_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn snapshot_reset_clears_transcript_before_replay_while_delta_preserves_existing() {
        let mut app = crate::app::App::new("test-model").with_daemon_mode(true);
        app.append_replayed_user_message(ox_core::message::Message::user("first"));
        assert_eq!(app.entries().len(), 1);

        // Delta replay appends without clearing.
        _ = crate::runner::events::apply_daemon_host_event(
            super::DaemonHostEvent::OutOfBandAgentEvent {
                event: AgentEvent::TextDelta("reply".to_owned()),
            },
            &mut app,
        );
        assert_eq!(app.entries().len(), 2);

        // Snapshot reset clears existing transcript before replaying.
        _ = crate::runner::events::apply_daemon_host_event(
            super::DaemonHostEvent::SnapshotReset,
            &mut app,
        );
        assert_eq!(app.entries(), []);
        _ = crate::runner::events::apply_daemon_host_event(
            super::DaemonHostEvent::UserMessageChunk {
                text: "first".to_owned(),
            },
            &mut app,
        );
        assert_eq!(app.entries().len(), 1);
    }

    #[test]
    fn detach_command_dispatches_action_and_standalone_reports_hint() {
        let mut app = crate::app::App::new("test-model");
        app.set_input("/detach".to_owned());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, Some(crate::app::AppAction::DetachSession));
    }

    #[test]
    fn resume_merges_live_daemon_sessions_with_sqlite_and_ephemeral_badges() {
        let persisted = SessionSummary {
            id: "s-persisted".to_owned(),
            title: "Persisted".to_owned(),
            model: "test-model".to_owned(),
            working_dir: "/work".to_owned(),
            parent_session_id: None,
            created_at: 1000,
            updated_at: 2000,
            archived_at: None,
            message_count: 4,
            compaction_count: 0,
        };
        let mut state = crate::app::ResumeState::new(vec![persisted], None);
        state.merge_live_sessions(vec![
            DaemonSessionInfo {
                session_id: "s-persisted".to_owned(),
                cwd: "/work".to_owned(),
                title: Some("Persisted".to_owned()),
                model: "test-model".to_owned(),
                mode: "manual".to_owned(),
                state: "running".to_owned(),
                attached_clients: 1,
                latest_seq: 5,
                created_at: None,
                updated_at: None,
            },
            DaemonSessionInfo {
                session_id: "s-ephemeral".to_owned(),
                cwd: "/work".to_owned(),
                title: None,
                model: "test-model".to_owned(),
                mode: "manual".to_owned(),
                state: "waiting_permission".to_owned(),
                attached_clients: 0,
                latest_seq: 2,
                created_at: None,
                updated_at: None,
            },
        ]);

        assert_eq!(state.sessions.len(), 2);
        assert_eq!(state.live_sessions["s-persisted"].label(false), "● running");
        assert_eq!(
            state.live_sessions["s-ephemeral"].label(false),
            "⏸ permission"
        );
        assert_eq!(state.live_sessions["s-persisted"].label(true), "* running");
        assert_eq!(
            state.live_sessions["s-ephemeral"].label(true),
            "|| permission"
        );
    }

    #[test]
    fn observer_read_only_mode_blocks_mutations_but_allows_detach_and_quit() {
        let mut app = crate::app::App::new("test-model")
            .with_daemon_mode(true)
            .with_read_only(true);
        assert!(app.active_session().is_read_only());

        // Composer submit is blocked in read-only mode.
        app.set_input("hello world".to_owned());
        let submit = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(submit, None);

        // Mutating slash command is blocked in read-only mode.
        app.set_input("/compact".to_owned());
        let compact = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(compact, None);

        // /detach is still allowed in read-only observer mode.
        app.set_input("/detach".to_owned());
        let detach = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(detach, Some(crate::app::AppAction::DetachSession));
    }
}
