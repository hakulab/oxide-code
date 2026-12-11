//! Tool execution, permission gating, hooks, and skill injection for [`Agent`](super::Agent).

use std::collections::{BTreeMap, HashSet};

use ox_protocol::display::extract_display_summary;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, RunContext, append_system_context};
use crate::hooks::{HookInput, HookOutcome, PermissionDecision};
use crate::message::ContentBlock;
use crate::skills::{LOAD_SKILL_TOOL_NAME, SkillRegistry, format_skill_block};
use crate::tools::{
    LOAD_TOOL_SCHEMAS_NAME, ToolOutput, execute_load_tool_schemas, load_tool_schemas_spec,
};
use crate::{CANCELLED_BY_USER_MESSAGE, cancelled_or_pending};

pub(super) async fn execute_tools(
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    active_deferred_tools: &mut BTreeMap<String, usize>,
    current_turn: usize,
    tool_calls: Vec<(String, String, Value)>,
    last_assistant_message: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<ContentBlock>> {
    let mut tool_results = Vec::with_capacity(tool_calls.len());

    for (id, name, mut arguments) in tool_calls {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            let output = ToolOutput::error(CANCELLED_BY_USER_MESSAGE);
            if !emit_tool_result(ctx, &mut tool_results, id, name, output) {
                return None;
            }
            continue;
        }

        let display_arg = if name == LOAD_TOOL_SCHEMAS_NAME {
            load_tool_schemas_spec().display_arg
        } else {
            ctx.runtime
                .tools
                .get(&name)
                .and_then(|tool| tool.spec().display_arg)
        };
        let summary = extract_display_summary(display_arg.as_deref(), &arguments);

        if ctx
            .tx
            .send(AgentEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                summary,
            })
            .is_err()
        {
            return None;
        }

        let output = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => ToolOutput::error(CANCELLED_BY_USER_MESSAGE),
            output = run_single_tool(
                ctx,
                loaded_skills,
                active_deferred_tools,
                current_turn,
                &name,
                &mut arguments,
                last_assistant_message,
                cancel,
            ) => output,
        };

        if !emit_tool_result(ctx, &mut tool_results, id, name, output) {
            return None;
        }
    }

    Some(tool_results)
}

