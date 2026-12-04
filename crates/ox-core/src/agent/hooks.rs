//! Session and turn lifecycle hook helpers for [`Agent`](super::Agent).

use crate::hooks::{HookInput, HookOutcome};
use crate::message::{ContentBlock, Message, Role};

use super::{AgentConfig, AgentEvent, RunContext, append_system_context};

pub(super) async fn run_session_start_hooks(
    ctx: &RunContext,
    config: &mut AgentConfig,
    messages: &mut [Message],
) -> bool {
    if ctx.runtime.hooks.is_empty() {
        return true;
    }

    if let HookOutcome::Allow {
        system_message: Some(msg),
        ..
    } = ctx
        .runtime
        .hooks
        .run(&HookInput::session_start(&ctx.runtime.tool_ctx.cwd))
        .await
    {
        append_system_context(&mut config.system, &msg);
    }

    if let Some(prompt) = last_user_prompt(messages) {
        match ctx
            .runtime
            .hooks
            .run(&HookInput::user_prompt_submit(
                &ctx.runtime.tool_ctx.cwd,
                prompt,
            ))
            .await
        {
            HookOutcome::Block { reason } => {
                _ = ctx
                    .runtime
                    .hooks
                    .run(&HookInput::session_end(&ctx.runtime.tool_ctx.cwd))
                    .await;
                _ = ctx
                    .tx
                    .send(AgentEvent::Error(format!("Blocked by hook: {reason}")));
                return false;
            }

            HookOutcome::Allow {
                system_message: Some(msg),
                ..
            } => {
                if let Some(user_msg) = messages.iter_mut().rev().find(|m| m.role == Role::User) {
                    user_msg.content.push(ContentBlock::Text { text: msg });
                }
            }

            HookOutcome::Allow {
                system_message: None,
                ..
            }
            | HookOutcome::Error { .. } => {}
        }
    }

    true
}

pub(super) async fn run_turn_end_hook(ctx: &RunContext, turn: usize) {
    if !ctx.runtime.hooks.is_empty() {
        _ = ctx
            .runtime
            .hooks
            .run(&HookInput::turn_end(&ctx.runtime.tool_ctx.cwd, turn))
            .await;
    }
}

pub(super) async fn run_session_end_hook(ctx: &RunContext) {
    if !ctx.runtime.hooks.is_empty() {
        _ = ctx
            .runtime
            .hooks
            .run(&HookInput::session_end(&ctx.runtime.tool_ctx.cwd))
            .await;
    }
}

pub(super) async fn finish_run_hooks(ctx: &RunContext) {
    if !ctx.runtime.hooks.is_empty() {
        _ = ctx
            .runtime
            .hooks
            .run(&HookInput::stop(&ctx.runtime.tool_ctx.cwd))
            .await;
        _ = ctx
            .runtime
            .hooks
            .run(&HookInput::session_end(&ctx.runtime.tool_ctx.cwd))
            .await;
    }
}

fn last_user_prompt(messages: &[Message]) -> Option<String> {
    let user_msg = messages.iter().rev().find(|m| m.role == Role::User)?;
    let parts: Vec<&str> = user_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}
