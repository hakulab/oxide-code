//! Tool execution, permission gating, hooks, and skill injection for [`Agent`](super::Agent).

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::StreamExt as _;
use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::sync::mpsc::WeakUnboundedSender;
use tokio_util::sync::CancellationToken;

use super::tool_output::cap_tool_output;
use super::{AgentEvent, CachedPinnedSkills, DetachHandle, RunContext, append_system_context};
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

const MAX_PARALLEL_TOOL_CALLS: usize = 8;

struct ProgressGuard(Arc<Mutex<Option<WeakUnboundedSender<AgentEvent>>>>);

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        *lock_unpoisoned(&self.0) = None;
    }
}

struct PreparedToolCall {
    id: String,
    name: String,
    tool: Option<Arc<dyn Tool>>,
    spec: Option<ToolSpec>,
}

impl PreparedToolCall {
    fn resolve(ctx: &RunContext, id: String, name: String) -> Self {
        let (tool, spec) = if name == LOAD_TOOL_SCHEMAS_NAME {
            (None, Some(load_tool_schemas_spec()))
        } else if name == EXIT_PLAN_MODE_TOOL_NAME {
            (None, Some(exit_plan_mode_spec()))
        } else if let Some((tool, spec)) = ctx.runtime.tools.get_with_spec(&name) {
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

    fn is_parallel_safe(&self, arguments: &Value) -> bool {
        if let (Some(tool), Some(spec)) = (&self.tool, &self.spec) {
            return tool.is_parallel_safe(spec, arguments);
        }
        self.spec.as_ref().is_some_and(|spec| spec.parallel_safe)
    }

    fn display_summary(&self, arguments: &Value) -> Option<String> {
        if let (Some(tool), Some(spec)) = (&self.tool, &self.spec) {
            return tool.display_summary(spec, arguments);
        }
        let display_arg = self
            .spec
            .as_ref()
            .and_then(|spec| spec.display_arg.as_deref());
        ox_protocol::display::extract_display_summary(display_arg, arguments)
    }
}

struct ReadyCall {
    idx: usize,
    call: PreparedToolCall,
    arguments: Value,
    pre_context: Option<String>,
}

struct CompletedCall {
    idx: usize,
    call: PreparedToolCall,
    arguments: Value,
    pre_context: Option<String>,
    output: ToolOutput,
    activated_deferred: Vec<String>,
    duration_ms: u64,
}

struct DowngradedCall {
    call: PreparedToolCall,
    arguments: Value,
    pre_context: Option<String>,
}

struct WavePreFlight {
    slots: Vec<Option<ContentBlock>>,
    ready_calls: Vec<ReadyCall>,
    downgraded: Option<DowngradedCall>,
    closed: bool,
}

struct ToolBatchState<'a> {
    loaded_skills: &'a mut HashSet<String>,
    batch_loaded_skills: Vec<String>,
    last_assistant_message: Option<&'a str>,
    user_prompt: Option<&'a str>,
    model: Option<&'a str>,
    provider: Option<&'a str>,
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
    pub(super) tool_calls: Vec<(String, String, Value)>,
    pub(super) last_assistant_message: Option<&'a str>,
    pub(super) user_prompt: Option<&'a str>,
    pub(super) model: Option<&'a str>,
    pub(super) provider: Option<&'a str>,
    pub(super) cancel: Option<&'a CancellationToken>,
    pub(super) detach: Option<&'a DetachHandle>,
}

pub(super) struct ToolBatchResult {
    pub(super) tool_results: Vec<ContentBlock>,
    pub(super) batch_loaded_skills: Vec<String>,
    pub(super) closed: bool,
}

pub(super) async fn execute_tools(
    ctx: &RunContext,
    params: ToolBatchParams<'_>,
) -> ToolBatchResult {
    let ToolBatchParams {
        loaded_skills,
        tool_calls,
        last_assistant_message,
        user_prompt,
        model,
        provider,
        cancel,
        detach,
    } = params;
    let mut state = ToolBatchState {
        loaded_skills,
        batch_loaded_skills: Vec::new(),
        last_assistant_message,
        user_prompt,
        model,
        provider,
        cancel,
        detach,
    };
    let mut tool_results = Vec::with_capacity(tool_calls.len());
    let mut pending: VecDeque<(String, String, Value)> = tool_calls.into();

    while !pending.is_empty() {
        if state.cancel.is_some_and(CancellationToken::is_cancelled) {
            let Some((id, name, _)) = pending.pop_front() else {
                break;
            };
            let output = ToolOutput::error(CANCELLED_BY_USER_MESSAGE);
            if !emit_tool_result(ctx, &mut tool_results, id, name, output) {
                return ToolBatchResult {
                    tool_results,
                    batch_loaded_skills: state.batch_loaded_skills,
                    closed: true,
                };
            }
            continue;
        }

        let is_parallel_wave = pending.len() >= 2
            && is_call_parallel_safe(ctx, &pending[0].1, &pending[0].2)
            && is_call_parallel_safe(ctx, &pending[1].1, &pending[1].2);

        let keep_open = if is_parallel_wave {
            let mut wave = Vec::with_capacity(pending.len());
            while pending
                .front()
                .is_some_and(|(_, name, args)| is_call_parallel_safe(ctx, name, args))
            {
                if let Some(call) = pending.pop_front() {
                    wave.push(call);
                }
            }
            execute_parallel_wave(ctx, &mut state, &mut tool_results, &mut pending, wave).await
        } else {
            let Some((id, name, arguments)) = pending.pop_front() else {
                break;
            };
            execute_sequential_call(ctx, &mut state, &mut tool_results, id, name, arguments).await
        };

        if !keep_open {
            return ToolBatchResult {
                tool_results,
                batch_loaded_skills: state.batch_loaded_skills,
                closed: true,
            };
        }
    }

    ToolBatchResult {
        tool_results,
        batch_loaded_skills: state.batch_loaded_skills,
        closed: false,
    }
}

pub(super) fn preloaded_skills(skills: &SkillRegistry) -> HashSet<String> {
    skills
        .always_active()
        .into_iter()
        .map(|skill| skill.name.clone())
        .collect()
}

pub(super) fn load_pinned_skills(
    skills: &SkillRegistry,
    pinned: &[String],
    preloaded: &HashSet<String>,
) -> CachedPinnedSkills {
    let mut names = Vec::new();
    let mut block = None;
    for raw_name in pinned {
        let name = raw_name.trim();
        if name.is_empty() || preloaded.contains(name) || names.iter().any(|seen| seen == name) {
            continue;
        }
        match skills.load_body(name) {
            Ok(body) => {
                let formatted = format_loaded_skill(name, &body);
                append_system_context(&mut block, &formatted);
                names.push(name.to_owned());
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
    CachedPinnedSkills { names, block }
}

fn is_call_parallel_safe(ctx: &RunContext, name: &str, arguments: &Value) -> bool {
    if name == LOAD_TOOL_SCHEMAS_NAME {
        return load_tool_schemas_spec().parallel_safe;
    }
    if name == EXIT_PLAN_MODE_TOOL_NAME {
        return exit_plan_mode_spec().parallel_safe;
    }
    ctx.runtime
        .tools
        .get_with_spec(name)
        .is_some_and(|(tool, spec)| tool.is_parallel_safe(&spec, arguments))
}

async fn execute_sequential_call(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_results: &mut Vec<ContentBlock>,
    id: String,
    name: String,
    mut arguments: Value,
) -> bool {
    let (call, pre_blocked, pre_context) =
        prepare_tool_call(ctx, state, id, name, &mut arguments).await;
    finish_sequential_call(
        ctx,
        state,
        tool_results,
        call,
        arguments,
        pre_blocked,
        pre_context,
    )
    .await
}

async fn finish_sequential_call(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_results: &mut Vec<ContentBlock>,
    call: PreparedToolCall,
    arguments: Value,
    pre_blocked: Option<ToolOutput>,
    pre_context: Option<String>,
) -> bool {
    let summary = call.display_summary(&arguments);
    if ctx
        .tx
        .send(AgentEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: arguments.clone(),
            summary: summary.clone(),
        })
        .is_err()
    {
        return false;
    }

    let output = if let Some(out) = pre_blocked {
        out
    } else {
        tokio::select! {
            biased;
            () = cancelled_or_pending(state.cancel) => {
                ToolOutput::error(CANCELLED_BY_USER_MESSAGE)
            }
            output = run_single_tool(
                ctx,
                state,
                &call,
                &arguments,
                summary.as_deref(),
                pre_context,
            ) => output,
        }
    };

    emit_tool_result(ctx, tool_results, call.id, call.name, output)
}

async fn execute_parallel_wave(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_results: &mut Vec<ContentBlock>,
    pending: &mut VecDeque<(String, String, Value)>,
    mut wave: Vec<(String, String, Value)>,
) -> bool {
    let mut pre = preflight_parallel_wave(ctx, state, pending, &mut wave).await;
    let mut activated_deferred = vec![Vec::new(); wave.len()];

    if !pre.closed && !state.cancel.is_some_and(CancellationToken::is_cancelled) {
        let mut launchable = Vec::with_capacity(pre.ready_calls.len());
        for ready in pre.ready_calls {
            if let Some(blocked) =
                plan_mode_blocked_output(ctx, &ready.call.name, ready.call.read_only())
            {
                if !store_wave_result(
                    ctx,
                    &mut pre.slots[ready.idx],
                    ready.call.id,
                    ready.call.name,
                    blocked,
                ) {
                    pre.closed = true;
                    break;
                }
            } else {
                launchable.push(ready);
            }
        }

        if !pre.closed && !launchable.is_empty() {
            pre.closed = run_parallel_wave_phase_b(
                ctx,
                state,
                launchable,
                &mut pre.slots,
                &mut activated_deferred,
            )
            .await;
        }
    }

    let closed = commit_parallel_wave(
        ctx,
        tool_results,
        wave,
        pre.slots,
        activated_deferred,
        pre.closed,
    );
    if closed {
        return false;
    }

    if let Some(downgraded) = pre.downgraded {
        if state.cancel.is_some_and(CancellationToken::is_cancelled) {
            return emit_tool_result(
                ctx,
                tool_results,
                downgraded.call.id,
                downgraded.call.name,
                ToolOutput::error(CANCELLED_BY_USER_MESSAGE),
            );
        }
        return finish_sequential_call(
            ctx,
            state,
            tool_results,
            downgraded.call,
            downgraded.arguments,
            None,
            downgraded.pre_context,
        )
        .await;
    }

    true
}

async fn preflight_parallel_wave(
    ctx: &RunContext,
    state: &ToolBatchState<'_>,
    pending: &mut VecDeque<(String, String, Value)>,
    wave: &mut Vec<(String, String, Value)>,
) -> WavePreFlight {
    let wave_len = wave.len();
    let mut slots = vec![None; wave_len];
    let mut ready_calls = Vec::with_capacity(wave_len);
    let mut downgraded = None;
    let mut closed = false;

    for idx in 0..wave_len {
        if state.cancel.is_some_and(CancellationToken::is_cancelled) {
            break;
        }

        let id = wave[idx].0.clone();
        let name = wave[idx].1.clone();
        let (call, pre_blocked, pre_context) =
            prepare_tool_call(ctx, state, id, name, &mut wave[idx].2).await;

        if pre_blocked.is_none() && !call.is_parallel_safe(&wave[idx].2) {
            let tail: Vec<_> = wave.drain(idx + 1..).collect();
            for item in tail.into_iter().rev() {
                pending.push_front(item);
            }
            let (_, _, downgraded_args) = wave.pop().expect("downgraded element at idx");
            slots.truncate(idx);
            downgraded = Some(DowngradedCall {
                call,
                arguments: downgraded_args,
                pre_context,
            });
            break;
        }

        let arguments = &wave[idx].2;
        let summary = call.display_summary(arguments);
        if ctx
            .tx
            .send(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: arguments.clone(),
                summary: summary.clone(),
            })
            .is_err()
        {
            closed = true;
            break;
        }

        if let Some(output) = pre_blocked {
            if !store_wave_result(ctx, &mut slots[idx], call.id, call.name, output) {
                closed = true;
                break;
            }
            continue;
        }

        let read_only = call.read_only();
        let perm_blocked = tokio::select! {
            biased;
            () = cancelled_or_pending(state.cancel) => break,
            out = check_tool_permission(
                ctx,
                state,
                &call.id,
                &call.name,
                arguments,
                summary.as_deref(),
                read_only,
            ) => out,
        };

        let blocked = perm_blocked.or_else(|| plan_mode_blocked_output(ctx, &call.name, read_only));
        if let Some(output) = blocked {
            if !store_wave_result(ctx, &mut slots[idx], call.id, call.name, output) {
                closed = true;
                break;
            }
            continue;
        }

        ready_calls.push(ReadyCall {
            idx,
            call,
            arguments: arguments.clone(),
            pre_context,
        });
    }

    WavePreFlight {
        slots,
        ready_calls,
        downgraded,
        closed,
    }
}

async fn run_parallel_wave_phase_b(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    ready_calls: Vec<ReadyCall>,
    slots: &mut [Option<ContentBlock>],
    activated_deferred: &mut [Vec<String>],
) -> bool {
    let cancel = state.cancel;
    let detach = state.detach;
    let mut in_flight =
        futures_util::stream::iter(ready_calls.into_iter().map(|ready| async move {
            let started = Instant::now();
            let (mut output, activated) =
                dispatch_allowed_tool(ctx, cancel, detach, &ready.call, &ready.arguments).await;
            cap_tool_output(ctx, &ready.call.name, &ready.call.id, &mut output).await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            CompletedCall {
                idx: ready.idx,
                call: ready.call,
                arguments: ready.arguments,
                pre_context: ready.pre_context,
                output,
                activated_deferred: activated,
                duration_ms,
            }
        }))
        .buffer_unordered(MAX_PARALLEL_TOOL_CALLS);

    let mut closed = false;
    loop {
        let next = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => break,
            () = ctx.tx.closed() => {
                closed = true;
                break;
            }
            next = in_flight.next() => next,
        };
        let Some(mut completed) = next else {
            break;
        };

        let read_only = completed.call.read_only();
        let post_context = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => break,
            () = ctx.tx.closed() => {
                closed = true;
                break;
            }
            post = run_post_tool_hooks(
                ctx,
                state.last_assistant_message,
                &completed.call.name,
                &completed.arguments,
                &completed.output,
                read_only,
                completed.duration_ms,
            ) => post,
        };

        finalize_tool_output(
            ctx,
            state,
            &completed.call.name,
            &completed.arguments,
            &mut completed.output,
            completed.pre_context,
            post_context,
        );
        activated_deferred[completed.idx] = completed.activated_deferred;
        if !store_wave_result(
            ctx,
            &mut slots[completed.idx],
            completed.call.id,
            completed.call.name,
            completed.output,
        ) {
            closed = true;
            break;
        }
    }
    drop(in_flight);
    closed
}

