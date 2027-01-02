//! Host RPC request handlers for workspace plugin callbacks.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use ox_core::agent::{CancellationToken, PermissionHandler};
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::mailbox::{MailboxError, PeerSessionRecord};
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, PreToolUseDecision, SessionMode,
    evaluate_permission_request, evaluate_pre_tool_use, evaluate_tool_permission,
    format_permission_denied, format_plan_mode_tool_disabled,
};
use ox_core::plugin::{
    EnqueueDelivery, HostAskPermissionParams, HostAskPermissionResult, HostCompleteParams,
    HostEnqueuePromptParams, HostEnqueuePromptResult, HostInvokeToolParams, HostInvokeToolResult,
    HostListCommandsParams, HostListCommandsResult, HostListPeersParams, HostListPeersResult,
    HostSelectParams, HostSelectResult, HostSendMessageParams, HostSendMessageResult, RpcError,
};
use ox_core::subagent::{AgentSpawner, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool, TeamHandle};
use ox_core::tools::{Tool as _, ToolContext, ToolRegistry};
use ox_sys::sync::read_unpoisoned;
use serde_json::Value;

use super::WorkspaceHostCallback;

struct LiveToolTargets {
    tools: Option<Arc<ToolRegistry>>,
    base_spawner: Option<AgentSpawner>,
    team: Option<Arc<TeamHandle>>,
}

impl LiveToolTargets {
    fn resolve(
        is_subagent: bool,
        tools: Option<Arc<ToolRegistry>>,
        base_spawner: Option<AgentSpawner>,
        team: Option<Arc<TeamHandle>>,
    ) -> Self {
        let subagent_allowed = is_subagent
            && tools
                .as_ref()
                .is_some_and(|registry| registry.get(INVOKE_SUBAGENT_TOOL_NAME).is_some());
        let base_spawner = subagent_allowed.then_some(base_spawner).flatten();
        let team = base_spawner.is_some().then_some(team).flatten();
        Self {
            tools,
            base_spawner,
            team,
        }
    }
}

struct ResolvedInvokeToolContext {
    workdir: PathBuf,
    trusted: Option<bool>,
    hooks: HookRunner,
    handler: Option<Arc<dyn PermissionHandler>>,
    subagent_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Arc<RwLock<SessionMode>>,
}

impl ResolvedInvokeToolContext {
    fn current_session_mode(&self) -> SessionMode {
        *read_unpoisoned(&self.session_mode)
    }
}

