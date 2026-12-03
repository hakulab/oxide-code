//! Tool execution, permission gating, hooks, and skill injection for [`Agent`](super::Agent).

use std::collections::HashSet;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::steering::cancelled_or_pending;
use super::{AgentEvent, RunContext, append_system_context};
use crate::hooks::{HookInput, HookOutcome, PermissionDecision};
use crate::message::ContentBlock;
use crate::skills::SkillRegistry;
use crate::tools::ToolOutput;

pub(super) async fn execute_tools(
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    tool_calls: Vec<(String, String, Value)>,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<ContentBlock>> {
    const CANCELLED_MESSAGE: &str = "Cancelled by user interrupt";

    let mut tool_results = Vec::with_capacity(tool_calls.len());

    for (id, name, mut arguments) in tool_calls {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            if ctx
                .tx
                .send(AgentEvent::ToolResult {
                    call_id: id.clone(),
                    name,
                    content: CANCELLED_MESSAGE.into(),
                    is_error: true,
                })
                .is_err()
            {
                return None;
            }
            tool_results.push(ContentBlock::ToolResult {
                call_id: id,
                content: CANCELLED_MESSAGE.into(),
                is_error: true,
            });
            continue;
        }

        if ctx
            .tx
            .send(AgentEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            })
            .is_err()
        {
            return None;
        }

        let output = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => ToolOutput::error(CANCELLED_MESSAGE),
            output = run_single_tool(ctx, loaded_skills, &name, &mut arguments) => output,
        };

        if ctx
            .tx
            .send(AgentEvent::ToolResult {
                call_id: id.clone(),
                name,
                content: output.content.clone(),
                is_error: output.is_error,
            })
            .is_err()
        {
            return None;
        }

        tool_results.push(ContentBlock::ToolResult {
            call_id: id,
            content: output.content,
            is_error: output.is_error,
        });
    }

    Some(tool_results)
}

async fn run_single_tool(
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    name: &str,
    arguments: &mut Value,
) -> ToolOutput {
    let (blocked, pre_context) = run_pre_tool_hooks(ctx, name, arguments).await;
    let blocked = match blocked {
        Some(out) => Some(out),
        None => check_tool_permission(ctx, name, arguments).await,
    };

    if let Some(out) = blocked {
        return out;
    }

    let injected_skills = collect_matching_skills(&ctx.skills, loaded_skills, name, arguments);

    let mut out = match ctx
        .tools
        .execute(&ctx.tool_ctx, name, arguments.clone())
        .await
    {
        Ok(out) => out,
        Err(err) => ToolOutput::error(err.to_string()),
    };
    record_explicit_skill_load(loaded_skills, name, arguments, out.is_error);

    let post_context = if ctx.hooks.is_empty() {
        None
    } else {
        let post_input = HookInput::post_tool_use(
            &ctx.tool_ctx.cwd,
            name,
            arguments.clone(),
            &out.content,
            out.is_error,
        );
        match ctx.hooks.run(&post_input).await {
            HookOutcome::Allow { system_message, .. } => system_message,
            HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
        }
    };

    if let Some(pre) = pre_context {
        append_tool_context(&mut out.content, &pre);
    }
    if let Some(post) = post_context {
        append_tool_context(&mut out.content, &post);
    }
    for skill_ctx in injected_skills {
        append_tool_context(&mut out.content, &skill_ctx);
    }
    out
}

async fn run_pre_tool_hooks(
    ctx: &RunContext,
    name: &str,
    arguments: &mut Value,
) -> (Option<ToolOutput>, Option<String>) {
    if ctx.hooks.is_empty() {
        return (None, None);
    }
    let pre_input = HookInput::pre_tool_use(&ctx.tool_ctx.cwd, name, arguments.clone());
    match ctx.hooks.run(&pre_input).await {
        HookOutcome::Block { reason } => (
            Some(ToolOutput::error(format!("Blocked by hook: {reason}"))),
            None,
        ),

        HookOutcome::Allow {
            system_message,
            updated_input,
        } => {
            if let Some(updated) = updated_input {
                *arguments = updated;
            }
            (None, system_message)
        }

        HookOutcome::Error { .. } => (None, None),
    }
}

async fn check_tool_permission(
    ctx: &RunContext,
    tool_name: &str,
    arguments: &Value,
) -> Option<ToolOutput> {
    let hook_decision = if ctx.hooks.is_empty() {
        None
    } else {
        let perm_input =
            HookInput::permission_request(&ctx.tool_ctx.cwd, tool_name, arguments.clone(), None);
        ctx.hooks.evaluate_permission(&perm_input).await
    };

    let (decision, reason) = match hook_decision {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match decision {
        Some(PermissionDecision::Allow) => None,

        Some(PermissionDecision::Deny) => {
            let msg = match reason {
                Some(r) => format!("Permission denied: {r}"),
                None => "Permission denied".to_owned(),
            };
            Some(ToolOutput::error(msg))
        }

        Some(PermissionDecision::Ask) | None => {
            let Some(handler) = &ctx.permission_handler else {
                if decision == Some(PermissionDecision::Ask) {
                    let msg = match reason {
                        Some(r) => format!("Permission denied: approval required ({r})"),
                        None => "Permission denied: approval required".to_owned(),
                    };
                    return Some(ToolOutput::error(msg));
                }
                return None;
            };
            match handler.check(tool_name, arguments, reason.as_deref()).await {
                PermissionDecision::Allow => None,
                PermissionDecision::Deny => Some(ToolOutput::error("Permission denied")),
                PermissionDecision::Ask => {
                    Some(ToolOutput::error("Permission denied: approval required"))
                }
            }
        }
    }
}

pub(super) fn inject_always_active_skills(
    skills: &SkillRegistry,
    system: &mut Option<String>,
    loaded_skills: &mut HashSet<String>,
) {
    for skill in skills.always_active() {
        if let Ok(body) = skills.load_body(&skill.name) {
            let formatted = format_loaded_skill(&skill.name, &body);
            append_system_context(system, &formatted);
            loaded_skills.insert(skill.name.clone());
        }
    }
}

fn collect_matching_skills(
    skills: &SkillRegistry,
    loaded_skills: &mut HashSet<String>,
    tool_name: &str,
    arguments: &Value,
) -> Vec<String> {
    if skills.is_empty() {
        return Vec::new();
    }

    let file_path = extract_file_path(arguments);
    let mut injected = Vec::new();
    for skill in skills.matching_skills(tool_name, file_path) {
        if loaded_skills.contains(&skill.name) {
            continue;
        }
        if let Ok(body) = skills.load_body(&skill.name) {
            loaded_skills.insert(skill.name.clone());
            injected.push(format_loaded_skill(&skill.name, &body));
        }
    }
    injected
}

fn record_explicit_skill_load(
    loaded_skills: &mut HashSet<String>,
    tool_name: &str,
    arguments: &Value,
    is_error: bool,
) {
    if tool_name == "load_skill"
        && !is_error
        && let Some(loaded_name) = arguments
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        loaded_skills.insert(loaded_name.to_owned());
    }
}

fn extract_file_path(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| arguments.get("file_path").and_then(Value::as_str))
}

fn format_loaded_skill(name: &str, body: &str) -> String {
    format!("<skill name=\"{name}\">\n{}\n</skill>", body.trim_end())
}

fn append_tool_context(content: &mut String, ctx: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(ctx);
}
