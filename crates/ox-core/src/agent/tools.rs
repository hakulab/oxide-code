//! Tool execution, permission gating, hooks, and skill injection for [`Agent`](super::Agent).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::sync::mpsc::WeakUnboundedSender;
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, DetachHandle, RunContext, append_system_context};
use crate::hooks::{HookEvent, HookInput, HookOutcome, PermissionDecision};
use crate::mailbox::SEND_MESSAGE_TOOL_NAME;
use crate::message::{ContentBlock, ToolSpec};
use crate::permissions::{
    PermissionGateContext, PermissionRequest, PreToolUseDecision, SessionMode,
    evaluate_pre_tool_use, evaluate_tool_permission, format_permission_denied,
    format_plan_mode_tool_disabled,
};
use crate::session::cleanup_staged_file_snapshots;
use crate::skills::{LOAD_SKILL_TOOL_NAME, SkillRegistry, format_skill_block};
use crate::tools::{
    EXIT_PLAN_MODE_TOOL_NAME, LOAD_TOOL_SCHEMAS_NAME, Tool, ToolContext, ToolError, ToolOutput,
    ToolProgressSink, execute_load_tool_schemas_filtered, exit_plan_mode_spec,
    load_tool_schemas_spec,
};
use crate::{CANCELLED_BY_USER_MESSAGE, cancelled_or_pending};

struct ProgressGuard(Arc<Mutex<Option<WeakUnboundedSender<AgentEvent>>>>);

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        *lock_unpoisoned(&self.0) = None;
    }
}

struct PreparedToolCall<'a> {
    id: &'a str,
    name: &'a str,
    tool: Option<Arc<dyn Tool>>,
    spec: Option<ToolSpec>,
}

impl<'a> PreparedToolCall<'a> {
    fn resolve(ctx: &RunContext, id: &'a str, name: &'a str) -> Self {
        let (tool, spec) = if name == LOAD_TOOL_SCHEMAS_NAME {
            (None, Some(load_tool_schemas_spec()))
        } else if name == EXIT_PLAN_MODE_TOOL_NAME {
            (None, Some(exit_plan_mode_spec()))
        } else if let Some((tool, spec)) = ctx.runtime.tools.get_with_spec(name) {
            (Some(tool), Some(spec))
        } else {
            (None, None)
        };
        Self {
            id,
            name,
            tool,
            spec,
        }
    }

    fn read_only(&self) -> Option<bool> {
        self.spec.as_ref().map(|spec| spec.read_only)
    }

    fn is_deferred(&self) -> bool {
        self.spec.as_ref().is_some_and(|spec| spec.deferred)
    }

    fn display_summary(&self, arguments: &Value) -> Option<String> {
        let display_arg = self
            .spec
            .as_ref()
            .and_then(|spec| spec.display_arg.as_deref());
        ox_protocol::display::extract_display_summary(display_arg, arguments)
    }
}

struct ToolBatchState<'a> {
    loaded_skills: &'a mut HashSet<String>,
    batch_loaded_skills: Vec<String>,
    active_deferred_tools: &'a mut BTreeMap<String, usize>,
    current_turn: usize,
    last_assistant_message: Option<&'a str>,
    cancel: Option<&'a CancellationToken>,
    detach: Option<&'a DetachHandle>,
}

impl ToolBatchState<'_> {
    fn record_loaded_skill(&mut self, name: String) {
        self.loaded_skills.insert(name.clone());
        if !self.batch_loaded_skills.contains(&name) {
            self.batch_loaded_skills.push(name);
        }
    }
}

pub(super) struct ToolBatchParams<'a> {
    pub(super) loaded_skills: &'a mut HashSet<String>,
    pub(super) active_deferred_tools: &'a mut BTreeMap<String, usize>,
    pub(super) current_turn: usize,
    pub(super) tool_calls: Vec<(String, String, Value)>,
    pub(super) last_assistant_message: Option<&'a str>,
    pub(super) cancel: Option<&'a CancellationToken>,
    pub(super) detach: Option<&'a DetachHandle>,
}

