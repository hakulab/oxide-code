//! Bidirectional NDJSON-RPC 2.0 server loop and dispatch for `ox-plugin-goal`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, IncomingRequest, PeerHandle, REQUEST_CANCELLED, Response, RpcError,
    parse_optional_params, parse_params, serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HOST_METHOD_COMPLETE, HOST_METHOD_ENQUEUE_PROMPT,
    HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_STANDING_STATE, HookErrorPolicy, HookEvent,
    HookInput, HostCompleteParams, HostCompleteResult, HostEnqueuePromptParams,
    HostEnqueuePromptResult, HostLogLevel, HostLogParams, HostNoticeParams,
    HostStandingStateParams, InitializeParams, PluginCapabilities, PluginCommandOutput,
    PluginHookResult, PluginHookSubscription, PluginManifest, PluginNoticeSeverity,
    SESSION_END_REASON_CLOSE, ToolCallParams, ToolCallResult,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::commands::{GOAL_COMMAND_NAME, execute_goal_command, goal_command_spec};
use crate::config::{CompletenessGateConfig, GoalConfig};
use crate::state::{
    GoalLifecycleEffect, GoalState, GoalStatus, GoalStore, now_epoch_ms, trim_non_empty,
};
use crate::tools::{execute_tool_call, tool_definitions};
use crate::verdict::{
    COMPLETENESS_GATE_SYSTEM_PROMPT, GOAL_VERIFIER_SYSTEM_PROMPT, GoalVerdict, VerdictKind,
    build_completeness_gate_prompt, build_goal_verifier_prompt, parse_verdict,
};

const PLUGIN_NAME: &str = "ox-plugin-goal";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum consecutive verifier errors before automatically marking an active goal `blocked`.
pub const MAX_CONSECUTIVE_VERIFIER_ERRORS: u32 = 5;

struct RuntimeState {
    config: GoalConfig,
    store: GoalStore,
    active_sessions: HashSet<String>,
}

enum ActiveGoalCheck {
    Proceed(GoalState),
    Stopped(PluginHookResult),
}

struct GoalStopContext<'a> {
    session_id: &'a str,
    input: &'a HookInput,
    config: &'a GoalConfig,
    runtime: &'a Mutex<RuntimeState>,
    peer: &'a PeerHandle,
    cancel: &'a CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GoalIdentity {
    started_at_ms: i64,
    objective: String,
}

impl GoalIdentity {
    fn from_state(state: &GoalState) -> Self {
        Self {
            started_at_ms: state.started_at_ms,
            objective: state.objective.clone(),
        }
    }

    fn matches_active(&self, state: &GoalState) -> bool {
        state.status.is_active()
            && state.started_at_ms == self.started_at_ms
            && state.objective == self.objective
    }
}

/// Configuration and startup state for [`serve`].
#[derive(Debug, Default)]
pub struct GoalServerOptions {
    /// Global base configuration merged before inline `initialize` overrides.
    pub base_config: GoalConfig,
    /// Layer 2 non-weakening overlay configurations re-applied after `initialize`.
    pub overlay_configs: Vec<GoalConfig>,
}

impl GoalServerOptions {
    /// Creates server options from a base configuration with no overlays.
    #[must_use]
    pub fn new(base_config: GoalConfig) -> Self {
        Self {
            base_config,
            overlay_configs: Vec::new(),
        }
    }

