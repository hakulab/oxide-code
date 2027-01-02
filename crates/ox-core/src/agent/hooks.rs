//! Session and turn lifecycle hook helpers for [`Agent`](super::Agent).

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, AgentRuntime, RunContext, SteeringOrigin};
use crate::attachments::decoded_base64_len;
use crate::cancelled_or_pending;
use crate::hooks::{HookEvent, HookInput, HookOutcome, HookUsage, SESSION_END_REASON_CLOSE};
use crate::message::{
    AttachmentSource, ContentBlock, Message, MessageDisplay, Role, format_server_tool_result,
};
use crate::plugin::{WireAttachmentSource, WireContentBlock, WireMessage, WireRole};

const STOP_HOOK_RECENT_MESSAGES_LIMIT: usize = 6;
const STOP_HOOK_RECENT_MESSAGES_MAX_BYTES: usize = 8 * 1024;
const STOP_HOOK_TOOL_OUTPUT_MAX_BYTES: usize = 2 * 1024;
const STOP_HOOK_TRUNCATED_SUFFIX: &str = "... [truncated]";

pub(super) struct TurnEndTelemetry<'a> {
    pub(super) turn: usize,
    pub(super) model: &'a str,
    pub(super) provider: Option<&'a str>,
    pub(super) usage: Option<HookUsage>,
    pub(super) duration_ms: u64,
    pub(super) ttft_ms: Option<u64>,
    pub(super) is_error: bool,
    pub(super) agent_profile: Option<&'a str>,
}

pub(super) enum UserPromptHookOutcome {
    Allow,
    Block { reason: String },
}

pub(super) struct SessionStartOutcome {
    pub(super) proceed: bool,
    pub(super) session_start_context: Option<String>,
}

pub(super) async fn run_session_start_hooks(
    ctx: &RunContext,
    messages: &mut [Message],
    active_context_tags: &mut HashSet<String>,
    prompt_origin: SteeringOrigin,
    external_cancel: Option<&CancellationToken>,
) -> SessionStartOutcome {
    let cached_context = {
        let state = lock_unpoisoned(&ctx.runtime.session_start_state);
        state.completed.then(|| state.context.clone())
    };
    let mut session_start_context = None;
    let mut session_started = false;

    if let Some(context) = cached_context {
        session_start_context = context;
    } else if ctx.runtime.hooks.has_hooks_for(HookEvent::SessionStart) {
        session_started = true;
        let input = HookInput::session_start(&ctx.runtime.tool_ctx.cwd)
            .with_trusted(ctx.runtime.tool_ctx.trusted)
            .with_session_id(ctx.session_id());
        let outcome = tokio::select! {
            biased;
            () = cancelled_or_pending(external_cancel) => {
                run_session_end_hook(ctx).await;
                return SessionStartOutcome {
                    proceed: false,
                    session_start_context: None,
                };
            }
            outcome = ctx.runtime.hooks.run(&input) => outcome,
        };
        if let HookOutcome::Allow {
            system_message: Some(msg),
            ..
        } = outcome
        {
            session_start_context = Some(msg);
        }
    }

    if prompt_origin == SteeringOrigin::User
        && ctx.runtime.hooks.has_hooks_for(HookEvent::UserPromptSubmit)
        && let Some(user_msg) = messages
            .iter_mut()
            .rev()
            .find(|m| crate::session::is_user_turn(m))
        && !matches!(
            user_msg.display_metadata(),
            Some(MessageDisplay::BackgroundNotifications { .. })
        )
    {
        let outcome = tokio::select! {
            biased;
            () = cancelled_or_pending(external_cancel) => {
                if session_started || ctx.runtime.hooks.has_hooks_for(HookEvent::SessionEnd) {
                    run_session_end_hook(ctx).await;
                }
                _ = ctx.tx.send(AgentEvent::PromptRejected {
                    reason: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
                });
                return SessionStartOutcome {
                    proceed: false,
                    session_start_context,
                };
            }
            outcome = run_user_prompt_submit_hook(ctx, user_msg, active_context_tags) => outcome,
        };
        if let UserPromptHookOutcome::Block { reason } = outcome {
            run_session_end_hook(ctx).await;
            _ = ctx.tx.send(AgentEvent::PromptRejected { reason });
            return SessionStartOutcome {
                proceed: false,
                session_start_context,
            };
        }
    }

    {
        let mut state = lock_unpoisoned(&ctx.runtime.session_start_state);
        if !state.completed {
            state.completed = true;
            state.context.clone_from(&session_start_context);
        }
    }

    SessionStartOutcome {
        proceed: true,
        session_start_context,
    }
}

