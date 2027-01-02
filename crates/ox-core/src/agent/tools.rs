//! Tool execution, permission gating, hooks, and context-tag propagation for [`Agent`](super::Agent).

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::StreamExt as _;
use ox_sys::sync::lock_unpoisoned;
use serde_json::Value;
use tokio::sync::mpsc::WeakUnboundedSender;
use tokio_util::sync::CancellationToken;

use super::tool_output::cap_tool_output;
use super::{AgentEvent, DetachHandle, RunContext};
use crate::hooks::{HookEvent, HookInput, HookOutcome, PermissionDecision};
use crate::mailbox::SEND_MESSAGE_TOOL_NAME;
use crate::message::{ContentBlock, ToolSpec};
use crate::permissions::{
    PermissionGateContext, PermissionRequest, PreToolUseDecision, SessionMode,
    evaluate_pre_tool_use, evaluate_tool_permission, format_permission_denied,
    format_plan_mode_tool_disabled,
};
use crate::session::cleanup_staged_file_snapshots;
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

struct PreparedInvocation {
    call: PreparedToolCall,
    arguments: Value,
    pre_context: Option<String>,
}

struct ReadyCall {
    idx: usize,
    invocation: PreparedInvocation,
}

struct DispatchedTool {
    output: ToolOutput,
    activated_deferred: Vec<String>,
    duration_ms: u64,
}

enum WaveSlot {
    Pending {
        id: String,
        name: String,
    },
    Completed {
        block: ContentBlock,
        activated_deferred: Vec<String>,
    },
}

struct WavePreFlight {
    slots: Vec<WaveSlot>,
    ready_calls: Vec<ReadyCall>,
    downgraded: Option<PreparedInvocation>,
    closed: bool,
}

struct ToolBatchState<'a> {
    active_context_tags: &'a mut HashSet<String>,
    batch_context_tags: Vec<String>,
    last_assistant_message: Option<&'a str>,
    user_prompt: Option<&'a str>,
    model: Option<&'a str>,
    provider: Option<&'a str>,
    cancel: Option<&'a CancellationToken>,
    detach: Option<&'a DetachHandle>,
}

impl ToolBatchState<'_> {
    fn record_context_tag(&mut self, tag: String) {
        if tag.is_empty() {
            return;
        }
        self.active_context_tags.insert(tag.clone());
        if !self.batch_context_tags.contains(&tag) {
            self.batch_context_tags.push(tag);
        }
    }

    fn sorted_active_context_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = self.active_context_tags.iter().cloned().collect();
        tags.sort();
        tags
    }
}

pub(super) struct ToolBatchParams<'a> {
    pub(super) active_context_tags: &'a mut HashSet<String>,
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
    pub(super) batch_context_tags: Vec<String>,
    pub(super) closed: bool,
}

pub(super) async fn execute_tools(
    ctx: &RunContext,
    params: ToolBatchParams<'_>,
) -> ToolBatchResult {
    let ToolBatchParams {
        active_context_tags,
        tool_calls,
        last_assistant_message,
        user_prompt,
        model,
        provider,
        cancel,
        detach,
    } = params;
    let mut state = ToolBatchState {
        active_context_tags,
        batch_context_tags: Vec::new(),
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
                    batch_context_tags: state.batch_context_tags,
                    closed: true,
                };
            }
            continue;
        }

        let wave_len = pending
            .iter()
            .take_while(|(_, name, args)| ctx.runtime.tools.is_parallel_safe(name, args))
            .count();

        let keep_open = if wave_len > 1 {
            execute_parallel_wave(ctx, &mut state, &mut tool_results, &mut pending, wave_len).await
        } else {
            let Some((id, name, arguments)) = pending.pop_front() else {
                break;
            };
            execute_sequential_call(ctx, &mut state, &mut tool_results, id, name, arguments).await
        };

        if !keep_open {
            return ToolBatchResult {
                tool_results,
                batch_context_tags: state.batch_context_tags,
                closed: true,
            };
        }
    }

    ToolBatchResult {
        tool_results,
        batch_context_tags: state.batch_context_tags,
        closed: false,
    }
}