fn commit_parallel_wave(
    ctx: &RunContext,
    tool_results: &mut Vec<ContentBlock>,
    wave: Vec<(String, String, Value)>,
    mut slots: Vec<Option<ContentBlock>>,
    activated_deferred: Vec<Vec<String>>,
    mut closed: bool,
) -> bool {
    if activated_deferred.iter().any(|names| !names.is_empty()) {
        let mut active = lock_unpoisoned(&ctx.runtime.active_deferred_tools);
        for names in activated_deferred {
            for tool_name in names {
                active.activate(tool_name);
            }
        }
    }

    for (idx, (id, name, _)) in wave.into_iter().enumerate() {
        if let Some(block) = slots[idx].take() {
            tool_results.push(block);
        } else if closed {
            tool_results.push(ContentBlock::ToolResult {
                call_id: id,
                content: CANCELLED_BY_USER_MESSAGE.to_owned(),
                is_error: true,
            });
        } else if !emit_tool_result(
            ctx,
            tool_results,
            id,
            name,
            ToolOutput::error(CANCELLED_BY_USER_MESSAGE),
        ) {
            closed = true;
        }
    }
    closed
}

fn store_wave_result(
    ctx: &RunContext,
    slot: &mut Option<ContentBlock>,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> bool {
    let sent = ctx
        .tx
        .send(AgentEvent::ToolResult {
            call_id: call_id.clone(),
            name,
            content: output.content.clone(),
            is_error: output.is_error,
            display: output.display,
        })
        .is_ok();
    *slot = Some(ContentBlock::ToolResult {
        call_id,
        content: output.content,
        is_error: output.is_error,
    });
    sent
}

fn emit_tool_result(
    ctx: &RunContext,
    tool_results: &mut Vec<ContentBlock>,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> bool {
    let sent = ctx
        .tx
        .send(AgentEvent::ToolResult {
            call_id: call_id.clone(),
            name,
            content: output.content.clone(),
            is_error: output.is_error,
            display: output.display,
        })
        .is_ok();

    tool_results.push(ContentBlock::ToolResult {
        call_id,
        content: output.content,
        is_error: output.is_error,
    });
    sent
}

async fn prepare_tool_call(
    ctx: &RunContext,
    state: &ToolBatchState<'_>,
    id: String,
    name: String,
    arguments: &mut Value,
) -> (PreparedToolCall, Option<ToolOutput>, Option<String>) {
    let mut call = PreparedToolCall::resolve(ctx, id, name);
    let plan_blocked = plan_mode_blocked_output(ctx, &call.name, call.read_only());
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
            outcome = run_pre_tool_hooks(
                ctx,
                state,
                &call.name,
                arguments,
                call.read_only(),
            ) => outcome,
        }
    } else {
        (None, None)
    };

    if ran_pre_tool_hooks && pre_blocked.is_none() {
        call = PreparedToolCall::resolve(ctx, call.id, call.name);
    }

    (call, pre_blocked, pre_context)
}