pub(super) async fn execute_tools(
    ctx: &RunContext,
    params: ToolBatchParams<'_>,
) -> Option<(Vec<ContentBlock>, Vec<String>)> {
    let ToolBatchParams {
        loaded_skills,
        active_deferred_tools,
        current_turn,
        tool_calls,
        last_assistant_message,
        cancel,
        detach,
    } = params;
    let mut state = ToolBatchState {
        loaded_skills,
        batch_loaded_skills: Vec::new(),
        active_deferred_tools,
        current_turn,
        last_assistant_message,
        cancel,
        detach,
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

        let mut call = PreparedToolCall::resolve(ctx, &id, &name);

        let plan_blocked = plan_mode_blocked_output(ctx, call.name, call.read_only());
        let ran_pre_tool_hooks =
            plan_blocked.is_none() && ctx.runtime.hooks.has_hooks_for(HookEvent::PreToolUse);
        let (pre_blocked, pre_context) = if let Some(blocked) = plan_blocked {
            (Some(blocked), None)
        } else if ran_pre_tool_hooks {
            tokio::select! {
                biased;
                () = cancelled_or_pending(state.cancel) => {
                    (Some(ToolOutput::error(CANCELLED_BY_USER_MESSAGE)), None)
                }
                outcome = run_pre_tool_hooks(ctx, call.name, &mut arguments, call.read_only()) => outcome,
            }
        } else {
            (None, None)
        };

        if ran_pre_tool_hooks && pre_blocked.is_none() {
            call = PreparedToolCall::resolve(ctx, &id, &name);
        }

        let summary = call.display_summary(&arguments);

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
                    &call,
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

    Some((tool_results, state.batch_loaded_skills))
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
    preloaded: &HashSet<String>,
) -> Vec<String> {
    let mut injected = Vec::new();
    for raw_name in pinned {
        let name = raw_name.trim();
        if name.is_empty() || preloaded.contains(name) || injected.iter().any(|seen| seen == name) {
            continue;
        }
        match skills.load_body(name) {
            Ok(body) => {
                let formatted = format_loaded_skill(name, &body);
                append_system_context(system, &formatted);
                injected.push(name.to_owned());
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
    injected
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
    read_only: Option<bool>,
) -> (Option<ToolOutput>, Option<String>) {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::PreToolUse) {
        return (None, None);
    }
    let session_id = ctx.session_id();
    let gate_ctx = PermissionGateContext {
        cwd: &ctx.runtime.tool_ctx.cwd,
        trusted: ctx.runtime.tool_ctx.trusted,
        session_id: session_id.as_deref(),
        session_mode: ctx.session_mode(),
        hooks: &ctx.runtime.hooks,
        handler: ctx.runtime.permission_handler.as_deref(),
    };
    match evaluate_pre_tool_use(&gate_ctx, name, arguments, read_only).await {
        PreToolUseDecision::Block { message } => (Some(ToolOutput::error(message)), None),
        PreToolUseDecision::Allow { system_message } => (None, system_message),
    }
}

async fn run_single_tool(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    call: &PreparedToolCall<'_>,
    arguments: &Value,
    summary: Option<&str>,
    pre_context: Option<String>,
) -> ToolOutput {
    let tool_call_id = call.id;
    let name = call.name;
    if name == EXIT_PLAN_MODE_TOOL_NAME {
        return execute_exit_plan_mode(ctx, tool_call_id, arguments, summary).await;
    }

    let mode = ctx.session_mode();
    let read_only = call.read_only();
    if let Some(blocked) = plan_mode_blocked_output(ctx, name, read_only) {
        return blocked;
    }

    if let Some(out) =
        check_tool_permission(ctx, tool_call_id, name, arguments, summary, read_only).await
    {
        return out;
    }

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
        if call.is_deferred() {
            state
                .active_deferred_tools
                .insert(name.to_owned(), state.current_turn);
        }
        let tool_ctx = match state.cancel {
            Some(token) => ctx.runtime.tool_ctx.clone().with_cancel(token.clone()),
            None => ctx.runtime.tool_ctx.clone(),
        };
        let result = match &call.tool {
            Some(tool) => {
                execute_registered_tool(
                    ctx,
                    tool.as_ref(),
                    tool_ctx,
                    state.detach,
                    tool_call_id,
                    name,
                    arguments.clone(),
                )
                .await
            }
            None => Err(ToolError::NotFound(name.to_owned())),
        };
        let mut out = match result {
            Ok(out) => out,
            Err(err) => ToolOutput::error(err.to_string()),
        };
        ingest_and_cleanup_file_snapshots(ctx, tool_call_id, &mut out).await;
        out
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let post_context = run_post_tool_hooks(
        ctx,
        state.last_assistant_message,
        name,
        arguments,
        &out,
        read_only,
        duration_ms,
    )
    .await;

    record_explicit_skill_load(state, name, arguments, &mut out);
    if let Some(pre) = pre_context {
        append_tool_context(&mut out.content, &pre);
    }
    if let Some(post) = post_context {
        append_tool_context(&mut out.content, &post);
    }
    if !out.is_error {
        append_matching_skills(
            &ctx.runtime.skills,
            &ctx.runtime.tool_ctx.cwd,
            state,
            name,
            arguments,
            &mut out.content,
        );
    }
    out
}

async fn run_post_tool_hooks(
    ctx: &RunContext,
    name: &str,
    arguments: &Value,
    out: &ToolOutput,
    read_only: Option<bool>,
    last_assistant_message: Option<&str>,
    duration_ms: u64,
) -> Option<String> {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::PostToolUse) {
        return None;
    }
    let post_input = HookInput::post_tool_use(
        &ctx.runtime.tool_ctx.cwd,
        name,
        arguments.clone(),
        &out.content,
        out.is_error,
    )
    .with_trusted(ctx.runtime.tool_ctx.trusted)
    .with_session_id(ctx.session_id())
    .with_session_mode(ctx.session_mode())
    .with_tool_read_only(read_only)
    .with_last_assistant_message(last_assistant_message.map(str::to_owned))
    .with_duration_ms(duration_ms);
    match ctx.runtime.hooks.run(&post_input).await {
        HookOutcome::Allow { system_message, .. } => system_message,
        HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
    }
}

fn plan_mode_blocked_output(
    ctx: &RunContext,
    name: &str,
    read_only: Option<bool>,
) -> Option<ToolOutput> {
    if ctx.session_mode() != SessionMode::Plan
        || name == EXIT_PLAN_MODE_TOOL_NAME
        || name == LOAD_TOOL_SCHEMAS_NAME
        || (name == SEND_MESSAGE_TOOL_NAME && ctx.is_teammate())
        || read_only == Some(true)
    {
        return None;
    }
    Some(ToolOutput::error(format_plan_mode_tool_disabled(
        name, true,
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

    // Mode transitions are strictly human-only: bypass PermissionRequest hooks and consult the
    // interactive PermissionHandler directly.
    let Some(handler) = ctx.runtime.permission_handler.as_deref() else {
        return ToolOutput::error(
            "Cannot exit Plan mode: interactive user confirmation is required.",
        );
    };

    let target_mode =
        SessionMode::default_for_classifier(ctx.runtime.hooks.has_permission_classifier());
    let prompt_reason = format!(
        "Exit Plan mode and switch to {} mode to enable mutating tools?",
        target_mode.display_name()
    );
    let request = PermissionRequest::new(EXIT_PLAN_MODE_TOOL_NAME, arguments)
        .with_tool_call_id(Some(tool_call_id))
        .with_summary(summary)
        .with_read_only(Some(true))
        .with_reason(Some(&prompt_reason));

    match handler.check(&request).await {
        PermissionDecision::Allow => {
            if ctx.session_mode() == SessionMode::Plan {
                ctx.set_session_mode(target_mode);
                _ = ctx.tx.send(AgentEvent::SessionModeChanged(target_mode));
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
    read_only: Option<bool>,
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

async fn execute_registered_tool(
    ctx: &RunContext,
    tool: &dyn Tool,
    tool_ctx: ToolContext,
    detach: Option<&DetachHandle>,
    tool_call_id: &str,
    name: &str,
    arguments: Value,
) -> Result<ToolOutput, ToolError> {
    // Hold a weak sender inside a mutex so a retained sink cannot keep the agent stream open and
    // ProgressGuard::drop strictly serializes against late sends from background workers.
    let sender = Arc::new(Mutex::new(Some(ctx.tx.downgrade())));
    let _progress_guard = ProgressGuard(Arc::clone(&sender));
    let call_id = tool_call_id.to_owned();
    let tool_name = name.to_owned();
    let progress_sink = ToolProgressSink::new(move |raw_detail| {
        let guard = lock_unpoisoned(&sender);
        let Some(tx) = guard.as_ref().and_then(WeakUnboundedSender::upgrade) else {
            return;
        };
        let Some(detail) = ox_protocol::display::sanitize_single_line(raw_detail) else {
            return;
        };
        _ = tx.send(AgentEvent::ToolProgress {
            call_id: call_id.clone(),
            name: tool_name.clone(),
            detail,
        });
    });
    let mut tool_ctx = tool_ctx.with_progress(progress_sink);
    let _detach_guard = if tool.supports_background()
        && let Some(handle) = detach
    {
        let detach_token = CancellationToken::new();
        let guard = handle.arm(detach_token.clone());
        tool_ctx = tool_ctx.with_detach(detach_token);
        Some(guard)
    } else {
        None
    };
    tool.execute(&tool_ctx, arguments).await
}

async fn ingest_and_cleanup_file_snapshots(
    ctx: &RunContext,
    tool_call_id: &str,
    out: &mut ToolOutput,
) {
    let file_changes = std::mem::take(&mut out.file_changes);
    if file_changes.is_empty() {
        return;
    }
    let ingest_session = if out.is_error {
        None
    } else {
        ctx.runtime
            .session
            .as_ref()
            .map(|(store, id)| (Arc::clone(store), id.clone()))
    };
    let call_id = tool_call_id.to_owned();
    _ = tokio::task::spawn_blocking(move || {
        if let Some((store, session_id)) = ingest_session {
            let guard = lock_unpoisoned(&store);
            if let Err(err) = guard.record_file_snapshots(&session_id, &call_id, &file_changes) {
                tracing::warn!(
                    session_id = %session_id,
                    tool_call_id = %call_id,
                    error = %err,
                    "failed to ingest pre-edit file snapshots"
                );
            }
        }
        cleanup_staged_file_snapshots(&file_changes);
    })
    .await;
}

async fn run_post_tool_hooks(
    ctx: &RunContext,
    last_assistant_message: Option<&str>,
    name: &str,
    arguments: &Value,
    out: &ToolOutput,
    read_only: Option<bool>,
    duration_ms: u64,
) -> Option<String> {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::PostToolUse) {
        return None;
    }
    let post_input = HookInput::post_tool_use(
        &ctx.runtime.tool_ctx.cwd,
        name,
        arguments.clone(),
        &out.content,
        out.is_error,
    )
    .with_trusted(ctx.runtime.tool_ctx.trusted)
    .with_session_id(ctx.session_id())
    .with_session_mode(ctx.session_mode())
    .with_tool_read_only(read_only)
    .with_last_assistant_message(last_assistant_message.map(str::to_owned))
    .with_duration_ms(duration_ms);
    match ctx.runtime.hooks.run(&post_input).await {
        HookOutcome::Allow { system_message, .. } => system_message,
        HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
    }
}

fn record_explicit_skill_load(
    state: &mut ToolBatchState<'_>,
    tool_name: &str,
    arguments: &Value,
    output: &mut ToolOutput,
) {
    if tool_name == LOAD_SKILL_TOOL_NAME
        && !output.is_error
        && let Some(loaded_name) = arguments
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        state.record_loaded_skill(loaded_name.to_owned());
        // Hooks can redirect a load. Preserve the effective name without changing signed calls.
        output.content = format_skill_block(loaded_name, &output.content);
    }
}

fn append_matching_skills(
    skills: &SkillRegistry,
    cwd: &Path,
    state: &mut ToolBatchState<'_>,
    tool_name: &str,
    arguments: &Value,
    content: &mut String,
) {
    if skills.is_empty() {
        return;
    }

    let file_path = extract_file_path(arguments, cwd);
    for skill in skills.matching_skills(tool_name, file_path) {
        if state.loaded_skills.contains(&skill.name) {
            continue;
        }
        if let Ok(body) = skills.load_body(&skill.name) {
            state.record_loaded_skill(skill.name.clone());
            append_tool_context(content, &format_loaded_skill(&skill.name, &body));
        }
    }
}

fn extract_file_path<'a>(arguments: &'a Value, cwd: &Path) -> Option<&'a str> {
    let raw = arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    (!is_directory_path(raw, cwd)).then_some(raw)
}

fn is_directory_path(raw: &str, cwd: &Path) -> bool {
    let path = Path::new(raw);
    raw.ends_with(['/', '\\'])
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || path.file_name().is_none()
        || cwd.join(path).is_dir()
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