async fn execute_parallel_wave(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_results: &mut Vec<ContentBlock>,
    pending: &mut VecDeque<(String, String, Value)>,
    wave_len: usize,
) -> bool {
    let mut pre = preflight_parallel_wave(ctx, state, pending, wave_len).await;

    if !pre.closed && !state.cancel.is_some_and(CancellationToken::is_cancelled) {
        let mut launchable = Vec::with_capacity(pre.ready_calls.len());
        for ready in pre.ready_calls {
            let call = &ready.invocation.call;
            if let Some(blocked) = plan_mode_blocked_output(ctx, &call.name, call.read_only()) {
                let (block, sent) = send_tool_result(
                    ctx,
                    ready.invocation.call.id,
                    ready.invocation.call.name,
                    blocked,
                );
                pre.slots[ready.idx] = WaveSlot::Completed {
                    block,
                    activated_deferred: Vec::new(),
                };
                if !sent {
                    pre.closed = true;
                    break;
                }
            } else {
                launchable.push(ready);
            }
        }

        if !pre.closed && !launchable.is_empty() {
            pre.closed = dispatch_parallel_wave(ctx, state, launchable, &mut pre.slots).await;
        }
    }

    let closed = commit_parallel_wave(ctx, tool_results, pre.slots, pre.closed);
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
        return finish_sequential_call(ctx, state, tool_results, downgraded, None).await;
    }

    true
}

async fn preflight_parallel_wave(
    ctx: &RunContext,
    state: &ToolBatchState<'_>,
    pending: &mut VecDeque<(String, String, Value)>,
    wave_len: usize,
) -> WavePreFlight {
    let mut slots = Vec::with_capacity(wave_len);
    let mut ready_calls = Vec::with_capacity(wave_len);
    let mut downgraded = None;
    let mut closed = false;

    for idx in 0..wave_len {
        if state.cancel.is_some_and(CancellationToken::is_cancelled) {
            break;
        }

        let Some((id, name, mut arguments)) = pending.pop_front() else {
            break;
        };
        let (call, pre_blocked, pre_context) =
            prepare_tool_call(ctx, state, id, name, &mut arguments).await;

        if pre_blocked.is_none() && !call.is_parallel_safe(&arguments) {
            downgraded = Some(PreparedInvocation {
                call,
                arguments,
                pre_context,
            });
            break;
        }

        let summary = call.display_summary(&arguments);
        if !emit_tool_call_start(ctx, &call, &arguments, summary.as_deref()) {
            slots.push(WaveSlot::Pending {
                id: call.id,
                name: call.name,
            });
            closed = true;
            break;
        }

        if let Some(output) = pre_blocked {
            if !push_completed_wave_slot(ctx, &mut slots, call.id, call.name, output) {
                closed = true;
                break;
            }
            continue;
        }

        let read_only = call.read_only();
        if let Some(blocked) = plan_mode_blocked_output(ctx, &call.name, read_only) {
            if !push_completed_wave_slot(ctx, &mut slots, call.id, call.name, blocked) {
                closed = true;
                break;
            }
            continue;
        }

        let perm_blocked = tokio::select! {
            biased;
            () = cancelled_or_pending(state.cancel) => {
                slots.push(WaveSlot::Pending {
                    id: call.id,
                    name: call.name,
                });
                break;
            }
            out = check_tool_permission(
                ctx,
                state,
                &call.id,
                &call.name,
                &arguments,
                summary.as_deref(),
                read_only,
            ) => out,
        };

        let blocked = perm_blocked.or_else(|| plan_mode_blocked_output(ctx, &call.name, read_only));
        if let Some(output) = blocked {
            if !push_completed_wave_slot(ctx, &mut slots, call.id, call.name, output) {
                closed = true;
                break;
            }
            continue;
        }

        slots.push(WaveSlot::Pending {
            id: call.id.clone(),
            name: call.name.clone(),
        });
        ready_calls.push(ReadyCall {
            idx,
            invocation: PreparedInvocation {
                call,
                arguments,
                pre_context,
            },
        });
    }

    WavePreFlight {
        slots,
        ready_calls,
        downgraded,
        closed,
    }
}