pub(super) async fn run_user_prompt_submit_hook(
    ctx: &RunContext,
    user_msg: &mut Message,
    active_context_tags: &mut HashSet<String>,
) -> UserPromptHookOutcome {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::UserPromptSubmit) {
        return UserPromptHookOutcome::Allow;
    }

    let prompt = message_text(user_msg).unwrap_or_default();
    let mut sorted_tags: Vec<String> = active_context_tags.iter().cloned().collect();
    sorted_tags.sort();
    match ctx
        .runtime
        .hooks
        .run(
            &HookInput::user_prompt_submit(&ctx.runtime.tool_ctx.cwd, prompt)
                .with_trusted(ctx.runtime.tool_ctx.trusted)
                .with_session_id(ctx.session_id())
                .with_active_context_tags(sorted_tags),
        )
        .await
    {
        HookOutcome::Block { reason } => UserPromptHookOutcome::Block { reason },

        HookOutcome::Allow {
            system_message,
            context_tags,
            ..
        } => {
            if let Some(msg) = system_message {
                if user_msg.display.is_none() {
                    user_msg.display = Some(Box::new(MessageDisplay::UserPrompt {
                        content: user_msg.content.clone(),
                    }));
                }
                user_msg.content.push(ContentBlock::text(msg));
            }
            for tag in context_tags {
                if !tag.is_empty() {
                    active_context_tags.insert(tag.clone());
                    if !user_msg.context_tags.contains(&tag) {
                        user_msg.context_tags.push(tag);
                    }
                }
            }
            UserPromptHookOutcome::Allow
        }

        HookOutcome::Error { .. } => UserPromptHookOutcome::Allow,
    }
}

pub(super) async fn run_turn_end_hook(ctx: &RunContext, telemetry: TurnEndTelemetry<'_>) {
    if ctx.runtime.hooks.has_hooks_for(HookEvent::TurnEnd) {
        _ = ctx
            .runtime
            .hooks
            .run(
                &HookInput::turn_end(&ctx.runtime.tool_ctx.cwd, telemetry.turn)
                    .with_trusted(ctx.runtime.tool_ctx.trusted)
                    .with_session_id(ctx.runtime.telemetry_session_id())
                    .with_model(telemetry.model)
                    .with_provider(telemetry.provider.map(str::to_owned))
                    .with_usage(telemetry.usage)
                    .with_duration_ms(telemetry.duration_ms)
                    .with_ttft_ms(telemetry.ttft_ms)
                    .with_is_error(telemetry.is_error)
                    .with_is_subagent(!ctx.runtime.is_root_agent())
                    .with_agent_profile(telemetry.agent_profile.map(str::to_owned)),
            )
            .await;
    }
}

pub(super) async fn run_stop_hook(
    ctx: &RunContext,
    messages: &[Message],
    stop_block_count: usize,
) -> HookOutcome {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::Stop) {
        return HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        };
    }

    let input = HookInput::stop(&ctx.runtime.tool_ctx.cwd)
        .with_trusted(ctx.runtime.tool_ctx.trusted)
        .with_session_id(ctx.session_id())
        .with_is_subagent(!ctx.runtime.is_root_agent())
        .with_prompt(last_role_text(messages, Role::User))
        .with_last_assistant_message(last_role_text(messages, Role::Assistant))
        .with_recent_messages(build_stop_hook_recent_messages(messages))
        .with_stop_block_count(stop_block_count);
    ctx.runtime.hooks.run(&input).await
}

pub(super) async fn run_session_end_hook(ctx: &RunContext) {
    let reason = ctx
        .runtime
        .closing
        .load(Ordering::Acquire)
        .then_some(SESSION_END_REASON_CLOSE);
    run_session_end_for_runtime(&ctx.runtime, reason).await;
}

pub(super) async fn run_session_end_for_runtime(runtime: &AgentRuntime, reason: Option<&str>) {
    if reason == Some(SESSION_END_REASON_CLOSE) {
        runtime.session_close_count.fetch_add(1, Ordering::AcqRel);
    }
    if runtime.hooks.has_hooks_for(HookEvent::SessionEnd) {
        _ = runtime
            .hooks
            .run(
                &HookInput::session_end(&runtime.tool_ctx.cwd)
                    .with_trusted(runtime.tool_ctx.trusted)
                    .with_session_id(runtime.session_id())
                    .with_is_subagent(!runtime.is_root_agent())
                    .with_reason(reason.map(str::to_owned)),
            )
            .await;
    }
}