fn emit_tool_result(
    ctx: &RunContext,
    tool_results: &mut Vec<ContentBlock>,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> bool {
    if ctx
        .tx
        .send(AgentEvent::ToolResult {
            call_id: call_id.clone(),
            name,
            content: output.content.clone(),
            is_error: output.is_error,
            display: output.display,
        })
        .is_err()
    {
        return false;
    }

    tool_results.push(ContentBlock::ToolResult {
        call_id,
        content: output.content,
        is_error: output.is_error,
    });
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards per-turn state from execute_tools"
)]
async fn run_single_tool(
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    active_deferred_tools: &mut BTreeMap<String, usize>,
    current_turn: usize,
    name: &str,
    arguments: &mut Value,
    last_assistant_message: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> ToolOutput {
    let (blocked, pre_context) = run_pre_tool_hooks(ctx, name, arguments).await;
    if let Some(out) = blocked {
        return out;
    }
    if let Some(out) = check_tool_permission(ctx, name, arguments).await {
        return out;
    }

    let injected_skills =
        collect_matching_skills(&ctx.runtime.skills, loaded_skills, name, arguments);

    let mut out = if name == LOAD_TOOL_SCHEMAS_NAME {
        let (out, activated) = execute_load_tool_schemas(arguments, &ctx.runtime.tools);
        for tool_name in activated {
            active_deferred_tools.insert(tool_name, current_turn);
        }
        out
    } else {
        if ctx
            .runtime
            .tools
            .get(name)
            .is_some_and(|tool| tool.spec().deferred)
        {
            active_deferred_tools.insert(name.to_owned(), current_turn);
        }
        let tool_ctx = match cancel {
            Some(token) => ctx.runtime.tool_ctx.clone().with_cancel(token.clone()),
            None => ctx.runtime.tool_ctx.clone(),
        };
        match ctx
            .runtime
            .tools
            .execute(&tool_ctx, name, arguments.clone())
            .await
        {
            Ok(out) => out,
            Err(err) => ToolOutput::error(err.to_string()),
        }
    };
    record_explicit_skill_load(loaded_skills, name, arguments, out.is_error);

    let post_context = if ctx.runtime.hooks.is_empty() {
        None
    } else {
        let post_input = HookInput::post_tool_use(
            &ctx.runtime.tool_ctx.cwd,
            name,
            arguments.clone(),
            &out.content,
            out.is_error,
        )
        .with_session_id(ctx.session_id())
        .with_last_assistant_message(last_assistant_message.map(str::to_owned));
        match ctx.runtime.hooks.run(&post_input).await {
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
    if ctx.runtime.hooks.is_empty() {
        return (None, None);
    }
    let pre_input = HookInput::pre_tool_use(&ctx.runtime.tool_ctx.cwd, name, arguments.clone())
        .with_session_id(ctx.session_id());
    match ctx.runtime.hooks.run(&pre_input).await {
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
    let hook_decision = if ctx.runtime.hooks.is_empty() {
        None
    } else {
        let perm_input = HookInput::permission_request(
            &ctx.runtime.tool_ctx.cwd,
            tool_name,
            arguments.clone(),
            None,
        )
        .with_session_id(ctx.session_id());
        ctx.runtime.hooks.evaluate_permission(&perm_input).await
    };

    let (decision, reason) = match hook_decision {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match decision {
        Some(PermissionDecision::Allow) => return None,
        Some(PermissionDecision::Deny) => return Some(denied_output(reason.as_deref(), false)),
        Some(PermissionDecision::Ask) | None => {}
    }

    let Some(handler) = &ctx.runtime.permission_handler else {
        return (decision == Some(PermissionDecision::Ask))
            .then(|| denied_output(reason.as_deref(), true));
    };

    if decision.is_none() && !handler.handles_unspecified() {
        return None;
    }

    match handler.check(tool_name, arguments, reason.as_deref()).await {
        PermissionDecision::Allow => None,
        PermissionDecision::Deny => Some(denied_output(None, false)),
        PermissionDecision::Ask => Some(denied_output(None, true)),
    }
}

fn denied_output(reason: Option<&str>, approval_required: bool) -> ToolOutput {
    let msg = match (approval_required, reason) {
        (false, Some(r)) => format!("Permission denied: {r}"),
        (false, None) => "Permission denied".to_owned(),
        (true, Some(r)) => format!("Permission denied: approval required ({r})"),
        (true, None) => "Permission denied: approval required".to_owned(),
    };
    ToolOutput::error(msg)
}

pub(super) fn preloaded_skills(skills: &SkillRegistry) -> HashSet<String> {
    skills
        .always_active()
        .into_iter()
        .map(|skill| skill.name.clone())
        .collect()
}

pub(super) fn inject_pinned_skills(
    skills: &SkillRegistry,
    pinned: &[String],
    system: &mut Option<String>,
    loaded_skills: &mut HashSet<String>,
) {
    for raw_name in pinned {
        let name = raw_name.trim();
        if name.is_empty() || loaded_skills.contains(name) {
            continue;
        }
        match skills.load_body(name) {
            Ok(body) => {
                let formatted = format_loaded_skill(name, &body);
                append_system_context(system, &formatted);
                loaded_skills.insert(name.to_owned());
            }
            Err(err) => {
                tracing::warn!(
                    skill = name,
                    error = %err,
                    "skipping missing or unreadable pinned skill"
                );
            }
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
    if tool_name == LOAD_SKILL_TOOL_NAME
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
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn format_loaded_skill(name: &str, body: &str) -> String {
    format_skill_block(name, body.trim_end())
}

fn append_tool_context(content: &mut String, ctx: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(ctx);
}