fn push_completed_wave_slot(
    ctx: &RunContext,
    slots: &mut Vec<WaveSlot>,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> bool {
    let (block, sent) = send_tool_result(ctx, call_id, name, output);
    slots.push(WaveSlot::Completed {
        block,
        activated_deferred: Vec::new(),
    });
    sent
}

async fn dispatch_parallel_wave(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    ready_calls: Vec<ReadyCall>,
    slots: &mut [WaveSlot],
) -> bool {
    let cancel = state.cancel;
    let detach = state.detach;
    let concurrency = ctx
        .max_parallel_tool_calls()
        .unwrap_or(ready_calls.len())
        .max(1);
    let mut in_flight =
        futures_util::stream::iter(ready_calls.into_iter().map(|ready| async move {
            let dispatched = dispatch_allowed_tool(
                ctx,
                cancel,
                detach,
                &ready.invocation.call,
                &ready.invocation.arguments,
            )
            .await;
            (ready, dispatched)
        }))
        .buffer_unordered(concurrency);

    tokio::select! {
        biased;
        () = cancelled_or_pending(cancel) => false,
        () = ctx.tx.closed() => true,
        closed = async {
            while let Some((ready, mut dispatched)) = in_flight.next().await {
                let ReadyCall { idx, invocation } = ready;
                let read_only = invocation.call.read_only();
                drain_tool_context_tags(state, &mut dispatched.output);
                let active_tags = state.sorted_active_context_tags();
                let post_output = run_post_tool_hooks(
                    ctx,
                    state.last_assistant_message,
                    &invocation.call.name,
                    &invocation.arguments,
                    &dispatched.output,
                    read_only,
                    dispatched.duration_ms,
                    active_tags,
                )
                .await;

                finalize_tool_output(
                    state,
                    &mut dispatched.output,
                    invocation.pre_context,
                    post_output,
                );
                let (block, sent) = send_tool_result(
                    ctx,
                    invocation.call.id,
                    invocation.call.name,
                    dispatched.output,
                );
                slots[idx] = WaveSlot::Completed {
                    block,
                    activated_deferred: dispatched.activated_deferred,
                };
                if !sent {
                    return true;
                }
            }
            false
        } => closed,
    }
}

fn commit_parallel_wave(
    ctx: &RunContext,
    tool_results: &mut Vec<ContentBlock>,
    slots: Vec<WaveSlot>,
    mut closed: bool,
) -> bool {
    let mut to_activate = Vec::new();
    for slot in slots {
        match slot {
            WaveSlot::Completed {
                block,
                activated_deferred,
            } => {
                to_activate.extend(activated_deferred);
                tool_results.push(block);
            }
            WaveSlot::Pending { id, .. } if closed => {
                tool_results.push(ContentBlock::ToolResult {
                    call_id: id,
                    content: CANCELLED_BY_USER_MESSAGE.to_owned(),
                    is_error: true,
                });
            }
            WaveSlot::Pending { id, name } => {
                if !emit_tool_result(
                    ctx,
                    tool_results,
                    id,
                    name,
                    ToolOutput::error(CANCELLED_BY_USER_MESSAGE),
                ) {
                    closed = true;
                }
            }
        }
    }
    activate_deferred_tools(ctx, to_activate);
    closed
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
        PreparedInvocation {
            call,
            arguments,
            pre_context,
        },
        pre_blocked,
    )
    .await
}

async fn finish_sequential_call(
    ctx: &RunContext,
    state: &mut ToolBatchState<'_>,
    tool_results: &mut Vec<ContentBlock>,
    invocation: PreparedInvocation,
    pre_blocked: Option<ToolOutput>,
) -> bool {
    let summary = invocation.call.display_summary(&invocation.arguments);
    if !emit_tool_call_start(
        ctx,
        &invocation.call,
        &invocation.arguments,
        summary.as_deref(),
    ) {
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
                &invocation.call,
                &invocation.arguments,
                summary.as_deref(),
                invocation.pre_context,
            ) => output,
        }
    };

    emit_tool_result(
        ctx,
        tool_results,
        invocation.call.id,
        invocation.call.name,
        output,
    )
}

fn emit_tool_call_start(
    ctx: &RunContext,
    call: &PreparedToolCall,
    arguments: &Value,
    summary: Option<&str>,
) -> bool {
    ctx.tx
        .send(AgentEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: arguments.clone(),
            summary: summary.map(str::to_owned),
        })
        .is_ok()
}

