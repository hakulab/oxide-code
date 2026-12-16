//! Tool execution, permission gating, hooks, and skill injection for [`Agent`](super::Agent).

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use ox_protocol::display::extract_display_summary;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, RunContext, append_system_context};
use crate::hooks::{HookInput, HookOutcome, PermissionDecision};
use crate::message::ContentBlock;
use crate::permissions::{
    PermissionGateContext, PermissionRequest, SessionMode, evaluate_tool_permission,
    format_permission_denied,
};
use crate::skills::{LOAD_SKILL_TOOL_NAME, SkillRegistry, format_skill_block};
use crate::tools::{
    EXIT_PLAN_MODE_TOOL_NAME, LOAD_TOOL_SCHEMAS_NAME, ToolOutput,
    execute_load_tool_schemas_filtered, exit_plan_mode_spec, load_tool_schemas_spec,
};
use crate::{CANCELLED_BY_USER_MESSAGE, cancelled_or_pending};

struct ToolBatchState<'a> {
    loaded_skills: &'a mut HashSet<String>,
    active_deferred_tools: &'a mut BTreeMap<String, usize>,
    current_turn: usize,
    last_assistant_message: Option<&'a str>,
    cancel: Option<&'a CancellationToken>,
}

pub(super) async fn execute_tools(
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    active_deferred_tools: &mut BTreeMap<String, usize>,
    current_turn: usize,
    tool_calls: Vec<(String, String, Value)>,
    last_assistant_message: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<ContentBlock>> {
    let mut state = ToolBatchState {
        loaded_skills,
        active_deferred_tools,
        current_turn,
        last_assistant_message,
        cancel,
    };
    let mut tool_results = Vec::with_capacity(tool_calls.len());

    for (id, name, mut arguments) in tool_calls {
        if state.cancel.is_some_and(CancellationToken::is_cancelled) {
            let output = ToolOutput::error(CANCELLED_BY_USER_MESSAGE);
            if !emit_tool_result(ctx, &mut tool_results, id, name, output) {
                return None;
            }
            continue;
        }

        let (pre_blocked, pre_context) = if let Some(blocked) = plan_mode_blocked_output(ctx, &name)
        {
            (Some(blocked), None)
        } else {
            tokio::select! {
                biased;
                () = cancelled_or_pending(state.cancel) => {
                    (Some(ToolOutput::error(CANCELLED_BY_USER_MESSAGE)), None)
                }
                outcome = run_pre_tool_hooks(ctx, &name, &mut arguments) => outcome,
            }
        };

        let display_arg = if name == LOAD_TOOL_SCHEMAS_NAME {
            load_tool_schemas_spec().display_arg
        } else if name == EXIT_PLAN_MODE_TOOL_NAME {
            exit_plan_mode_spec().display_arg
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
                summary: summary.clone(),
            })
            .is_err()
        {
            return None;
        }

        let output = if let Some(out) = pre_blocked {
            out
        } else {
            tokio::select! {
                biased;
                () = cancelled_or_pending(state.cancel) => ToolOutput::error(CANCELLED_BY_USER_MESSAGE),
                output = run_single_tool(
                    ctx,
                    &mut state,
                    &id,
                    &name,
                    &arguments,
                    summary.as_deref(),
                    pre_context,
                ) => output,
            }
        };

        if !emit_tool_result(ctx, &mut tool_results, id, name, output) {
            return None;
        }
    }

    Some(tool_results)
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

async fn run_pre_tool_hooks(
    ctx: &RunContext,
    name: &str,
    arguments: &mut Value,
) -> (Option<ToolOutput>, Option<String>) {
    if ctx.runtime.hooks.is_empty() {
        return (None, None);
    }
    let pre_input = HookInput::pre_tool_use(&ctx.runtime.tool_ctx.cwd, name, arguments.clone())
        .with_trusted(ctx.runtime.tool_ctx.trusted)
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

async fn run_single_tool(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_call_id: &str,
    name: &str,
    arguments: &Value,
    summary: Option<&str>,
    pre_context: Option<String>,
) -> ToolOutput {
    if name == EXIT_PLAN_MODE_TOOL_NAME {
        return execute_exit_plan_mode(ctx, tool_call_id, arguments, summary).await;
    }

    let mode = ctx.session_mode();
    if let Some(blocked) = plan_mode_blocked_output(ctx, name) {
        return blocked;
    }

    if let Some(out) = check_tool_permission(ctx, tool_call_id, name, arguments, summary).await {
        return out;
    }

    let injected_skills =
        collect_matching_skills(&ctx.runtime.skills, state.loaded_skills, name, arguments);

    let started = Instant::now();
    let mut out = if name == LOAD_TOOL_SCHEMAS_NAME {
        let (out, activated) = execute_load_tool_schemas_filtered(
            arguments,
            &ctx.runtime.tools,
            mode == SessionMode::Plan,
        );
        for tool_name in activated {
            state
                .active_deferred_tools
                .insert(tool_name, state.current_turn);
        }
        out
    } else {
        if ctx
            .runtime
            .tools
            .get(name)
            .is_some_and(|tool| tool.spec().deferred)
        {
            state
                .active_deferred_tools
                .insert(name.to_owned(), state.current_turn);
        }
        let tool_ctx = match state.cancel {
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
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    record_explicit_skill_load(state.loaded_skills, name, arguments, out.is_error);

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
        .with_trusted(ctx.runtime.tool_ctx.trusted)
        .with_session_id(ctx.session_id())
        .with_last_assistant_message(state.last_assistant_message.map(str::to_owned))
        .with_duration_ms(duration_ms);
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

fn plan_mode_blocked_output(ctx: &RunContext, name: &str) -> Option<ToolOutput> {
    if ctx.session_mode() != SessionMode::Plan
        || name == EXIT_PLAN_MODE_TOOL_NAME
        || name == LOAD_TOOL_SCHEMAS_NAME
    {
        return None;
    }
    let is_read_only = ctx
        .runtime
        .tools
        .get(name)
        .is_some_and(|tool| tool.spec().read_only);
    if is_read_only {
        return None;
    }
    Some(ToolOutput::error(format!(
        "Tool `{name}` is disabled in Plan mode (read-only tools only). Call `{EXIT_PLAN_MODE_TOOL_NAME}` to request leaving Plan mode."
    )))
}

async fn execute_exit_plan_mode(
    ctx: &RunContext,
    tool_call_id: &str,
    arguments: &Value,
    summary: Option<&str>,
) -> ToolOutput {
    if !ctx.is_root_agent() {
        return ToolOutput::error(format!(
            "`{EXIT_PLAN_MODE_TOOL_NAME}` is only available to the root agent."
        ));
    }

    if ctx.session_mode() != SessionMode::Plan {
        return ToolOutput::error(format!(
            "`{EXIT_PLAN_MODE_TOOL_NAME}` is only available while in Plan mode."
        ));
    }

    // Mode transitions are strictly human-only: consult the interactive PermissionHandler directly
    // (never auto-approve via PermissionRequest hooks) and fail closed when no handler is attached.
    let Some(handler) = ctx.runtime.permission_handler.as_deref() else {
        return ToolOutput::error(
            "Cannot exit Plan mode: interactive user confirmation is required.",
        );
    };

    let request = PermissionRequest::new(EXIT_PLAN_MODE_TOOL_NAME, arguments)
        .with_tool_call_id(Some(tool_call_id))
        .with_summary(summary)
        .with_read_only(Some(true))
        .with_reason(Some(
            "Exit Plan mode and switch to Auto mode to enable mutating tools?",
        ));

    match handler.check(&request).await {
        PermissionDecision::Allow => {
            if ctx.session_mode() == SessionMode::Plan {
                ctx.set_session_mode(SessionMode::Auto);
                _ = ctx
                    .tx
                    .send(AgentEvent::SessionModeChanged(SessionMode::Auto));
            }
            let current = ctx.session_mode().display_name();
            ToolOutput::ok(format!(
                "Exited Plan mode. Session mode is now {current}; mutating tools are enabled."
            ))
        }

        PermissionDecision::Deny | PermissionDecision::Ask => ToolOutput::error(
            "User declined to exit Plan mode. Remain in Plan mode and continue planning or wait for user feedback.",
        ),
    }
}

async fn check_tool_permission(
    ctx: &RunContext,
    tool_call_id: &str,
    tool_name: &str,
    arguments: &Value,
    summary: Option<&str>,
) -> Option<ToolOutput> {
    let session_id = ctx.session_id();
    let gate_ctx = PermissionGateContext {
        cwd: &ctx.runtime.tool_ctx.cwd,
        trusted: ctx.runtime.tool_ctx.trusted,
        session_id: session_id.as_deref(),
        session_mode: ctx.session_mode(),
        hooks: &ctx.runtime.hooks,
        handler: ctx.runtime.permission_handler.as_deref(),
    };
    let read_only = if tool_name == LOAD_TOOL_SCHEMAS_NAME {
        Some(true)
    } else {
        ctx.runtime
            .tools
            .get(tool_name)
            .map(|tool| tool.spec().read_only)
    };
    let request = PermissionRequest::new(tool_name, arguments)
        .with_tool_call_id(Some(tool_call_id))
        .with_summary(summary)
        .with_read_only(read_only);
    let outcome = evaluate_tool_permission(&gate_ctx, &request).await;
    match outcome.decision {
        PermissionDecision::Allow => None,
        decision @ (PermissionDecision::Deny | PermissionDecision::Ask) => Some(ToolOutput::error(
            format_permission_denied(decision, outcome.reason.as_deref()),
        )),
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