impl WorkspaceHostCallback {
    pub(super) async fn handle_ask_permission(
        &self,
        plugin_name: &str,
        perm: HostAskPermissionParams,
    ) -> Result<Value, RpcError> {
        let session_ctx = self.session_context(perm.session_id.as_deref());
        let (workdir, trusted, hooks, handler, session_mode) = if let Some(ctx) = session_ctx {
            let mode = *read_unpoisoned(&ctx.context.session_mode);
            (
                ctx.context.workdir,
                ctx.context.trusted,
                ctx.context.hooks.without_plugin(plugin_name),
                Some(ctx.permission_handler),
                mode,
            )
        } else {
            let state = self.read_state();
            let hooks = state
                .hooks
                .as_ref()
                .map(|runner| runner.without_plugin(plugin_name))
                .unwrap_or_default();
            let mode = *read_unpoisoned(&state.session_mode);
            (
                state.workdir.clone(),
                state.trusted,
                hooks,
                state.permission_handler.clone(),
                mode,
            )
        };
        let session_id = perm.session_id.or_else(|| self.current_session_id());
        let gate_ctx = PermissionGateContext {
            cwd: &workdir,
            trusted,
            session_id: session_id.as_deref(),
            session_mode,
            hooks: &hooks,
            handler: handler.as_deref(),
            user_prompt: None,
            model: None,
            provider: None,
            cancel: None,
        };
        let request = PermissionRequest::new(&perm.tool_name, &perm.arguments)
            .with_reason(perm.reason.as_deref());
        let outcome = evaluate_permission_request(&gate_ctx, &request).await;
        let result = HostAskPermissionResult {
            decision: outcome.decision,
            reason: outcome.reason,
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize permission result: {err}"))
        })
    }

    pub(super) async fn handle_invoke_tool(
        &self,
        plugin_name: &str,
        invoke: HostInvokeToolParams,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, RpcError> {
        ensure_not_cancelled(cancel.as_ref())?;

        let is_subagent = invoke.name == INVOKE_SUBAGENT_TOOL_NAME;
        let requested_session_id = invoke.session_id;
        let (resolved, initial_targets) = self.resolve_invoke_tool_context(
            plugin_name,
            requested_session_id.as_deref(),
            is_subagent,
        );
        let session_id = requested_session_id
            .clone()
            .or_else(|| self.current_session_id());
        let session_mode = resolved.current_session_mode();
        let mut arguments = invoke.arguments;
        let read_only = resolve_invoke_tool_read_only(
            &invoke.name,
            &arguments,
            initial_targets.tools.as_deref(),
            initial_targets.base_spawner.as_ref(),
        );

        if session_mode == SessionMode::Plan && read_only != Some(true) {
            return invoke_tool_error_json(format_plan_mode_tool_disabled(&invoke.name, false));
        }

        let pre_gate_ctx = PermissionGateContext {
            cwd: &resolved.workdir,
            trusted: resolved.trusted,
            session_id: session_id.as_deref(),
            session_mode,
            hooks: &resolved.hooks,
            handler: resolved.handler.as_deref(),
            user_prompt: None,
            model: None,
            provider: None,
            cancel: cancel.as_ref(),
        };
        let pre_decision =
            evaluate_pre_tool_use(&pre_gate_ctx, &invoke.name, &mut arguments, read_only).await;
        ensure_not_cancelled(cancel.as_ref())?;
        if let PreToolUseDecision::Block { message } = pre_decision {
            return invoke_tool_error_json(message);
        }

        // Re-read live mode, tools, and spawner after awaiting PreToolUse so a concurrent mode
        // switch or plugin restart cannot bypass Plan or Manual enforcement or use a stale spawner.
        let session_mode = resolved.current_session_mode();
        let live_targets = self.resolve_live_targets(requested_session_id.as_deref(), is_subagent);
        let read_only = resolve_invoke_tool_read_only(
            &invoke.name,
            &arguments,
            live_targets.tools.as_deref(),
            live_targets.base_spawner.as_ref(),
        );
        if session_mode == SessionMode::Plan && read_only != Some(true) {
            return invoke_tool_error_json(format_plan_mode_tool_disabled(&invoke.name, false));
        }

        let perm_gate_ctx = PermissionGateContext {
            session_mode,
            ..pre_gate_ctx
        };
        let perm_request =
            PermissionRequest::new(&invoke.name, &arguments).with_read_only(read_only);
        let perm_outcome = evaluate_tool_permission(&perm_gate_ctx, &perm_request).await;
        ensure_not_cancelled(cancel.as_ref())?;
        if perm_outcome.decision != PermissionDecision::Allow {
            return invoke_tool_error_json(format_permission_denied(
                perm_outcome.decision,
                perm_outcome.reason.as_deref(),
            ));
        }

        execute_resolved_tool(ResolvedToolDispatch {
            resolved,
            live_targets,
            tool_name: &invoke.name,
            arguments,
            session_id,
            session_mode,
            cancel,
        })
        .await
    }

    pub(super) async fn handle_complete(
        &self,
        complete: HostCompleteParams,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, RpcError> {
        let (state_wire, state_model, state_resolver) =
            if let Some(ctx) = self.session_context(complete.session_id.as_deref()) {
                (
                    ctx.context.wire,
                    ctx.context.model,
                    ctx.context.model_resolver,
                )
            } else {
                let state = self.read_state();
                (
                    Arc::clone(&state.wire),
                    state.model.clone(),
                    state.model_resolver.clone(),
                )
            };
        let result = ox_core::agent::run_host_complete_cancellable(
            state_wire,
            &state_model,
            &complete,
            state_resolver.as_deref(),
            cancel,
        )
        .await
        .map_err(|err| match err {
            ox_core::agent::HostCompleteError::InvalidParams(msg) => RpcError::invalid_params(msg),
            ox_core::agent::HostCompleteError::Internal(msg) => RpcError::internal_error(msg),
            ox_core::agent::HostCompleteError::Cancelled => {
                RpcError::request_cancelled("completion cancelled")
            }
        })?;
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize completion result: {err}"))
        })
    }

    pub(super) async fn handle_send_message(
        &self,
        plugin_name: &str,
        params: HostSendMessageParams,
    ) -> Result<Value, RpcError> {
        let to = params.to.trim();
        if to.is_empty() {
            return Err(RpcError::invalid_params("`to` must not be empty"));
        }
        if params.body.trim().is_empty() {
            return Err(RpcError::invalid_params("`body` must not be empty"));
        }
        let from = match params.from.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(RpcError::invalid_params("`from` must not be empty"));
                }
                trimmed
            }
            None => plugin_name,
        };

        let mailbox = self.resolve_mailbox(params.session_id.as_deref());
        let Some(mailbox) = mailbox else {
            return Err(RpcError::invalid_params("no active agent mailbox"));
        };

        let delivered_to = mailbox
            .send_any(from, to, params.body)
            .await
            .map_err(|err| match err {
                MailboxError::UnknownPeer(_) | MailboxError::EmptyBody => {
                    RpcError::invalid_params(err.to_string())
                }
                MailboxError::UnreachablePeer { .. } => RpcError::internal_error(err.to_string()),
            })?
            .into_iter()
            .map(|msg| msg.to)
            .collect();

        serde_json::to_value(HostSendMessageResult { delivered_to }).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize send_message result: {err}"))
        })
    }

    pub(super) async fn handle_list_peers(
        &self,
        params: HostListPeersParams,
    ) -> Result<Value, RpcError> {
        let mailbox = self.resolve_mailbox(params.session_id.as_deref());
        let (peers, sessions) = match mailbox {
            Some(mailbox) => {
                let peer_list = mailbox.list_all_peers().await;
                let peers = peer_list.all_peer_ids();
                let sessions = peer_list
                    .sessions
                    .iter()
                    .map(PeerSessionRecord::to_peer_session_info)
                    .collect();
                (peers, sessions)
            }
            None => (Vec::new(), Vec::new()),
        };
        serde_json::to_value(HostListPeersResult { peers, sessions }).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize list_peers result: {err}"))
        })
    }

    pub(super) async fn handle_enqueue_prompt(
        &self,
        plugin_name: &str,
        mut params: HostEnqueuePromptParams,
    ) -> Result<Value, RpcError> {
        if params.prompt.trim().is_empty() {
            return Err(RpcError::invalid_params("`prompt` must not be empty"));
        }
        if params.session_id.is_none() {
            params.session_id = self.current_session_id();
        }
        if params.source.is_none() {
            params.source = Some(plugin_name.to_owned());
        }

        let handler = self.read_state().enqueue_prompt_handler.clone();
        let result = match handler {
            Some(handler) => {
                let delivery = handler(params).await.map_err(RpcError::internal_error)?;
                HostEnqueuePromptResult {
                    accepted: delivery != EnqueueDelivery::SessionNotFound,
                    delivery,
                }
            }
            None => HostEnqueuePromptResult {
                accepted: false,
                delivery: EnqueueDelivery::SessionNotFound,
            },
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize enqueue_prompt result: {err}"))
        })
    }

    pub(super) async fn handle_select(
        &self,
        params: HostSelectParams,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, RpcError> {
        let handler = self.read_state().select_handler.clone();
        let result = match handler {
            Some(handler) => handler(params, cancel).await?,
            None => HostSelectResult::unsupported(),
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize select result: {err}"))
        })
    }

    pub(super) async fn handle_list_commands(
        &self,
        params: HostListCommandsParams,
    ) -> Result<Value, RpcError> {
        let handler = self.read_state().list_commands_handler.clone();
        let result = match handler {
            Some(handler) => handler(params).await?,
            None => HostListCommandsResult::default(),
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize list_commands result: {err}"))
        })
    }

    fn resolve_invoke_tool_context(
        &self,
        plugin_name: &str,
        session_id: Option<&str>,
        is_subagent: bool,
    ) -> (ResolvedInvokeToolContext, LiveToolTargets) {
        if let Some(ctx) = self.session_context(session_id) {
            let hooks = ctx.context.hooks.without_plugin(plugin_name);
            let targets = LiveToolTargets::resolve(
                is_subagent,
                Some(ctx.context.tools),
                Some(ctx.context.base_spawner),
                ctx.context.team,
            );
            (
                ResolvedInvokeToolContext {
                    workdir: ctx.context.workdir,
                    trusted: ctx.context.trusted,
                    hooks,
                    handler: Some(ctx.permission_handler),
                    subagent_handler: ctx.context.subagent_permission_handler,
                    session_mode: ctx.context.session_mode,
                },
                targets,
            )
        } else {
            let state = self.read_state();
            let hooks = state
                .hooks
                .as_ref()
                .map(|runner| runner.without_plugin(plugin_name))
                .unwrap_or_default();
            let targets = LiveToolTargets::resolve(
                is_subagent,
                state.tools.clone(),
                state.base_spawner.clone(),
                state.team.clone(),
            );
            (
                ResolvedInvokeToolContext {
                    workdir: state.workdir.clone(),
                    trusted: state.trusted,
                    hooks,
                    handler: state.permission_handler.clone(),
                    subagent_handler: None,
                    session_mode: Arc::clone(&state.session_mode),
                },
                targets,
            )
        }
    }

    fn resolve_live_targets(&self, session_id: Option<&str>, is_subagent: bool) -> LiveToolTargets {
        if let Some(ctx) = self.session_context(session_id) {
            LiveToolTargets::resolve(
                is_subagent,
                Some(ctx.context.tools),
                Some(ctx.context.base_spawner),
                ctx.context.team,
            )
        } else {
            let state = self.read_state();
            LiveToolTargets::resolve(
                is_subagent,
                state.tools.clone(),
                state.base_spawner.clone(),
                state.team.clone(),
            )
        }
    }
}