    /// Attaches Layer 2 non-weakening overlay configurations.
    #[must_use]
    pub fn with_overlays(mut self, overlay_configs: Vec<GoalConfig>) -> Self {
        self.overlay_configs = overlay_configs;
        self
    }
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W, options: GoalServerOptions) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let GoalServerOptions {
        base_config,
        overlay_configs,
    } = options;
    let initial = compose_effective(&base_config, &overlay_configs)?;
    let store = GoalStore::resolve(initial.state_dir.as_deref())?;
    let runtime = Arc::new(Mutex::new(RuntimeState {
        config: initial,
        store,
        active_sessions: HashSet::new(),
    }));

    serve_ndjson_bidirectional(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        "goal",
        move |req, cancel, peer| {
            let IncomingRequest { id, method, params } = req;

            match method.as_str() {
                "initialize" => {
                    match handle_initialize(params, &base_config, &overlay_configs, &runtime, peer)
                    {
                        Ok(manifest) => {
                            ConcurrentAction::Reply(Response::ok_serialize(id, &manifest))
                        }
                        Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                    }
                }

                "command/list" => {
                    let result = CommandListResult {
                        commands: vec![goal_command_spec()],
                    };
                    ConcurrentAction::Reply(Response::ok_serialize(id, &result))
                }

                "command/invoke" => match handle_command_invoke(params, &runtime, peer) {
                    Ok(output) => ConcurrentAction::Reply(Response::ok_serialize(id, &output)),
                    Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                },

                "tool/call" => match handle_tool_call(params, &runtime, peer) {
                    Ok(result) => ConcurrentAction::Reply(Response::ok_serialize(id, &result)),
                    Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                },

                "hook/invoke" => {
                    let runtime = Arc::clone(&runtime);
                    let peer = peer.clone();
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match handle_hook_invoke(params, &runtime, &peer, &cancel).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, err),
                        }
                    }))
                }

                "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),

                other => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other)))
                }
            }
        },
    )
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn compose_effective(base: &GoalConfig, overlays: &[GoalConfig]) -> Result<GoalConfig> {
    let mut effective = base.clone();
    effective.validate()?;
    for overlay in overlays {
        overlay.validate()?;
        effective.merge_overlay(overlay.clone());
    }
    effective.validate()?;
    Ok(effective)
}

