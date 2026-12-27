//! Bidirectional NDJSON-RPC 2.0 server loop and dispatch for `ox-plugin-goal`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    ConcurrentAction, PeerHandle, REQUEST_CANCELLED, Response, RpcError, parse_optional_params,
    parse_params, serve_ndjson_bidirectional,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HOST_METHOD_COMPLETE, HOST_METHOD_LOG,
    HOST_METHOD_NOTICE, HOST_METHOD_STANDING_STATE, HookErrorPolicy, HookEvent, HookInput,
    HostCompleteParams, HostCompleteResult, HostLogLevel, HostLogParams, HostNoticeParams,
    HostStandingStateParams, InitializeParams, PluginCapabilities, PluginHookResult,
    PluginHookSubscription, PluginManifest, PluginNoticeSeverity, ToolCallParams,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::commands::{
    GOAL_COMMAND_NAME, GoalLifecycleEffect, execute_goal_command, goal_command_spec,
};
use crate::config::{CompletenessGateConfig, GoalConfig};
use crate::state::{GoalState, GoalStatus, GoalStore, now_epoch_ms};
use crate::tools::{execute_tool_call, tool_definitions};
use crate::verdict::{
    COMPLETENESS_GATE_SYSTEM_PROMPT, GOAL_VERIFIER_SYSTEM_PROMPT, VerdictKind,
    build_completeness_gate_prompt, build_goal_verifier_prompt, parse_verdict,
};

const PLUGIN_NAME: &str = "ox-plugin-goal";
const GOAL_NOTICE_KEY: &str = "goal";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct RuntimeState {
    config: GoalConfig,
    store: GoalStore,
    active_sessions: HashSet<String>,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W, initial_config: GoalConfig) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_with_overlays(reader, writer, initial_config, Vec::new()).await
}