fn ensure_not_cancelled(cancel: Option<&CancellationToken>) -> Result<(), RpcError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(RpcError::request_cancelled("tool invocation cancelled"));
    }
    Ok(())
}

fn resolve_invoke_tool_read_only(
    name: &str,
    arguments: &Value,
    tools: Option<&ToolRegistry>,
    base_spawner: Option<&AgentSpawner>,
) -> Option<bool> {
    if name == INVOKE_SUBAGENT_TOOL_NAME {
        return Some(base_spawner.zip(tools).is_some_and(|(spawner, registry)| {
            spawner.is_read_only_invocation(arguments, registry)
        }));
    }
    tools
        .and_then(|registry| registry.get(name))
        .map(|tool| tool.spec().read_only)
}

fn invoke_tool_error_json(content: String) -> Result<Value, RpcError> {
    let result = HostInvokeToolResult {
        content,
        is_error: true,
    };
    serde_json::to_value(result)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize tool result: {err}")))
}

struct ResolvedToolDispatch<'a> {
    resolved: ResolvedInvokeToolContext,
    live_targets: LiveToolTargets,
    tool_name: &'a str,
    arguments: Value,
    session_id: Option<String>,
    session_mode: SessionMode,
    cancel: Option<CancellationToken>,
}

async fn execute_resolved_tool(dispatch: ResolvedToolDispatch<'_>) -> Result<Value, RpcError> {
    let ctx = build_invoke_tool_context(
        dispatch.resolved.workdir,
        dispatch.resolved.trusted,
        dispatch.session_id,
        dispatch.cancel.clone(),
    );
    let outcome = if let Some(mut spawner) = dispatch.live_targets.base_spawner {
        spawner = spawner
            .with_hooks(dispatch.resolved.hooks)
            .with_max_stop_blocks(0);
        if dispatch.session_mode == SessionMode::Plan {
            spawner = spawner.with_session_mode_handle(Arc::new(RwLock::new(SessionMode::Plan)));
        }
        if let Some(handler) = dispatch
            .resolved
            .subagent_handler
            .or(dispatch.resolved.handler)
        {
            spawner = spawner.with_permission_handler(handler);
        }
        let tool = match dispatch.live_targets.team {
            Some(team) => InvokeSubagentTool::with_team(spawner, team),
            None => InvokeSubagentTool::new(spawner),
        };
        tool.execute(&ctx, dispatch.arguments).await
    } else {
        let Some(tools) = dispatch.live_targets.tools else {
            return Err(RpcError::internal_error("tool registry is not initialized"));
        };
        let tool_name = dispatch.tool_name;
        let Some(tool) = tools.get(tool_name) else {
            return Err(RpcError::invalid_params(format!(
                "tool not found: {tool_name}"
            )));
        };
        tool.execute(&ctx, dispatch.arguments).await
    };

    let result = match outcome {
        Ok(mut output) => {
            cleanup_invoke_tool_snapshots(std::mem::take(&mut output.file_changes)).await;
            HostInvokeToolResult {
                content: output.content,
                is_error: output.is_error,
            }
        }
        Err(err) => HostInvokeToolResult {
            content: err.to_string(),
            is_error: true,
        },
    };
    ensure_not_cancelled(dispatch.cancel.as_ref())?;
    serde_json::to_value(result)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize tool result: {err}")))
}

fn build_invoke_tool_context(
    workdir: PathBuf,
    trusted: Option<bool>,
    session_id: Option<String>,
    cancel: Option<CancellationToken>,
) -> ToolContext {
    let mut ctx = ToolContext::new(workdir);
    if let Some(trusted) = trusted {
        ctx = ctx.with_trusted(trusted);
    }
    if let Some(sid) = session_id {
        ctx = ctx.with_session_id(sid);
    }
    if let Some(cancel) = cancel {
        ctx = ctx.with_cancel(cancel);
    }
    ctx
}

async fn cleanup_invoke_tool_snapshots(file_changes: Vec<ox_core::plugin::FileChangeSnapshot>) {
    if !file_changes.is_empty() {
        _ = tokio::task::spawn_blocking(move || {
            ox_core::session::cleanup_staged_file_snapshots(&file_changes);
        })
        .await;
    }
}