pub(super) fn message_text(msg: &Message) -> Option<String> {
    let parts: Vec<&str> = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

pub(super) fn last_role_text(messages: &[Message], role: Role) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == role)
        .find_map(message_text)
}

pub(super) fn build_stop_hook_recent_messages(messages: &[Message]) -> Vec<WireMessage> {
    let start = messages
        .len()
        .saturating_sub(STOP_HOOK_RECENT_MESSAGES_LIMIT);
    let mut remaining_budget = STOP_HOOK_RECENT_MESSAGES_MAX_BYTES;
    let mut recent = Vec::with_capacity(messages.len() - start);

    for message in messages[start..].iter().rev() {
        let role = match message.role {
            Role::User => WireRole::User,
            Role::Assistant => WireRole::Assistant,
        };
        let content = message
            .content
            .iter()
            .map(|block| project_stop_hook_block(block, &mut remaining_budget))
            .collect();
        recent.push(WireMessage { role, content });
    }

    recent.reverse();
    recent
}

fn project_stop_hook_block(block: &ContentBlock, remaining_budget: &mut usize) -> WireContentBlock {
    match block {
        ContentBlock::Text { text, .. } => WireContentBlock::Text {
            text: take_budgeted_text(text, *remaining_budget, remaining_budget),
        },

        ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } => {
            let size_bytes = match source {
                AttachmentSource::Base64 { data } => {
                    Some(u64::try_from(decoded_base64_len(data)).unwrap_or(u64::MAX))
                }
                AttachmentSource::BlobRef { size_bytes, .. } => Some(*size_bytes),
            };
            WireContentBlock::Attachment {
                media_type: media_type.clone(),
                filename: filename.clone(),
                source: Some(WireAttachmentSource::Omitted { size_bytes }),
            }
        }

        ContentBlock::Reasoning { text, .. } => WireContentBlock::Reasoning {
            text: take_budgeted_text(text, *remaining_budget, remaining_budget),
            signature: None,
        },

        ContentBlock::RedactedReasoning { data } => WireContentBlock::RedactedReasoning {
            data: take_budgeted_text(data, *remaining_budget, remaining_budget),
        },

        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            let cap = (*remaining_budget).min(STOP_HOOK_TOOL_OUTPUT_MAX_BYTES);
            let serialized = serde_json::to_string(arguments).unwrap_or_default();
            let bounded_arguments = if serialized.len() <= cap {
                *remaining_budget = remaining_budget.saturating_sub(serialized.len());
                arguments.clone()
            } else {
                Value::String(take_budgeted_text(&serialized, cap, remaining_budget))
            };
            WireContentBlock::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: bounded_arguments,
                thought_signature: None,
            }
        }

        ContentBlock::ToolResult {
            call_id,
            content,
            is_error,
        } => {
            let cap = (*remaining_budget).min(STOP_HOOK_TOOL_OUTPUT_MAX_BYTES);
            WireContentBlock::ToolResult {
                call_id: call_id.clone(),
                content: take_budgeted_text(content, cap, remaining_budget),
                is_error: *is_error,
            }
        }

        ContentBlock::ServerToolUse {
            id, name, input, ..
        } => {
            let cap = (*remaining_budget).min(STOP_HOOK_TOOL_OUTPUT_MAX_BYTES);
            let serialized = input.to_string();
            let budgeted = take_budgeted_text(&serialized, cap, remaining_budget);
            let arguments = serde_json::from_str(&budgeted).unwrap_or(Value::String(budgeted));
            WireContentBlock::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments,
                thought_signature: None,
            }
        }

        ContentBlock::ServerToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            let cap = (*remaining_budget).min(STOP_HOOK_TOOL_OUTPUT_MAX_BYTES);
            let formatted = format_server_tool_result(content, *is_error);
            WireContentBlock::ToolResult {
                call_id: tool_use_id.clone(),
                content: take_budgeted_text(&formatted, cap, remaining_budget),
                is_error: *is_error,
            }
        }
    }
}

fn take_budgeted_text(text: &str, max_bytes: usize, remaining_budget: &mut usize) -> String {
    let out = truncate_utf8_with_suffix(text, max_bytes);
    *remaining_budget = remaining_budget.saturating_sub(out.len());
    out
}

fn truncate_utf8_with_suffix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= STOP_HOOK_TRUNCATED_SUFFIX.len() {
        return text[..text.floor_char_boundary(max_bytes)].to_owned();
    }
    let head_end = text.floor_char_boundary(max_bytes - STOP_HOOK_TRUNCATED_SUFFIX.len());
    format!("{}{STOP_HOOK_TRUNCATED_SUFFIX}", &text[..head_end])
}