/// Serves NDJSON-RPC 2.0 plugin requests with a global `base_config` and layered
/// `overlay_configs`.
pub async fn serve_with_overlays<R, W>(
    reader: R,
    writer: W,
    base_config: GoalConfig,
    overlay_configs: Vec<GoalConfig>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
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
            let id = req
                .id
                .expect("serve_ndjson_bidirectional filters notifications");
            let params = req.params.unwrap_or(Value::Null);

            match req.method.as_str() {
                "initialize" => {
                    match handle_initialize(params, &base_config, &overlay_configs, &runtime) {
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
    for overlay in overlays {
        effective.merge_override(overlay.clone());
    }
    effective.validate()?;
    Ok(effective)
}

fn handle_initialize(
    params: Value,
    startup_base: &GoalConfig,
    overlay_configs: &[GoalConfig],
    runtime: &Mutex<RuntimeState>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<GoalConfig> = parse_optional_params("initialize", params)?;

    let mut candidate_base = startup_base.clone();
    if !parsed.config.is_empty() {
        candidate_base.merge_override(parsed.config);
    }
    let effective = compose_effective(&candidate_base, overlay_configs)
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    let store = GoalStore::resolve(effective.state_dir.as_deref())
        .map_err(|err| RpcError::internal_error(err.to_string()))?;

    let mut state = lock_unpoisoned(runtime);
    state.config = effective;
    state.store = store;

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
        ],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

fn handle_command_invoke(
    params: Value,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> std::result::Result<ox_protocol::plugin::PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;
    if invoke.name != GOAL_COMMAND_NAME {
        return Err(RpcError::invalid_params(format!(
            "unknown command `{}`",
            invoke.name
        )));
    }

    let (output, effect, active_count) = {
        let mut guard = lock_unpoisoned(runtime);
        let (output, effect) = execute_goal_command(&invoke, &guard.config, &guard.store)
            .map_err(|err| RpcError::invalid_params(err.to_string()))?;
        let active_count = apply_effect_to_set(&mut guard.active_sessions, &effect);
        (output, effect, active_count)
    };

    emit_lifecycle_notifications(peer, &effect, active_count);
    Ok(output)
}

fn handle_tool_call(
    params: Value,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> std::result::Result<ox_protocol::plugin::ToolCallResult, RpcError> {
    let call: ToolCallParams = parse_params("tool/call", params)?;
    let (result, effect, active_count) = {
        let mut guard = lock_unpoisoned(runtime);
        let (result, effect) = execute_tool_call(&call, &guard.store)
            .map_err(|err| RpcError::invalid_params(err.to_string()))?;
        let active_count = apply_effect_to_set(&mut guard.active_sessions, &effect);
        (result, effect, active_count)
    };

    emit_lifecycle_notifications(peer, &effect, active_count);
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
        _ => Ok(PluginHookResult::default()),
    }
}

fn handle_turn_end(
    input: &HookInput,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> PluginHookResult {
    let Some(session_id) = input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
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
            state.cumulative_cost_usd += cost;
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
    let (config, store) = {
        let guard = lock_unpoisoned(runtime);
        (guard.config.clone(), guard.store.clone())
    };

    let session_id = input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(sid) = session_id {
        match store.load(sid) {
            Ok(Some(state)) if state.status.is_active() => {
                return evaluate_active_goal(
                    sid, state, input, &config, &store, runtime, peer, cancel,
                )
                .await;
            }
            Ok(_) => {}
            Err(err) => {
                emit_log(
                    peer,
                    HostLogLevel::Warn,
                    format!("failed to load goal state on Stop for `{sid}`: {err:#}"),
                );
            }
        }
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

#[expect(
    clippy::too_many_arguments,
    reason = "keeps Stop goal evaluation explicit without introducing an artificial parameter bag"
)]
async fn evaluate_active_goal(
    session_id: &str,
    mut state: GoalState,
    input: &HookInput,
    config: &GoalConfig,
    store: &GoalStore,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
    cancel: &CancellationToken,
) -> std::result::Result<PluginHookResult, RpcError> {
    let now_ms = now_epoch_ms();
    let elapsed_secs = state.elapsed_secs(now_ms);

    if let Some(cap_reason) = check_budget_caps(&state, elapsed_secs) {
        state.status = GoalStatus::Blocked;
        state.last_verdict_reason = Some(cap_reason.clone());
        state.push_note(format!("[budget] {cap_reason}"));
        if let Err(err) = store.save(session_id, &state) {
            emit_log(
                peer,
                HostLogLevel::Warn,
                format!("failed to persist budget-capped goal state: {err:#}"),
            );
        }
        deactivate_session(runtime, peer, session_id);
        return Ok(PluginHookResult {
            block: false,
            reason: None,
            system_message: Some(format!("Goal stopped: {cap_reason}")),
            hook_specific_output: None,
        });
    }

    let delay_secs = state.verifier_delay_secs(config.effective_max_backoff_secs());
    if delay_secs > 0 {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(RpcError::request_cancelled("goal cooldown cancelled"));
            }
            () = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
        }
    }

    let prompt = build_goal_verifier_prompt(
        &state,
        elapsed_secs,
        input.last_assistant_message.as_deref(),
        &input.recent_messages,
        config.verifier_prompt.as_deref(),
    );
    let system = config
        .verifier_system
        .clone()
        .unwrap_or_else(|| GOAL_VERIFIER_SYSTEM_PROMPT.to_owned());

    let complete_params = HostCompleteParams {
        prompt,
        system: Some(system),
        profile: state
            .verifier_profile
            .clone()
            .or_else(|| config.verifier_profile.clone()),
        model: state
            .verifier_model
            .clone()
            .or_else(|| config.verifier_model.clone()),
        reasoning_effort: config.verifier_reasoning_effort,
        max_tokens: config.verifier_max_tokens,
        session_id: Some(session_id.to_owned()),
        timeout_ms: config.verifier_timeout_ms,
    };

    let completion = match peer
        .call::<_, HostCompleteResult>(HOST_METHOD_COMPLETE, &complete_params, Some(cancel))
        .await
    {
        Ok(result) => result,
        Err(err) if err.code == REQUEST_CANCELLED => return Err(err),
        Err(err) => {
            return Ok(handle_verifier_failure(
                session_id,
                &mut state,
                store,
                peer,
                &format!("host/complete failed: {}", err.message),
            ));
        }
    };

    let verdict = match parse_verdict(&completion.content) {
        Ok(verdict) => verdict,
        Err(err) => {
            return Ok(handle_verifier_failure(
                session_id,
                &mut state,
                store,
                peer,
                &format!("invalid verifier verdict: {err:#}"),
            ));
        }
    };

    Ok(apply_goal_verdict(
        session_id, &mut state, &verdict, store, runtime, peer,
    ))
}

fn apply_goal_verdict(
    session_id: &str,
    state: &mut GoalState,
    verdict: &crate::verdict::GoalVerdict,
    store: &GoalStore,
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
) -> PluginHookResult {
    state.consecutive_errors = 0;
    let reason = verdict.effective_reason();
    state.last_verdict_reason = Some(reason.clone());

    match verdict.verdict {
        VerdictKind::Continue => {
            state.rounds_started = state.rounds_started.saturating_add(1);
            if let Err(err) = store.save(session_id, state) {
                emit_log(
                    peer,
                    HostLogLevel::Warn,
                    format!("failed to persist goal progress: {err:#}"),
                );
            }
            activate_session(
                runtime,
                peer,
                session_id,
                state.started_at_ms,
                state.rounds_started,
                state.max_rounds,
            );
            PluginHookResult {
                block: true,
                reason: Some(verdict.effective_next_step()),
                system_message: None,
                hook_specific_output: None,
            }
        }

        VerdictKind::Completed | VerdictKind::Blocked | VerdictKind::Impossible => {
            let terminal_status = match verdict.verdict {
                VerdictKind::Completed => GoalStatus::Completed,
                VerdictKind::Blocked => GoalStatus::Blocked,
                VerdictKind::Impossible => GoalStatus::Impossible,
                VerdictKind::Continue => unreachable!(),
            };
            state.status = terminal_status;
            state.push_note(format!("[{terminal_status}] {reason}"));
            if let Err(err) = store.save(session_id, state) {
                emit_log(
                    peer,
                    HostLogLevel::Warn,
                    format!("failed to persist terminal goal state: {err:#}"),
                );
            }
            deactivate_session(runtime, peer, session_id);
            PluginHookResult {
                block: false,
                reason: None,
                system_message: Some(format!("Goal {terminal_status}: {reason}")),
                hook_specific_output: None,
            }
        }
    }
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

    let verdict = match parse_verdict(&completion.content) {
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
    if state.rounds_started >= state.max_rounds {
        return Some(format!(
            "round budget reached ({} / {})",
            state.rounds_started, state.max_rounds
        ));
    }
    if elapsed_secs >= state.max_duration_secs {
        return Some(format!(
            "duration budget reached ({elapsed_secs}s / {}s)",
            state.max_duration_secs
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

fn handle_verifier_failure(
    session_id: &str,
    state: &mut GoalState,
    store: &GoalStore,
    peer: &PeerHandle,
    detail: &str,
) -> PluginHookResult {
    state.consecutive_errors = state.consecutive_errors.saturating_add(1);
    if let Err(err) = store.save(session_id, state) {
        emit_log(
            peer,
            HostLogLevel::Warn,
            format!("failed to persist verifier error counter: {err:#}"),
        );
    }
    emit_log(
        peer,
        HostLogLevel::Warn,
        format!("goal verifier error for `{session_id}`: {detail}"),
    );
    PluginHookResult {
        block: false,
        reason: None,
        system_message: Some(format!(
            "Goal verifier failed ({detail}); allowing stop (backoff active on next round)."
        )),
        hook_specific_output: None,
    }
}

fn apply_effect_to_set(
    active_sessions: &mut HashSet<String>,
    effect: &GoalLifecycleEffect,
) -> Option<usize> {
    match effect {
        GoalLifecycleEffect::None => None,
        GoalLifecycleEffect::Activated { session_id, .. } => {
            _ = active_sessions.insert(session_id.clone());
            Some(active_sessions.len())
        }
        GoalLifecycleEffect::Deactivated { session_id } => {
            _ = active_sessions.remove(session_id);
            Some(active_sessions.len())
        }
    }
}

fn activate_session(
    runtime: &Mutex<RuntimeState>,
    peer: &PeerHandle,
    session_id: &str,
    started_at_ms: i64,
    rounds_started: u32,
    max_rounds: u32,
) {
    let effect = GoalLifecycleEffect::Activated {
        session_id: session_id.to_owned(),
        started_at_ms,
        rounds_started,
        max_rounds,
    };
    let active_count = {
        let mut guard = lock_unpoisoned(runtime);
        apply_effect_to_set(&mut guard.active_sessions, &effect)
    };
    emit_lifecycle_notifications(peer, &effect, active_count);
}

fn deactivate_session(runtime: &Mutex<RuntimeState>, peer: &PeerHandle, session_id: &str) {
    let effect = GoalLifecycleEffect::Deactivated {
        session_id: session_id.to_owned(),
    };
    let active_count = {
        let mut guard = lock_unpoisoned(runtime);
        apply_effect_to_set(&mut guard.active_sessions, &effect)
    };
    emit_lifecycle_notifications(peer, &effect, active_count);
}

fn emit_lifecycle_notifications(
    peer: &PeerHandle,
    effect: &GoalLifecycleEffect,
    active_count: Option<usize>,
) {
    match effect {
        GoalLifecycleEffect::None => {}
        GoalLifecycleEffect::Activated {
            started_at_ms,
            rounds_started,
            max_rounds,
            ..
        } => {
            let notice = HostNoticeParams {
                key: GOAL_NOTICE_KEY.to_owned(),
                message: Some(format!("Goal active ({rounds_started}/{max_rounds})")),
                started_at_ms: Some(*started_at_ms),
                severity: PluginNoticeSeverity::Accent,
            };
            if let Ok(val) = serde_json::to_value(&notice) {
                _ = peer.send_notification(HOST_METHOD_NOTICE, Some(val));
            }
        }
        GoalLifecycleEffect::Deactivated { .. } => {
            let notice = HostNoticeParams {
                key: GOAL_NOTICE_KEY.to_owned(),
                message: None,
                started_at_ms: None,
                severity: PluginNoticeSeverity::Accent,
            };
            if let Ok(val) = serde_json::to_value(&notice) {
                _ = peer.send_notification(HOST_METHOD_NOTICE, Some(val));
            }
        }
    }

    if let Some(active_count) = active_count {
        let standing = HostStandingStateParams { active_count };
        if let Ok(val) = serde_json::to_value(standing) {
            _ = peer.send_notification(HOST_METHOD_STANDING_STATE, Some(val));
        }
    }
}

fn emit_log(peer: &PeerHandle, level: HostLogLevel, message: String) {
    let params = HostLogParams {
        level,
        message,
        target: Some(PLUGIN_NAME.to_owned()),
    };
    if let Ok(val) = serde_json::to_value(&params) {
        _ = peer.send_notification(HOST_METHOD_LOG, Some(val));
    }
}

#[cfg(test)]
mod tests;