async fn run_pre_tool_hooks(
    ctx: &RunContext,
    state: &ToolBatchState<'_>,
    name: &str,
    arguments: &mut Value,
    read_only: Option<bool>,
) -> (Option<ToolOutput>, Option<String>) {
    let session_id = ctx.session_id();
    let gate_ctx = build_permission_gate_context(ctx, state, session_id.as_deref());
    match evaluate_pre_tool_use(&gate_ctx, name, arguments, read_only).await {
        PreToolUseDecision::Block { message } => (Some(ToolOutput::error(message)), None),
        PreToolUseDecision::Allow { system_message } => (None, system_message),
    }
}

async fn run_single_tool(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    call: &PreparedToolCall,
    arguments: &Value,
    summary: Option<&str>,
    pre_context: Option<String>,
) -> ToolOutput {
    let tool_call_id = call.id.as_str();
    let name = call.name.as_str();
    if name == EXIT_PLAN_MODE_TOOL_NAME {
        return execute_exit_plan_mode(ctx, tool_call_id, arguments, summary).await;
    }

    let read_only = call.read_only();
    if let Some(blocked) = plan_mode_blocked_output(ctx, name, read_only) {
        return blocked;
    }

    if let Some(out) = check_tool_permission(
        ctx,
        state,
        tool_call_id,
        name,
        arguments,
        summary,
        read_only,
    )
    .await
    {
        return out;
    }

    // Re-check Plan mode after awaiting permission so a concurrent mode switch cannot let a
    // mutating tool execute.
    if let Some(blocked) = plan_mode_blocked_output(ctx, name, read_only) {
        return blocked;
    }

    let started = Instant::now();
    let (mut out, activated) =
        dispatch_allowed_tool(ctx, state.cancel, state.detach, call, arguments).await;
    if !activated.is_empty() {
        let mut active = lock_unpoisoned(&ctx.runtime.active_deferred_tools);
        for tool_name in activated {
            active.activate(tool_name);
        }
    }
    cap_tool_output(ctx, name, tool_call_id, &mut out).await;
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

    finalize_tool_output(
        ctx,
        state,
        name,
        arguments,
        &mut out,
        pre_context,
        post_context,
    );
    out
}