fn emit_tool_result(
    ctx: &RunContext,
    tool_results: &mut Vec<ContentBlock>,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> bool {
    let (block, sent) = send_tool_result(ctx, call_id, name, output);
    tool_results.push(block);
    sent
}

fn send_tool_result(
    ctx: &RunContext,
    call_id: String,
    name: String,
    output: ToolOutput,
) -> (ContentBlock, bool) {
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
    let block = ContentBlock::ToolResult {
        call_id,
        content: output.content,
        is_error: output.is_error,
    };
    (block, sent)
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

    let mut dispatched =
        dispatch_allowed_tool(ctx, state.cancel, state.detach, call, arguments).await;
    activate_deferred_tools(ctx, dispatched.activated_deferred);
    drain_tool_context_tags(state, &mut dispatched.output);
    let active_tags = state.sorted_active_context_tags();
    let post_output = run_post_tool_hooks(
        ctx,
        state.last_assistant_message,
        name,
        arguments,
        &dispatched.output,
        read_only,
        dispatched.duration_ms,
        active_tags,
    )
    .await;

    finalize_tool_output(state, &mut dispatched.output, pre_context, post_output);
    dispatched.output
}

async fn dispatch_allowed_tool(
    ctx: &RunContext,
    cancel: Option<&CancellationToken>,
    detach: Option<&DetachHandle>,
    call: &PreparedToolCall,
    arguments: &Value,
) -> DispatchedTool {
    let started = Instant::now();
    let tool_call_id = call.id.as_str();
    let name = call.name.as_str();
    let (mut output, activated_deferred) = if name == LOAD_TOOL_SCHEMAS_NAME {
        execute_load_tool_schemas_filtered(
            arguments,
            &ctx.runtime.tools,
            ctx.session_mode() == SessionMode::Plan,
        )
    } else {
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
    };
    cap_tool_output(ctx, name, tool_call_id, &mut output).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    DispatchedTool {
        output,
        activated_deferred,
        duration_ms,
    }
}

fn activate_deferred_tools(ctx: &RunContext, names: Vec<String>) {
    if names.is_empty() {
        return;
    }
    let mut active = lock_unpoisoned(&ctx.runtime.active_deferred_tools);
    for tool_name in names {
        active.activate(tool_name);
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
        || (name == SEND_MESSAGE_TOOL_NAME && ctx.runtime.is_teammate())
        || read_only == Some(true)
    {
        return None;
    }
    Some(ToolOutput::error(format_plan_mode_tool_disabled(
        name,
        ctx.runtime.is_root_agent(),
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
        ctx.runtime.bound_session()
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

#[derive(Default)]
struct PostToolHookOutput {
    system_message: Option<String>,
    context_tags: Vec<String>,
}

fn drain_tool_context_tags(state: &mut ToolBatchState<'_>, output: &mut ToolOutput) {
    let tags = std::mem::take(&mut output.context_tags);
    if output.is_error {
        return;
    }
    for tag in tags {
        state.record_context_tag(tag);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "PostToolUse hook payload requires tool invocation metadata and active context tags"
)]
async fn run_post_tool_hooks(
    ctx: &RunContext,
    last_assistant_message: Option<&str>,
    name: &str,
    arguments: &Value,
    out: &ToolOutput,
    read_only: Option<bool>,
    duration_ms: u64,
    active_context_tags: Vec<String>,
) -> PostToolHookOutput {
    if !ctx.runtime.hooks.has_hooks_for(HookEvent::PostToolUse) {
        return PostToolHookOutput::default();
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
    .with_duration_ms(duration_ms)
    .with_active_context_tags(active_context_tags);
    match ctx.runtime.hooks.run(&post_input).await {
        HookOutcome::Allow {
            system_message,
            context_tags,
            ..
        } => PostToolHookOutput {
            system_message,
            context_tags,
        },
        HookOutcome::Block { .. } | HookOutcome::Error { .. } => PostToolHookOutput::default(),
    }
}

fn finalize_tool_output(
    state: &mut ToolBatchState<'_>,
    out: &mut ToolOutput,
    pre_context: Option<String>,
    post_output: PostToolHookOutput,
) {
    if let Some(pre) = pre_context {
        append_tool_context(&mut out.content, &pre);
    }
    let all_tags_already_active = !post_output.context_tags.is_empty()
        && post_output
            .context_tags
            .iter()
            .all(|tag| state.active_context_tags.contains(tag));
    if !all_tags_already_active {
        if let Some(post) = post_output.system_message {
            append_tool_context(&mut out.content, &post);
        }
        for tag in post_output.context_tags {
            state.record_context_tag(tag);
        }
    }
}

fn append_tool_context(content: &mut String, ctx: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(ctx);
}