fn handle_initialize(
    params: Value,
    startup_base: &GoalConfig,
    overlay_configs: &[GoalConfig],
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<GoalConfig> = parse_optional_params("initialize", params)?;
    parsed
        .config
        .validate()
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;

    let mut candidate_base = startup_base.clone();
    candidate_base.merge_override(parsed.config);
    let effective = compose_effective(&candidate_base, overlay_configs)
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    let store = GoalStore::resolve(effective.state_dir.as_deref())
        .map_err(|err| RpcError::internal_error(err.to_string()))?;

    let mut state = lock_unpoisoned(runtime);
    let mut cleared: Vec<String> = state.active_sessions.drain().collect();
    cleared.sort();
    state.config = effective;
    state.store = store;

    if !cleared.is_empty() {
        for session_id in &cleared {
            clear_goal_notice(peer, session_id);
        }
        _ = peer.send_notification_serialize(
            HOST_METHOD_STANDING_STATE,
            &HostStandingStateParams { active_count: 0 },
        );
    }

    Ok(plugin_manifest())
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities {
            cancellation: true,
            standing_hooks: true,
            ..PluginCapabilities::default()
        },
        tools: tool_definitions(),
        commands: vec![goal_command_spec()],
        hooks: vec![
            PluginHookSubscription {
                event: HookEvent::TurnEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::SessionEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
        ],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

fn handle_command_invoke(
    params: Value,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;
    if invoke.name != GOAL_COMMAND_NAME {
        return Err(RpcError::invalid_params(format!(
            "unknown command `{}`",
            invoke.name
        )));
    }

    let mut guard = lock_unpoisoned(runtime);
    let (output, effect) = execute_goal_command(&invoke, &guard.config, &guard.store)
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    apply_lifecycle_effect(&mut guard, peer, &effect);
    Ok(output)
}

fn handle_tool_call(
    params: Value,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> std::result::Result<ToolCallResult, RpcError> {
    let call: ToolCallParams = parse_params("tool/call", params)?;
    let mut guard = lock_unpoisoned(runtime);
    let (result, effect) = execute_tool_call(&call, &guard.store)
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    apply_lifecycle_effect(&mut guard, peer, &effect);
    Ok(result)
}

async fn handle_hook_invoke(
    params: Value,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<PluginHookResult, RpcError> {
    if cancel.is_cancelled() {
        return Err(RpcError::request_cancelled("hook invocation cancelled"));
    }

    let input: HookInput = parse_params("hook/invoke", params)?;
    match input.event {
        HookEvent::TurnEnd => Ok(handle_turn_end(&input, runtime, peer)),
        HookEvent::Stop => handle_stop(&input, runtime, peer, cancel).await,
        HookEvent::SessionEnd => Ok(handle_session_end(&input, runtime, peer)),
        _ => Ok(PluginHookResult::default()),
    }
}

fn handle_turn_end(
    input: &HookInput,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> PluginHookResult {
    let Some(session_id) = trim_non_empty(input.session_id.as_deref()) else {
        return PluginHookResult::default();
    };
    let Some(cost) = input
        .usage
        .as_ref()
        .and_then(|u| u.cost_usd)
        .filter(|c| c.is_finite() && *c > 0.0)
    else {
        return PluginHookResult::default();
    };

    let guard = lock_unpoisoned(runtime);
    match guard.store.load(session_id) {
        Ok(Some(mut state)) if state.status.is_active() => {
            let next_cost = state.cumulative_cost_usd + cost;
            state.cumulative_cost_usd = if next_cost.is_finite() {
                next_cost
            } else {
                f64::MAX
            };
            if let Err(err) = guard.store.save(session_id, &state) {
                emit_log(
                    peer,
                    HostLogLevel::Warn,
                    format!("failed to persist TurnEnd cost update for `{session_id}`: {err:#}"),
                );
            }
        }
        Ok(_) => {}
        Err(err) => {
            emit_log(
                peer,
                HostLogLevel::Warn,
                format!("failed to load goal state on TurnEnd for `{session_id}`: {err:#}"),
            );
        }
    }

    PluginHookResult::default()
}

async fn handle_stop(
    input: &HookInput,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<PluginHookResult, RpcError> {
    if input.is_subagent == Some(true) {
        return Ok(PluginHookResult::default());
    }

    let session_id = trim_non_empty(input.session_id.as_deref());
    let (config, initial_state) = {
        let guard = lock_unpoisoned(runtime);
        let state = match session_id {
            Some(sid) => match guard.store.load(sid) {
                Ok(loaded) => loaded,
                Err(err) => {
                    emit_log(
                        peer,
                        HostLogLevel::Warn,
                        format!("failed to load goal state on Stop for `{sid}`: {err:#}"),
                    );
                    None
                }
            },
            None => None,
        };
        (guard.config.clone(), state)
    };

    if let (Some(sid), Some(state)) = (session_id, initial_state)
        && state.status.is_active()
    {
        let ctx = GoalStopContext {
            session_id: sid,
            input,
            config: &config,
            runtime,
            peer,
            cancel,
        };
        return evaluate_active_goal(&ctx, state).await;
    }

    if let Some(gate) = config
        .completeness_gate
        .as_ref()
        .filter(|gate| gate.is_enabled())
    {
        return evaluate_completeness_gate(gate, input, peer, cancel).await;
    }

    Ok(PluginHookResult::default())
}

async fn evaluate_active_goal(
    ctx: &GoalStopContext<'_>,
    initial_state: GoalState,
) -> std::result::Result<PluginHookResult, RpcError> {
    let identity = GoalIdentity::from_state(&initial_state);
    let mut local_errors = initial_state.consecutive_errors;

    loop {
        let state = match enforce_budget_caps(ctx, &identity) {
            ActiveGoalCheck::Proceed(state) => state,
            ActiveGoalCheck::Stopped(result) => return Ok(result),
        };

        let mut delay_state = state.clone();
        delay_state.consecutive_errors = delay_state.consecutive_errors.max(local_errors);
        let delay_secs = delay_state.verifier_delay_secs(
            ctx.config.effective_cooldown_secs(),
            ctx.config.effective_max_backoff_secs(),
        );
        let fresh_state = if delay_secs > 0 {
            tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => {
                    return Err(RpcError::request_cancelled("goal cooldown cancelled"));
                }
                () = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
            }
            match enforce_budget_caps(ctx, &identity) {
                ActiveGoalCheck::Proceed(fresh) => fresh,
                ActiveGoalCheck::Stopped(result) => return Ok(result),
            }
        } else {
            state
        };

        let elapsed_secs = fresh_state.elapsed_secs(now_epoch_ms());
        let prompt = build_goal_verifier_prompt(
            &fresh_state,
            elapsed_secs,
            ctx.input.last_assistant_message.as_deref(),
            &ctx.input.recent_messages,
            ctx.config.verifier_prompt.as_deref(),
        );
        let system = ctx
            .config
            .verifier_system
            .clone()
            .unwrap_or_else(|| GOAL_VERIFIER_SYSTEM_PROMPT.to_owned());

        let complete_params = HostCompleteParams {
            prompt,
            system: Some(system),
            profile: ctx.config.verifier_profile.clone(),
            model: ctx.config.verifier_model.clone(),
            reasoning_effort: ctx.config.verifier_reasoning_effort,
            max_tokens: ctx.config.verifier_max_tokens,
            session_id: Some(ctx.session_id.to_owned()),
            timeout_ms: ctx.config.verifier_timeout_ms,
        };

        let failure_detail = match ctx
            .peer
            .call::<_, HostCompleteResult>(HOST_METHOD_COMPLETE, &complete_params, Some(ctx.cancel))
            .await
        {
            Ok(completion) => {
                match parse_verdict(&completion.content, completion.stop_reason.as_deref()) {
                    Ok(verdict) => return commit_goal_verdict(ctx, &identity, &verdict).await,
                    Err(err) => format!("invalid verifier verdict: {err:#}"),
                }
            }
            Err(err) if err.code == REQUEST_CANCELLED => return Err(err),
            Err(err) => {
                let message = &err.message;
                format!("host/complete failed: {message}")
            }
        };

        if let Some(stopped) =
            record_verifier_failure(ctx, &identity, &failure_detail, &mut local_errors)
        {
            return Ok(stopped);
        }
    }
}

fn enforce_budget_caps(ctx: &GoalStopContext<'_>, identity: &GoalIdentity) -> ActiveGoalCheck {
    let mut guard = lock_unpoisoned(ctx.runtime);
    let Ok(Some(mut state)) = guard.store.load(ctx.session_id) else {
        return ActiveGoalCheck::Stopped(PluginHookResult::default());
    };
    if !identity.matches_active(&state) {
        return ActiveGoalCheck::Stopped(PluginHookResult::default());
    }
    let now_ms = now_epoch_ms();
    let elapsed_secs = state.elapsed_secs(now_ms);
    let Some(cap_reason) = check_budget_caps(&state, elapsed_secs) else {
        return ActiveGoalCheck::Proceed(state);
    };
    state.mark_terminal(
        GoalStatus::Blocked,
        cap_reason.clone(),
        format!("[budget] {cap_reason}"),
        now_ms,
    );
    if let Err(err) = guard.store.save(ctx.session_id, &state) {
        emit_log(
            ctx.peer,
            HostLogLevel::Warn,
            format!("failed to persist budget-capped goal state: {err:#}"),
        );
    }
    let effect = GoalLifecycleEffect::Deactivated {
        session_id: ctx.session_id.to_owned(),
    };
    apply_lifecycle_effect(&mut guard, ctx.peer, &effect);
    ActiveGoalCheck::Stopped(PluginHookResult {
        block: false,
        reason: None,
        system_message: Some(format!("Goal stopped: {cap_reason}")),
        hook_specific_output: None,
    })
}

async fn commit_goal_verdict(
    ctx: &GoalStopContext<'_>,
    identity: &GoalIdentity,
    verdict: &GoalVerdict,
) -> std::result::Result<PluginHookResult, RpcError> {
    if let Some(terminal_status) = verdict.verdict.into_terminal_status() {
        return Ok(commit_terminal_verdict(
            ctx,
            identity,
            terminal_status,
            verdict,
        ));
    }

    let still_active = {
        let guard = lock_unpoisoned(ctx.runtime);
        matches!(
            guard.store.load(ctx.session_id),
            Ok(Some(state)) if identity.matches_active(&state)
        )
    };
    if !still_active {
        return Ok(PluginHookResult::default());
    }

    // Start the next goal round as a fresh turn via `host/enqueue_prompt` with
    // `steer_if_busy: false` so `SessionWorker` queues it directly into the next turn rather than
    // mid-turn steering (which is already drained by the time `Stop` runs), and multi-round goals
    // do not trip `AgentConfig::max_stop_blocks`.
    let enqueue_params = HostEnqueuePromptParams {
        prompt: verdict.effective_next_step(),
        session_id: Some(ctx.session_id.to_owned()),
        source: Some(notice_key(ctx.session_id)),
        wake_if_idle: true,
        steer_if_busy: false,
    };
    let enqueue_failure = match ctx
        .peer
        .call::<_, HostEnqueuePromptResult>(
            HOST_METHOD_ENQUEUE_PROMPT,
            &enqueue_params,
            Some(ctx.cancel),
        )
        .await
    {
        Ok(res) if res.accepted => None,
        Ok(res) => {
            let delivery = res.delivery;
            Some(format!(
                "host/enqueue_prompt was not accepted (delivery={delivery:?})"
            ))
        }
        Err(err) if err.code == REQUEST_CANCELLED => return Err(err),
        Err(err) => {
            let message = &err.message;
            Some(format!("host/enqueue_prompt failed: {message}"))
        }
    };

    if let Some(detail) = enqueue_failure {
        return Ok(deactivate_on_enqueue_failure(ctx, identity, &detail));
    }

    let mut guard = lock_unpoisoned(ctx.runtime);
    let Ok(Some(mut state)) = guard.store.load(ctx.session_id) else {
        return Ok(PluginHookResult::default());
    };
    if !identity.matches_active(&state) {
        return Ok(PluginHookResult::default());
    }

    state.consecutive_errors = 0;
    state.last_verdict_reason = Some(verdict.effective_reason());
    state.rounds_started = state.rounds_started.saturating_add(1);
    if let Err(err) = guard.store.save(ctx.session_id, &state) {
        emit_log(
            ctx.peer,
            HostLogLevel::Warn,
            format!("failed to persist goal progress: {err:#}"),
        );
    }
    let effect = GoalLifecycleEffect::Activated {
        session_id: ctx.session_id.to_owned(),
        started_at_ms: state.started_at_ms,
        rounds_started: state.rounds_started,
        max_rounds: state.max_rounds,
    };
    apply_lifecycle_effect(&mut guard, ctx.peer, &effect);
    Ok(PluginHookResult::default())
}

fn commit_terminal_verdict(
    ctx: &GoalStopContext<'_>,
    identity: &GoalIdentity,
    terminal_status: GoalStatus,
    verdict: &GoalVerdict,
) -> PluginHookResult {
    let mut guard = lock_unpoisoned(ctx.runtime);
    let Ok(Some(mut state)) = guard.store.load(ctx.session_id) else {
        return PluginHookResult::default();
    };
    if !identity.matches_active(&state) {
        return PluginHookResult::default();
    }

    state.consecutive_errors = 0;
    let reason = verdict.effective_reason();
    state.mark_terminal(
        terminal_status,
        reason.clone(),
        format!("[{terminal_status}] {reason}"),
        now_epoch_ms(),
    );
    if let Err(err) = guard.store.save(ctx.session_id, &state) {
        emit_log(
            ctx.peer,
            HostLogLevel::Warn,
            format!("failed to persist terminal goal state: {err:#}"),
        );
    }
    let effect = GoalLifecycleEffect::Deactivated {
        session_id: ctx.session_id.to_owned(),
    };
    apply_lifecycle_effect(&mut guard, ctx.peer, &effect);
    PluginHookResult {
        block: false,
        reason: None,
        system_message: Some(format!("Goal {terminal_status}: {reason}")),
        hook_specific_output: None,
    }
}

fn deactivate_on_enqueue_failure(
    ctx: &GoalStopContext<'_>,
    identity: &GoalIdentity,
    detail: &str,
) -> PluginHookResult {
    let session_id = ctx.session_id;
    emit_log(
        ctx.peer,
        HostLogLevel::Warn,
        format!("failed to enqueue next goal round for `{session_id}`: {detail}"),
    );
    let mut guard = lock_unpoisoned(ctx.runtime);
    let (matched_active, other_active) = match guard.store.load(session_id) {
        Ok(Some(mut state)) if identity.matches_active(&state) => {
            state.consecutive_errors = 0;
            state.mark_terminal(
                GoalStatus::Blocked,
                detail.to_owned(),
                format!("[blocked] {detail}"),
                now_epoch_ms(),
            );
            if let Err(err) = guard.store.save(session_id, &state) {
                emit_log(
                    ctx.peer,
                    HostLogLevel::Warn,
                    format!("failed to persist enqueue-failure goal state: {err:#}"),
                );
            }
            (true, false)
        }
        Ok(Some(state)) if state.status.is_active() => (false, true),
        _ => (false, false),
    };

    if matched_active || (!other_active && guard.active_sessions.contains(session_id)) {
        let effect = GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        };
        apply_lifecycle_effect(&mut guard, ctx.peer, &effect);
    }

    if matched_active {
        PluginHookResult {
            block: false,
            reason: None,
            system_message: Some(format!("Goal stopped: {detail}")),
            hook_specific_output: None,
        }
    } else {
        PluginHookResult::default()
    }
}

fn record_verifier_failure(
    ctx: &GoalStopContext<'_>,
    identity: &GoalIdentity,
    detail: &str,
    local_errors: &mut u32,
) -> Option<PluginHookResult> {
    let session_id = ctx.session_id;
    let mut guard = lock_unpoisoned(ctx.runtime);
    let Ok(Some(mut state)) = guard.store.load(session_id) else {
        return Some(PluginHookResult::default());
    };
    if !identity.matches_active(&state) {
        return Some(PluginHookResult::default());
    }

    *local_errors = state
        .consecutive_errors
        .max(*local_errors)
        .saturating_add(1);
    let errors = *local_errors;
    state.consecutive_errors = errors;
    let hit_cap = errors >= MAX_CONSECUTIVE_VERIFIER_ERRORS;
    if hit_cap {
        let reason = format!("verifier failed {errors} consecutive times (last: {detail})");
        state.mark_terminal(
            GoalStatus::Blocked,
            reason.clone(),
            format!("[blocked] {reason}"),
            now_epoch_ms(),
        );
    }

    if let Err(err) = guard.store.save(session_id, &state) {
        emit_log(
            ctx.peer,
            HostLogLevel::Warn,
            format!("failed to persist verifier error state: {err:#}"),
        );
    }
    emit_log(
        ctx.peer,
        HostLogLevel::Warn,
        format!("goal verifier error for `{session_id}`: {detail}"),
    );

    if hit_cap {
        let effect = GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        };
        apply_lifecycle_effect(&mut guard, ctx.peer, &effect);
        return Some(PluginHookResult {
            block: false,
            reason: None,
            system_message: Some(format!(
                "Goal blocked after {errors} consecutive verifier failures (last: {detail})."
            )),
            hook_specific_output: None,
        });
    }

    None
}

async fn evaluate_completeness_gate(
    gate: &CompletenessGateConfig,
    input: &HookInput,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<PluginHookResult, RpcError> {
    if input.stop_block_count.unwrap_or(0) >= gate.effective_max_stop_blocks() {
        return Ok(PluginHookResult::default());
    }

    let prompt = build_completeness_gate_prompt(
        input.prompt.as_deref(),
        input.last_assistant_message.as_deref(),
        &input.recent_messages,
        gate.prompt.as_deref(),
    );
    let system = gate
        .system
        .clone()
        .unwrap_or_else(|| COMPLETENESS_GATE_SYSTEM_PROMPT.to_owned());

    let complete_params = HostCompleteParams {
        prompt,
        system: Some(system),
        profile: gate.profile.clone(),
        model: gate.model.clone(),
        reasoning_effort: gate.reasoning_effort,
        max_tokens: gate.max_tokens,
        session_id: input.session_id.clone(),
        timeout_ms: gate.timeout_ms,
    };

    let completion = match peer
        .call::<_, HostCompleteResult>(HOST_METHOD_COMPLETE, &complete_params, Some(cancel))
        .await
    {
        Ok(result) => result,
        Err(err) if err.code == REQUEST_CANCELLED => return Err(err),
        Err(err) => {
            emit_log(
                peer,
                HostLogLevel::Warn,
                format!("completeness gate host/complete failed: {}", err.message),
            );
            return Ok(PluginHookResult::default());
        }
    };

    let verdict = match parse_verdict(&completion.content, completion.stop_reason.as_deref()) {
        Ok(verdict) => verdict,
        Err(err) => {
            emit_log(
                peer,
                HostLogLevel::Warn,
                format!("completeness gate returned invalid verdict: {err:#}"),
            );
            return Ok(PluginHookResult::default());
        }
    };

    match verdict.verdict {
        VerdictKind::Continue => Ok(PluginHookResult {
            block: true,
            reason: Some(verdict.effective_next_step()),
            system_message: None,
            hook_specific_output: None,
        }),
        VerdictKind::Completed | VerdictKind::Blocked | VerdictKind::Impossible => {
            Ok(PluginHookResult::default())
        }
    }
}

fn check_budget_caps(state: &GoalState, elapsed_secs: u64) -> Option<String> {
    if let Some(max_rounds) = state.max_rounds
        && state.rounds_started >= max_rounds
    {
        let rounds = state.rounds_started;
        return Some(format!("round budget reached ({rounds} / {max_rounds})"));
    }
    if let Some(max_duration) = state.max_duration_secs
        && elapsed_secs >= max_duration
    {
        return Some(format!(
            "duration budget reached ({elapsed_secs}s / {max_duration}s)"
        ));
    }
    if let Some(cap) = state.max_cost_usd
        && state.cumulative_cost_usd >= cap
    {
        return Some(format!(
            "cost budget reached (${:.4} / ${cap:.4})",
            state.cumulative_cost_usd
        ));
    }
    None
}

fn handle_session_end(
    input: &HookInput,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> PluginHookResult {
    if input.reason.as_deref() != Some(SESSION_END_REASON_CLOSE) || input.is_subagent == Some(true)
    {
        return PluginHookResult::default();
    }
    let Some(session_id) = trim_non_empty(input.session_id.as_deref()) else {
        return PluginHookResult::default();
    };

    let mut guard = lock_unpoisoned(runtime);
    let was_tracked = guard.active_sessions.contains(session_id);
    let was_active = match guard.store.load(session_id) {
        Ok(Some(mut state)) if state.status.is_active() => {
            state.status = GoalStatus::Paused;
            if let Err(err) = guard.store.save(session_id, &state) {
                emit_log(
                    peer,
                    HostLogLevel::Warn,
                    format!("failed to pause goal state on SessionEnd for `{session_id}`: {err:#}"),
                );
            }
            true
        }
        Ok(_) => false,
        Err(err) => {
            emit_log(
                peer,
                HostLogLevel::Warn,
                format!("failed to load goal state on SessionEnd for `{session_id}`: {err:#}"),
            );
            false
        }
    };

    if was_active || was_tracked {
        let effect = GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        };
        apply_lifecycle_effect(&mut guard, peer, &effect);
    }

    PluginHookResult::default()
}

fn apply_lifecycle_effect(
    state: &mut RuntimeState,
    peer: &PeerHandle,
    effect: &GoalLifecycleEffect,
) {
    match effect {
        GoalLifecycleEffect::None => return,
        GoalLifecycleEffect::Activated {
            session_id,
            started_at_ms,
            rounds_started,
            max_rounds,
        } => {
            _ = state.active_sessions.insert(session_id.clone());
            let message = match max_rounds {
                Some(cap) => format!("Goal active ({rounds_started}/{cap})"),
                None => format!("Goal active (round {rounds_started})"),
            };
            _ = peer.send_notification_serialize(
                HOST_METHOD_NOTICE,
                &HostNoticeParams {
                    key: notice_key(session_id),
                    message: Some(message),
                    started_at_ms: Some(*started_at_ms),
                    severity: PluginNoticeSeverity::Accent,
                    session_id: Some(session_id.clone()),
                },
            );
        }
        GoalLifecycleEffect::Deactivated { session_id } => {
            _ = state.active_sessions.remove(session_id);
            clear_goal_notice(peer, session_id);
        }
    }

    _ = peer.send_notification_serialize(
        HOST_METHOD_STANDING_STATE,
        &HostStandingStateParams {
            active_count: state.active_sessions.len(),
        },
    );
}

fn clear_goal_notice(peer: &PeerHandle, session_id: &str) {
    _ = peer.send_notification_serialize(
        HOST_METHOD_NOTICE,
        &HostNoticeParams {
            key: notice_key(session_id),
            message: None,
            started_at_ms: None,
            severity: PluginNoticeSeverity::Accent,
            session_id: Some(session_id.to_owned()),
        },
    );
}

fn notice_key(session_id: &str) -> String {
    format!("goal:{session_id}")
}

fn emit_log(peer: &PeerHandle, level: HostLogLevel, message: String) {
    _ = peer.send_notification_serialize(
        HOST_METHOD_LOG,
        &HostLogParams {
            level,
            message,
            target: Some(PLUGIN_NAME.to_owned()),
        },
    );
}

#[cfg(test)]
mod tests;