fn finalize_tool_output(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    name: &str,
    arguments: &Value,
    out: &mut ToolOutput,
    pre_context: Option<String>,
    post_context: Option<String>,
) {
    record_explicit_skill_load(state, name, arguments, out);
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
}

async fn dispatch_allowed_tool(
    ctx: &RunContext,
    cancel: Option<&CancellationToken>,
    detach: Option<&DetachHandle>,
    call: &PreparedToolCall,
    arguments: &Value,
) -> (ToolOutput, Vec<String>) {
    let tool_call_id = call.id.as_str();
    let name = call.name.as_str();
    if name == LOAD_TOOL_SCHEMAS_NAME {
        return execute_load_tool_schemas_filtered(
            arguments,
            &ctx.runtime.tools,
            ctx.session_mode() == SessionMode::Plan,
        );
    }

    let activated = if call.is_deferred() {
        vec![name.to_owned()]
    } else {
        Vec::new()
    };
    let tool_ctx = match cancel {
        Some(token) => ctx.runtime.tool_ctx.clone().with_cancel(token.clone()),
        None => ctx.runtime.tool_ctx.clone(),
    };
    let result = match &call.tool {
        Some(tool) => {
            execute_registered_tool(
                ctx,
                tool.as_ref(),
                tool_ctx,
                detach,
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
    (out, activated)
}

fn plan_mode_blocked_output(
    ctx: &RunContext,
    name: &str,
    read_only: Option<bool>,
) -> Option<ToolOutput> {
    if ctx.session_mode() != SessionMode::Plan
        || name == EXIT_PLAN_MODE_TOOL_NAME
        || name == LOAD_TOOL_SCHEMAS_NAME
        || (name == SEND_MESSAGE_TOOL_NAME && ctx.runtime.is_teammate())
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
    if !ctx.runtime.is_root_agent() {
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
        .with_agent_id(ctx.runtime.tool_ctx.agent_id.as_deref())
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
    state: &ToolBatchState<'_>,
    tool_call_id: &str,
    tool_name: &str,
    arguments: &Value,
    summary: Option<&str>,
    read_only: Option<bool>,
) -> Option<ToolOutput> {
    let session_id = ctx.session_id();
    let gate_ctx = build_permission_gate_context(ctx, state, session_id.as_deref());
    let request = PermissionRequest::new(tool_name, arguments)
        .with_tool_call_id(Some(tool_call_id))
        .with_summary(summary)
        .with_read_only(read_only)
        .with_agent_id(ctx.runtime.tool_ctx.agent_id.as_deref());
    let outcome = evaluate_tool_permission(&gate_ctx, &request).await;
    match outcome.decision {
        PermissionDecision::Allow => None,
        decision @ (PermissionDecision::Deny | PermissionDecision::Ask) => Some(ToolOutput::error(
            format_permission_denied(decision, outcome.reason.as_deref()),
        )),
    }
}

fn build_permission_gate_context<'a>(
    ctx: &'a RunContext,
    state: &'a ToolBatchState<'_>,
    session_id: Option<&'a str>,
) -> PermissionGateContext<'a> {
    PermissionGateContext {
        cwd: &ctx.runtime.tool_ctx.cwd,
        trusted: ctx.runtime.tool_ctx.trusted,
        session_id,
        session_mode: ctx.session_mode(),
        hooks: &ctx.runtime.hooks,
        handler: ctx.runtime.permission_handler.as_deref(),
        user_prompt: state.user_prompt,
        model: state.model,
        provider: state.provider,
        cancel: state.cancel,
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
