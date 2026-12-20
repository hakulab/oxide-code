//! Host callback implementation for workspace plugins.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use async_trait::async_trait;
use ox_core::agent::PermissionHandler;
use ox_core::client::Wire;
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::mailbox::{AgentMailbox, MailboxError, PeerSessionRecord, ROOT_PEER_ID};
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, PreToolUseDecision, SessionMode,
    evaluate_permission_request, evaluate_pre_tool_use, evaluate_tool_permission,
    format_permission_denied, format_plan_mode_tool_disabled,
};
use ox_core::plugin::{
    HOST_METHOD_LOG, HostAskPermissionParams, HostAskPermissionResult, HostCallback,
    HostCompleteParams, HostInvokeToolParams, HostInvokeToolResult, HostListPeersResult,
    HostLogLevel, HostLogParams, HostRequest, HostSendMessageParams, HostSendMessageResult,
    METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, PluginHint, PluginTaskEvent,
    RpcError, TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskStartedParams,
};
use ox_core::subagent::{
    AgentSpawner, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool, ModelResolver, TeamHandle,
};
use ox_core::tools::{Tool as _, ToolContext, ToolRegistry};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
struct ActivePluginTask {
    kind: String,
    label: String,
    output_path: Option<PathBuf>,
    agent_id: String,
}

struct WorkspaceState {
    workdir: PathBuf,
    trusted: Option<bool>,
    hooks: Option<HookRunner>,
    tools: Option<Arc<ToolRegistry>>,
    base_spawner: Option<AgentSpawner>,
    team: Option<Arc<TeamHandle>>,
    mailbox: Option<Arc<AgentMailbox>>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    session_mode: Arc<RwLock<SessionMode>>,
    wire: Arc<dyn Wire>,
    model: String,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    active_tasks: BTreeMap<(String, String), ActivePluginTask>,
}

#[derive(Clone)]
pub(crate) struct SessionContextUpdate {
    pub(crate) workdir: PathBuf,
    pub(crate) trusted: Option<bool>,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) base_spawner: AgentSpawner,
    pub(crate) session_mode: Arc<RwLock<SessionMode>>,
    pub(crate) wire: Arc<dyn Wire>,
    pub(crate) model: String,
    pub(crate) model_resolver: Option<Arc<dyn ModelResolver>>,
}

pub(super) struct ReloadedRuntimeUpdate {
    pub(super) hooks: HookRunner,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) base_spawner: AgentSpawner,
    pub(super) team: Option<Arc<TeamHandle>>,
    pub(super) trusted: Option<bool>,
    pub(super) wire: Arc<dyn Wire>,
    pub(super) model: String,
    pub(super) model_resolver: Option<Arc<dyn ModelResolver>>,
}

#[derive(Clone)]
struct SessionCallbackContext {
    context: SessionContextUpdate,
    permission_handler: Arc<dyn PermissionHandler>,
}

struct ResolvedInvokeToolContext {
    workdir: PathBuf,
    trusted: Option<bool>,
    hooks: HookRunner,
    handler: Option<Arc<dyn PermissionHandler>>,
    base_spawner: Option<AgentSpawner>,
    team: Option<Arc<TeamHandle>>,
    tools: Option<Arc<ToolRegistry>>,
    session_mode: Arc<RwLock<SessionMode>>,
}

impl ResolvedInvokeToolContext {
    fn current_session_mode(&self) -> SessionMode {
        *self
            .session_mode
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct WorkspaceHostCallback {
    state: RwLock<WorkspaceState>,
    sessions: RwLock<HashMap<String, SessionCallbackContext>>,
    session_id: Arc<RwLock<Option<String>>>,
    hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    task_event_tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
}

impl WorkspaceHostCallback {
    pub(crate) fn new(
        workdir: PathBuf,
        wire: Arc<dyn Wire>,
        model: String,
        model_resolver: Option<Arc<dyn ModelResolver>>,
        hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
    ) -> Self {
        Self {
            state: RwLock::new(WorkspaceState {
                workdir,
                trusted: None,
                hooks: None,
                tools: None,
                base_spawner: None,
                team: None,
                mailbox: None,
                permission_handler: None,
                session_mode: Arc::new(RwLock::new(SessionMode::default())),
                wire,
                model,
                model_resolver,
                active_tasks: BTreeMap::new(),
            }),
            sessions: RwLock::new(HashMap::new()),
            session_id: Arc::new(RwLock::new(None)),
            hint_tx,
            task_event_tx: None,
        }
    }

    #[must_use]
    pub(super) fn with_task_event_sender(
        mut self,
        tx: Option<mpsc::UnboundedSender<PluginTaskEvent>>,
    ) -> Self {
        self.task_event_tx = tx;
        self
    }

    fn read_state(&self) -> RwLockReadGuard<'_, WorkspaceState> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, WorkspaceState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_sessions(&self) -> RwLockReadGuard<'_, HashMap<String, SessionCallbackContext>> {
        self.sessions.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_sessions(&self) -> RwLockWriteGuard<'_, HashMap<String, SessionCallbackContext>> {
        self.sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn register_session(
        &self,
        session_id: String,
        context: SessionContextUpdate,
        permission_handler: Arc<dyn PermissionHandler>,
    ) {
        self.write_sessions().insert(
            session_id,
            SessionCallbackContext {
                context,
                permission_handler,
            },
        );
    }

    pub(crate) fn unregister_session(&self, session_id: &str) {
        self.write_sessions().remove(session_id);
    }

    fn session_context(&self, session_id: Option<&str>) -> Option<SessionCallbackContext> {
        let session_id = session_id?;
        self.read_sessions().get(session_id).cloned()
    }

    pub(crate) fn set_trusted(&self, trusted: Option<bool>) {
        self.write_state().trusted = trusted;
    }

    pub(crate) fn set_hooks(&self, hooks: HookRunner) {
        self.write_state().hooks = Some(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        self.write_state().tools = Some(tools);
    }

    pub(crate) fn set_base_spawner(&self, spawner: AgentSpawner) {
        self.write_state().base_spawner = Some(spawner);
    }

    pub(crate) fn set_team(&self, team: Option<Arc<TeamHandle>>) {
        self.write_state().team = team;
    }

    pub(crate) fn set_mailbox(&self, mailbox: Option<Arc<AgentMailbox>>) {
        self.write_state().mailbox = mailbox;
    }

    pub(crate) fn set_permission_handler(&self, handler: Arc<dyn PermissionHandler>) {
        self.write_state().permission_handler = Some(handler);
    }

    pub(super) fn update_reloaded_runtime(&self, update: ReloadedRuntimeUpdate) {
        let mut state = self.write_state();
        state.hooks = Some(update.hooks);
        state.tools = Some(update.tools);
        state.base_spawner = Some(update.base_spawner);
        state.team = update.team;
        state.trusted = update.trusted;
        state.wire = update.wire;
        state.model = update.model;
        state.model_resolver = update.model_resolver;
    }

    pub(crate) fn set_model_for_session(
        &self,
        session_id: &str,
        wire: Arc<dyn Wire>,
        model: String,
    ) {
        if let Some(entry) = self.write_sessions().get_mut(session_id) {
            entry.context.wire = Arc::clone(&wire);
            entry.context.model.clone_from(&model);
        }
        if self.current_session_id().as_deref() != Some(session_id) {
            return;
        }
        let mut state = self.write_state();
        state.wire = wire;
        state.model = model;
    }

    #[cfg(test)]
    pub(crate) fn session_model(&self, session_id: &str) -> Option<String> {
        self.read_sessions()
            .get(session_id)
            .map(|ctx| ctx.context.model.clone())
    }

    #[cfg(test)]
    pub(crate) fn session_mode_handle_for(
        &self,
        session_id: &str,
    ) -> Option<Arc<RwLock<SessionMode>>> {
        self.read_sessions()
            .get(session_id)
            .map(|ctx| Arc::clone(&ctx.context.session_mode))
    }

    pub(crate) fn session_mode_handle(&self) -> Arc<RwLock<SessionMode>> {
        Arc::clone(&self.read_state().session_mode)
    }

    pub(crate) fn session_id_handle(&self) -> Arc<RwLock<Option<String>>> {
        Arc::clone(&self.session_id)
    }

    fn current_session_id(&self) -> Option<String> {
        self.session_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn fail_plugin_tasks(&self, plugin_name: &str, reason: &str) {
        let (orphaned, mailbox) = {
            let mut state = self.write_state();
            let keys: Vec<(String, String)> = state
                .active_tasks
                .keys()
                .filter(|(plugin, _)| plugin == plugin_name)
                .cloned()
                .collect();
            let orphaned = keys
                .into_iter()
                .filter_map(|key| state.active_tasks.remove(&key).map(|task| (key, task)))
                .collect();
            (orphaned, state.mailbox.clone())
        };
        self.fail_orphaned_tasks(orphaned, mailbox.as_deref(), reason);
    }

    pub(crate) fn fail_all_tasks(&self, reason: &str) {
        let (orphaned, mailbox) = {
            let mut state = self.write_state();
            let orphaned = std::mem::take(&mut state.active_tasks)
                .into_iter()
                .collect();
            (orphaned, state.mailbox.clone())
        };
        self.fail_orphaned_tasks(orphaned, mailbox.as_deref(), reason);
    }

    fn fail_orphaned_tasks(
        &self,
        orphaned: Vec<((String, String), ActivePluginTask)>,
        mailbox: Option<&AgentMailbox>,
        reason: &str,
    ) {
        for ((plugin_name, task_id), task) in orphaned {
            let params = TaskFinishedParams {
                task_id,
                state: TaskFinalState::Failed,
                exit_code: None,
                summary: Some(reason.to_owned()),
            };
            if let Some(mailbox) = mailbox {
                deliver_task_completion(mailbox, &plugin_name, Some(&task), &params);
            }
            self.emit_task_event(PluginTaskEvent::Finished {
                plugin_name,
                params,
            });
        }
    }

    fn emit_task_event(&self, event: PluginTaskEvent) {
        if let Some(tx) = &self.task_event_tx {
            _ = tx.send(event);
        }
    }

    fn handle_notification_for(&self, plugin_name: &str, method: &str, params: Value) {
        match method {
            HOST_METHOD_LOG => {
                if let Ok(log_params) = serde_json::from_value::<HostLogParams>(params) {
                    emit_plugin_log(&log_params);
                }
            }

            METHOD_TASK_STARTED => match serde_json::from_value::<TaskStartedParams>(params) {
                Ok(started) => self.handle_task_started(plugin_name, started),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/started notification"
                    );
                }
            },

            METHOD_TASK_OUTPUT => match serde_json::from_value::<TaskOutputParams>(params) {
                Ok(output) => self.handle_task_output(plugin_name, output),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/output notification"
                    );
                }
            },

            METHOD_TASK_FINISHED => match serde_json::from_value::<TaskFinishedParams>(params) {
                Ok(finished) => self.handle_task_finished(plugin_name, finished),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/finished notification"
                    );
                }
            },

            _ => {}
        }
    }

    fn handle_task_started(&self, plugin_name: &str, params: TaskStartedParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/started notification with empty task_id"
            );
            return;
        }
        let agent_id = params
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(ROOT_PEER_ID)
            .to_owned();
        let entry = ActivePluginTask {
            kind: params.kind.clone(),
            label: params.label.clone(),
            output_path: params.output_path.clone(),
            agent_id,
        };
        _ = self
            .write_state()
            .active_tasks
            .insert((plugin_name.to_owned(), params.task_id.clone()), entry);
        self.emit_task_event(PluginTaskEvent::Started {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }

    fn handle_task_output(&self, plugin_name: &str, params: TaskOutputParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/output notification with empty task_id"
            );
            return;
        }
        self.emit_task_event(PluginTaskEvent::Output {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }

    fn handle_task_finished(&self, plugin_name: &str, params: TaskFinishedParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/finished notification with empty task_id"
            );
            return;
        }
        let (task, mailbox) = {
            let mut state = self.write_state();
            let task = state
                .active_tasks
                .remove(&(plugin_name.to_owned(), params.task_id.clone()));
            (task, state.mailbox.clone())
        };
        if let Some(mailbox) = &mailbox {
            deliver_task_completion(mailbox, plugin_name, task.as_ref(), &params);
        }
        self.emit_task_event(PluginTaskEvent::Finished {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }

    async fn handle_request_for(
        &self,
        plugin_name: &str,
        hook_plugin_name: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::Log(log_params)) => Ok(Self::handle_log(&log_params)),
            Some(HostRequest::AskPermission(perm)) => {
                self.handle_ask_permission(hook_plugin_name, perm).await
            }
            Some(HostRequest::InvokeTool(invoke)) => {
                self.handle_invoke_tool(hook_plugin_name, invoke).await
            }
            Some(HostRequest::Complete(complete)) => self.handle_complete(complete).await,
            Some(HostRequest::EmitHint(hint)) => Ok(self.handle_emit_hint(plugin_name, hint)),
            Some(HostRequest::SendMessage(msg)) => self.handle_send_message(plugin_name, msg).await,
            Some(HostRequest::ListPeers(_)) => self.handle_list_peers().await,
            None => Err(RpcError::method_not_found(method)),
        }
    }

    fn handle_log(log_params: &HostLogParams) -> Value {
        emit_plugin_log(log_params);
        json!({})
    }

    async fn handle_ask_permission(
        &self,
        plugin_name: &str,
        perm: HostAskPermissionParams,
    ) -> Result<Value, RpcError> {
        let session_ctx = self.session_context(perm.session_id.as_deref());
        let (workdir, trusted, hooks, handler, session_mode) = {
            let state = self.read_state();
            let hooks = state
                .hooks
                .as_ref()
                .map(|runner| runner.without_plugin(plugin_name))
                .unwrap_or_default();
            if let Some(ctx) = session_ctx {
                let mode = *ctx
                    .context
                    .session_mode
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                (
                    ctx.context.workdir,
                    ctx.context.trusted,
                    hooks,
                    Some(ctx.permission_handler),
                    mode,
                )
            } else {
                let mode = *state
                    .session_mode
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                (
                    state.workdir.clone(),
                    state.trusted,
                    hooks,
                    state.permission_handler.clone(),
                    mode,
                )
            }
        };
        let session_id = perm.session_id.or_else(|| self.current_session_id());
        let gate_ctx = PermissionGateContext {
            cwd: &workdir,
            trusted,
            session_id: session_id.as_deref(),
            session_mode,
            hooks: &hooks,
            handler: handler.as_deref(),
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

    async fn handle_invoke_tool(
        &self,
        plugin_name: &str,
        invoke: HostInvokeToolParams,
    ) -> Result<Value, RpcError> {
        let requested_session_id = invoke.session_id;
        let resolved = self.resolve_invoke_tool_context(
            plugin_name,
            requested_session_id.as_deref(),
            invoke.name == INVOKE_SUBAGENT_TOOL_NAME,
        );
        let session_id = requested_session_id
            .clone()
            .or_else(|| self.current_session_id());
        let session_mode = resolved.current_session_mode();
        let read_only = resolve_invoke_tool_read_only(&invoke.name, resolved.tools.as_deref());
        let mut arguments = invoke.arguments;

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
        };
        if let PreToolUseDecision::Block { message } =
            evaluate_pre_tool_use(&pre_gate_ctx, &invoke.name, &mut arguments, read_only).await
        {
            return invoke_tool_error_json(message);
        }

        // Re-read live mode and tool metadata after awaiting PreToolUse so a concurrent mode
        // switch or plugin restart cannot bypass Plan or Manual enforcement.
        let session_mode = resolved.current_session_mode();
        let live_tools = if resolved.base_spawner.is_some() {
            None
        } else {
            self.resolve_live_tools(requested_session_id.as_deref())
        };
        let read_only = resolve_invoke_tool_read_only(&invoke.name, live_tools.as_deref());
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
        if perm_outcome.decision != PermissionDecision::Allow {
            return invoke_tool_error_json(format_permission_denied(
                perm_outcome.decision,
                perm_outcome.reason.as_deref(),
            ));
        }

        let mut ctx = ToolContext::new(resolved.workdir);
        if let Some(trusted) = resolved.trusted {
            ctx = ctx.with_trusted(trusted);
        }
        if let Some(sid) = session_id {
            ctx = ctx.with_session_id(sid);
        }
        let outcome = if let Some(mut spawner) = resolved.base_spawner {
            spawner = spawner.with_hooks(resolved.hooks).with_max_stop_blocks(0);
            if let Some(handler) = resolved.handler {
                spawner = spawner.with_permission_handler(handler);
            }
            let tool = match resolved.team {
                Some(team) => InvokeSubagentTool::with_team(spawner, team),
                None => InvokeSubagentTool::new(spawner),
            };
            tool.execute(&ctx, arguments).await
        } else {
            let Some(tools) = live_tools else {
                return Err(RpcError::internal_error("tool registry is not initialized"));
            };
            let Some(tool) = tools.get(&invoke.name) else {
                return Err(RpcError::invalid_params(format!(
                    "tool not found: {}",
                    invoke.name
                )));
            };
            tool.execute(&ctx, arguments).await
        };

        let result = match outcome {
            Ok(output) => HostInvokeToolResult {
                content: output.content,
                is_error: output.is_error,
            },
            Err(err) => HostInvokeToolResult {
                content: err.to_string(),
                is_error: true,
            },
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize tool result: {err}"))
        })
    }

    fn resolve_live_tools(&self, session_id: Option<&str>) -> Option<Arc<ToolRegistry>> {
        if let Some(ctx) = self.session_context(session_id) {
            Some(ctx.context.tools)
        } else {
            self.read_state().tools.clone()
        }
    }

    fn resolve_invoke_tool_context(
        &self,
        plugin_name: &str,
        session_id: Option<&str>,
        is_subagent: bool,
    ) -> ResolvedInvokeToolContext {
        let session_ctx = self.session_context(session_id);
        let state = self.read_state();
        let hooks = state
            .hooks
            .as_ref()
            .map(|runner| runner.without_plugin(plugin_name))
            .unwrap_or_default();
        if let Some(ctx) = session_ctx {
            let subagent_allowed =
                is_subagent && ctx.context.tools.get(INVOKE_SUBAGENT_TOOL_NAME).is_some();
            let base_spawner = subagent_allowed.then_some(ctx.context.base_spawner);
            let team = base_spawner.is_some().then(|| state.team.clone()).flatten();
            let tools = base_spawner.is_none().then_some(ctx.context.tools);
            ResolvedInvokeToolContext {
                workdir: ctx.context.workdir,
                trusted: ctx.context.trusted,
                hooks,
                handler: Some(ctx.permission_handler),
                base_spawner,
                team,
                tools,
                session_mode: ctx.context.session_mode,
            }
        } else {
            let subagent_allowed = is_subagent
                && state
                    .tools
                    .as_ref()
                    .is_some_and(|tools| tools.get(INVOKE_SUBAGENT_TOOL_NAME).is_some());
            let base_spawner = subagent_allowed
                .then(|| state.base_spawner.clone())
                .flatten();
            let team = base_spawner.is_some().then(|| state.team.clone()).flatten();
            let tools = base_spawner
                .is_none()
                .then(|| state.tools.clone())
                .flatten();
            ResolvedInvokeToolContext {
                workdir: state.workdir.clone(),
                trusted: state.trusted,
                hooks,
                handler: state.permission_handler.clone(),
                base_spawner,
                team,
                tools,
                session_mode: Arc::clone(&state.session_mode),
            }
        }
    }

    async fn handle_complete(&self, complete: HostCompleteParams) -> Result<Value, RpcError> {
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
        let (default_wire, default_model) = match state_resolver
            .as_deref()
            .and_then(|resolver| resolver.resolve(None, None, None).ok())
        {
            Some(target) => (target.wire, target.model),
            None => (state_wire, state_model),
        };
        let result = ox_core::agent::run_host_complete(
            default_wire,
            &default_model,
            &complete,
            state_resolver.as_deref(),
        )
        .await
        .map_err(|err| match err {
            ox_core::agent::HostCompleteError::InvalidParams(msg) => RpcError::invalid_params(msg),
            ox_core::agent::HostCompleteError::Internal(msg) => RpcError::internal_error(msg),
        })?;
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize completion result: {err}"))
        })
    }

    fn handle_emit_hint(&self, plugin_name: &str, hint: PluginHint) -> Value {
        if hint.id.trim().is_empty()
            || hint.id.chars().any(char::is_control)
            || ox_tui::sanitize_plugin_hint_text(&hint.text).is_none()
        {
            return json!({ "accepted": false, "reason": "invalid hint" });
        }
        if let Some(tx) = &self.hint_tx
            && tx.send((plugin_name.to_owned(), hint)).is_ok()
        {
            json!({ "accepted": true })
        } else {
            json!({ "accepted": false, "reason": "tui hint channel unavailable" })
        }
    }

    async fn handle_send_message(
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

        let mailbox = self.read_state().mailbox.clone();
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

    async fn handle_list_peers(&self) -> Result<Value, RpcError> {
        let mailbox = self.read_state().mailbox.clone();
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
}

#[async_trait]
impl HostCallback for WorkspaceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.handle_request_for("plugin", "plugin", method, params)
            .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        self.handle_notification_for("plugin", method, params);
    }

    async fn handle_disconnect(&self) {
        self.fail_plugin_tasks("plugin", "plugin process disconnected");
    }
}

pub(super) struct ScopedHostCallback {
    plugin_name: String,
    manifest_name: OnceLock<String>,
    inner: Arc<WorkspaceHostCallback>,
}

impl ScopedHostCallback {
    pub(super) fn new(plugin_name: String, inner: Arc<WorkspaceHostCallback>) -> Self {
        Self {
            plugin_name,
            manifest_name: OnceLock::new(),
            inner,
        }
    }

    pub(super) fn set_manifest_name(&self, name: String) {
        _ = self.manifest_name.set(name);
    }

    fn effective_plugin_name(&self) -> &str {
        self.manifest_name
            .get()
            .map_or(self.plugin_name.as_str(), String::as_str)
    }
}

#[async_trait]
impl HostCallback for ScopedHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let hook_plugin_name = self.effective_plugin_name();
        self.inner
            .handle_request_for(&self.plugin_name, hook_plugin_name, method, params)
            .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        self.inner
            .handle_notification_for(self.effective_plugin_name(), method, params);
    }

    async fn handle_disconnect(&self) {
        self.inner
            .fail_plugin_tasks(self.effective_plugin_name(), "plugin process disconnected");
    }
}

fn deliver_task_completion(
    mailbox: &AgentMailbox,
    plugin_name: &str,
    task: Option<&ActivePluginTask>,
    params: &TaskFinishedParams,
) {
    let target = task.map_or(ROOT_PEER_ID, |entry| entry.agent_id.as_str());
    let from = format!("plugin:{plugin_name}");
    let body = format_task_completion(task, params);
    match mailbox.send(&from, target, &body) {
        Ok(_) => {}
        Err(MailboxError::UnknownPeer(_)) if target != ROOT_PEER_ID => {
            if let Err(err) = mailbox.send(&from, ROOT_PEER_ID, body) {
                tracing::debug!(
                    plugin = plugin_name,
                    task_id = %params.task_id,
                    target = ROOT_PEER_ID,
                    error = %err,
                    "failed to deliver background task completion fallback to root mailbox"
                );
            }
        }
        Err(err) => {
            tracing::debug!(
                plugin = plugin_name,
                task_id = %params.task_id,
                target,
                error = %err,
                "failed to deliver background task completion to mailbox"
            );
        }
    }
}

fn format_task_completion(task: Option<&ActivePluginTask>, params: &TaskFinishedParams) -> String {
    let state_label = match params.state {
        TaskFinalState::Completed => "completed",
        TaskFinalState::Failed => "failed",
        TaskFinalState::Cancelled => "cancelled",
    };
    let task_id = &params.task_id;
    let exit_suffix = params
        .exit_code
        .map_or_else(String::new, |code| format!(" (exit code {code})"));
    let mut lines = Vec::with_capacity(3);
    if let Some(entry) = task {
        let kind = &entry.kind;
        let label = &entry.label;
        lines.push(format!(
            "Background {kind} task `{task_id}` ({label}) {state_label}{exit_suffix}."
        ));
    } else {
        lines.push(format!(
            "Background task `{task_id}` {state_label}{exit_suffix}."
        ));
    }
    if let Some(summary) = params.summary.as_deref().map(str::trim)
        && !summary.is_empty()
    {
        lines.push(format!("Summary: {summary}"));
    }
    if let Some(output_path) = task.and_then(|entry| entry.output_path.as_deref()) {
        let output_path = output_path.display();
        lines.push(format!("Output log: {output_path}"));
    }
    lines.join("\n")
}

fn emit_plugin_log(params: &HostLogParams) {
    let target = params.target.as_deref().unwrap_or("plugin");
    match params.level {
        HostLogLevel::Trace => tracing::trace!(target, message = %params.message, "plugin log"),
        HostLogLevel::Debug => tracing::debug!(target, message = %params.message, "plugin log"),
        HostLogLevel::Info => tracing::info!(target, message = %params.message, "plugin log"),
        HostLogLevel::Warn => tracing::warn!(target, message = %params.message, "plugin log"),
        HostLogLevel::Error => tracing::error!(target, message = %params.message, "plugin log"),
    }
}

fn resolve_invoke_tool_read_only(name: &str, tools: Option<&ToolRegistry>) -> Option<bool> {
    if name == INVOKE_SUBAGENT_TOOL_NAME {
        Some(false)
    } else {
        tools
            .and_then(|registry| registry.get(name))
            .map(|tool| tool.spec().read_only)
    }
}

fn invoke_tool_error_json(content: String) -> Result<Value, RpcError> {
    let result = HostInvokeToolResult {
        content,
        is_error: true,
    };
    serde_json::to_value(result)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize tool result: {err}")))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    use async_trait::async_trait;
    use indoc::{formatdoc, indoc};
    use ox_core::agent::{SteeringMode, steering_channel};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ClientError, ReasoningEffort, ResponseEvent, StopReason, Wire};
    use ox_core::config::{AgentProfile, ModelConfig};
    use ox_core::hooks::{
        HookConfig, HookErrorPolicy, HookEvent, HookInput, HookRunner, PermissionDecision,
    };
    use ox_core::mailbox::{
        AgentMailbox, PeerRegistry, PeerSessionHandle, PeerSessionRecord, ROOT_PEER_ID,
    };
    use ox_core::message::{Message, ToolSpec};
    use ox_core::permissions::SessionMode;
    use ox_core::plugin::{
        CompactionRpcParams, HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE,
        HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
        HOST_METHOD_SEND_MESSAGE, HostAskPermissionResult, HostCallback, HostCompleteResult,
        HostInvokeToolResult, HostListPeersResult, HostSendMessageResult, METHOD_TASK_FINISHED,
        METHOD_TASK_OUTPUT, METHOD_TASK_STARTED, PluginClient, PluginHookSubscription,
        PluginManifest, PluginTaskEvent, RPC_INVALID_PARAMS, RPC_METHOD_NOT_FOUND, TaskFinalState,
        TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams,
    };
    use ox_core::subagent::{
        AgentSpawner, ConfigModelResolver, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool,
        ModelResolver, ResolvedModelTarget, SpawnError, TeamEvent, TeamHandle, TeammateState,
    };
    use ox_core::test_support::{
        ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, error_turn,
        events_turn, stream_events_turn, text_turn,
    };
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
    use ox_jsonrpc::INTERNAL_ERROR;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        ReloadedRuntimeUpdate, ScopedHostCallback, SessionContextUpdate, WorkspaceHostCallback,
    };

    #[tokio::test]
    async fn workspace_host_callback_handles_log_requests_for_all_levels() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        for level in ["trace", "debug", "info", "warn", "error"] {
            let result = callback
                .handle_request(
                    HOST_METHOD_LOG,
                    json!({
                        "level": level,
                        "target": "test-plugin",
                        "message": format!("msg-{level}"),
                    }),
                )
                .await
                .expect("host/log request should succeed");
            assert_eq!(result, json!({}));
        }
    }

    #[tokio::test]
    async fn workspace_host_callback_rejects_invalid_log_params() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let err = callback
            .handle_request(HOST_METHOD_LOG, json!({ "level": "bogus", "message": "x" }))
            .await
            .expect_err("malformed host/log params should fail");
        assert_eq!(err.code, RPC_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn workspace_host_callback_ask_permission_defaults_to_ask_without_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let unset = test_callback(dir.path());
        let unset_val = unset
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "bash",
                    "arguments": { "command": "ls" },
                }),
            )
            .await
            .expect("unset hooks should default to ask");
        let unset_res: HostAskPermissionResult =
            serde_json::from_value(unset_val).expect("deserialize ask result");
        assert_eq!(unset_res.decision, PermissionDecision::Ask);
        assert_eq!(
            unset_res.reason.as_deref(),
            Some("Manual mode requires approval")
        );
    }

    #[tokio::test]
    async fn workspace_host_callback_ask_permission_delegates_to_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["allow_tool".into()],
                command: vec![
                    "printf".into(),
                    r"%s\n".into(),
                    r#"{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"approved"}}"#.into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["deny_tool".into()],
                command: vec![
                    "printf".into(),
                    r"%s\n".into(),
                    r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}"#.into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
        ]);
        callback.set_hooks(hooks);

        let cases = [
            (
                "allow",
                json!({ "tool_name": "allow_tool", "arguments": {} }),
                PermissionDecision::Allow,
                Some("approved"),
            ),
            (
                "deny",
                json!({ "tool_name": "deny_tool", "arguments": {}, "reason": "needs access" }),
                PermissionDecision::Deny,
                Some("blocked by policy"),
            ),
            (
                "unmatched defaults to ask",
                json!({ "tool_name": "other_tool", "arguments": {} }),
                PermissionDecision::Ask,
                Some("Manual mode requires approval"),
            ),
        ];

        for (label, params, expected_decision, expected_reason) in cases {
            let val = callback
                .handle_request(HOST_METHOD_ASK_PERMISSION, params)
                .await
                .expect("ask_permission should succeed");
            let res: HostAskPermissionResult =
                serde_json::from_value(val).expect("deserialize ask_permission result");
            assert_eq!(res.decision, expected_decision, "decision for {label}");
            assert_eq!(res.reason.as_deref(), expected_reason, "reason for {label}");
        }
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_executes_registered_tools() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool {
            name: "ok_tool",
            fail: false,
        }));
        registry.register(Arc::new(StubTool {
            name: "err_tool",
            fail: true,
        }));
        callback.set_tools(Arc::new(registry));

        let ok_val = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "ping" } }),
            )
            .await
            .expect("registered tool should succeed");
        let ok_res: HostInvokeToolResult =
            serde_json::from_value(ok_val).expect("deserialize tool result");
        assert_eq!(ok_res.content, "echo:ping");
        assert!(!ok_res.is_error);

        let err_val = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "err_tool", "arguments": {} }),
            )
            .await
            .expect("failing tool should return is_error result");
        let err_res: HostInvokeToolResult =
            serde_json::from_value(err_val).expect("deserialize error tool result");
        assert!(err_res.is_error);
        assert!(err_res.content.contains("stub tool failed"));
    }

    #[tokio::test]
    async fn workspace_host_callback_set_tools_replaces_earlier_registry() {
        let dir = TempDir::new().expect("create temp workspace");
        let callback = test_callback(dir.path());
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

        let mut first = ToolRegistry::new();
        first.register(Arc::new(StubTool {
            name: "first_tool",
            fail: false,
        }));
        callback.set_tools(Arc::new(first));

        let reply = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "first_tool", "arguments": {} }),
            )
            .await
            .expect("first invoke_tool");
        assert!(reply.get("is_error").is_none());

        let mut second = ToolRegistry::new();
        second.register(Arc::new(StubTool {
            name: "second_tool",
            fail: false,
        }));
        callback.set_tools(Arc::new(second));

        let missing = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "first_tool", "arguments": {} }),
            )
            .await
            .expect_err("replaced tool should no longer be found");
        assert_eq!(missing.code, RPC_INVALID_PARAMS);

        let reply = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "second_tool", "arguments": {} }),
            )
            .await
            .expect("second invoke_tool");
        assert!(reply.get("is_error").is_none());
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_errors_when_registry_uninitialized() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

        let uninit_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": {} }),
            )
            .await
            .expect_err("uninitialized tool registry should fail");
        assert_eq!(uninit_err.code, INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_rejects_missing_tool_and_bad_params() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
        callback.set_tools(Arc::new(ToolRegistry::new()));

        let missing_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "missing_tool", "arguments": {} }),
            )
            .await
            .expect_err("unknown tool should return invalid params");
        assert_eq!(missing_err.code, RPC_INVALID_PARAMS);

        let bad_params_err = callback
            .handle_request(HOST_METHOD_INVOKE_TOOL, json!({ "wrong": 123 }))
            .await
            .expect_err("malformed params should return invalid params");
        assert_eq!(bad_params_err.code, RPC_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_enforces_permission_gate_and_handler() {
        let dir = TempDir::new().expect("create temp dir");
        let deny_calls = Arc::new(AtomicUsize::new(0));
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(CountingTool {
            name: "deny_tool",
            calls: Arc::clone(&deny_calls),
        }));
        registry.register(Arc::new(CountingTool {
            name: "ask_tool",
            calls: Arc::clone(&ask_calls),
        }));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["deny_tool".into()],
                command: vec![
                    "printf".into(),
                    r"%s\n".into(),
                    r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}"#.into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["ask_tool".into()],
                command: vec![
                    "printf".into(),
                    r"%s\n".into(),
                    r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm invoke"}}"#.into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
        ]);

        let callback = test_callback(dir.path());
        callback.set_tools(Arc::new(registry));
        callback.set_hooks(hooks);

        let deny_res = invoke_tool_result(&callback, "deny_tool").await;
        assert!(deny_res.is_error);
        assert!(deny_res.content.contains("blocked by policy"));
        assert_eq!(deny_calls.load(Ordering::SeqCst), 0);

        let fail_closed = invoke_tool_result(&callback, "ask_tool").await;
        assert!(fail_closed.is_error);
        assert!(fail_closed.content.contains("approval required"));
        assert_eq!(ask_calls.load(Ordering::SeqCst), 0);

        let deny_handler_calls = Arc::new(AtomicUsize::new(0));
        callback.set_permission_handler(Arc::new(CountingCallbackHandler {
            decision: PermissionDecision::Deny,
            calls: Arc::clone(&deny_handler_calls),
        }));
        let handler_deny = invoke_tool_result(&callback, "ask_tool").await;
        assert!(handler_deny.is_error);
        assert_eq!(deny_handler_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ask_calls.load(Ordering::SeqCst), 0);

        let allow_handler_calls = Arc::new(AtomicUsize::new(0));
        callback.set_permission_handler(Arc::new(CountingCallbackHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::clone(&allow_handler_calls),
        }));
        let handler_allow = invoke_tool_result(&callback, "ask_tool").await;
        assert!(!handler_allow.is_error);
        assert_eq!(handler_allow.content, "executed");
        assert_eq!(allow_handler_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ask_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn host_invoke_tool_enforces_plan_manual_and_yolo_session_modes() {
        let dir = TempDir::new().expect("create temp dir");
        let cb = test_callback(dir.path());

        let write_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(
            ox_core::test_support::StubTool::new("read").read_only(),
        ));
        registry.register(Arc::new(CountingTool {
            name: "write",
            calls: Arc::clone(&write_calls),
        }));
        cb.set_tools(Arc::new(registry));

        let handler_calls = Arc::new(AtomicUsize::new(0));
        let interactive_handler = Arc::new(InteractiveCallbackHandler {
            decision: PermissionDecision::Allow,
            calls: Arc::clone(&handler_calls),
        });
        cb.set_permission_handler(interactive_handler);

        *cb.session_mode_handle().write().unwrap() = SessionMode::Plan;
        let blocked = invoke_tool_result(&cb, "write").await;
        assert!(blocked.is_error);
        assert!(blocked.content.contains("disabled in Plan mode"));
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        let allowed_ro = invoke_tool_result(&cb, "read").await;
        assert!(!allowed_ro.is_error);
        assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

        *cb.session_mode_handle().write().unwrap() = SessionMode::Manual;
        let manual_readonly = invoke_tool_result(&cb, "read").await;
        assert!(!manual_readonly.is_error);
        assert_eq!(handler_calls.load(Ordering::SeqCst), 0);

        let manual_mutating = invoke_tool_result(&cb, "write").await;
        assert!(!manual_mutating.is_error);
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
        assert_eq!(write_calls.load(Ordering::SeqCst), 1);

        let deny_hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["write".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"deny"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }]);
        cb.set_hooks(deny_hooks);
        *cb.session_mode_handle().write().unwrap() = SessionMode::Yolo;
        let yolo_rw = invoke_tool_result(&cb, "write").await;
        assert!(!yolo_rw.is_error);
        assert_eq!(write_calls.load(Ordering::SeqCst), 2);
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_excludes_calling_plugin_from_permission_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_ref = Arc::clone(&hook_calls);

        let caller_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                }],
                ..PluginManifest::new("ox-plugin-caller", "0.1.0")
            })
            .on_request("hook/invoke", move |_| {
                hook_calls_ref.fetch_add(1, Ordering::SeqCst);
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "deny",
                        "permissionDecisionReason": "denied by caller plugin hook",
                    },
                }))
            })
            .connect()
            .await
            .expect("connect caller plugin"),
        );

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool {
            name: "ok_tool",
            fail: false,
        }));

        let callback = Arc::new(test_callback(dir.path()));
        callback.set_tools(Arc::new(registry));
        callback.set_hooks(HookRunner::default().with_plugins(vec![caller_plugin]));

        let self_scoped = ScopedHostCallback::new("caller".into(), Arc::clone(&callback));
        self_scoped.set_manifest_name("ox-plugin-caller".into());
        let self_val = self_scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "self" } }),
            )
            .await
            .expect("self invoke_tool should skip calling plugin hook");
        let self_res: HostInvokeToolResult =
            serde_json::from_value(self_val).expect("deserialize self result");
        assert!(!self_res.is_error);
        assert_eq!(self_res.content, "echo:self");
        assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

        let other_scoped = ScopedHostCallback::new("other".into(), Arc::clone(&callback));
        other_scoped.set_manifest_name("ox-plugin-other".into());
        let other_val = other_scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "other" } }),
            )
            .await
            .expect("other plugin invoke_tool should consult caller plugin hook");
        let other_res: HostInvokeToolResult =
            serde_json::from_value(other_val).expect("deserialize other result");
        assert!(other_res.is_error);
        assert!(other_res.content.contains("denied by caller plugin hook"));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_runs_pre_tool_use_hooks_and_excludes_caller() {
        let dir = TempDir::new().expect("create temp dir");
        let caller_hook_calls = Arc::new(AtomicUsize::new(0));
        let caller_hook_calls_ref = Arc::clone(&caller_hook_calls);

        let caller_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PreToolUse,
                    matchers: vec!["ok_tool".into()],
                    on_error: HookErrorPolicy::Allow,
                }],
                ..PluginManifest::new("ox-plugin-caller", "0.1.0")
            })
            .on_request("hook/invoke", move |params| {
                caller_hook_calls_ref.fetch_add(1, Ordering::SeqCst);
                let text = params
                    .get("tool_input")
                    .and_then(|input| input.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text == "forbidden" {
                    ScriptedReply::Result(json!({
                        "block": true,
                        "reason": "blocked by pre_tool_use hook",
                    }))
                } else {
                    ScriptedReply::Result(json!({
                        "hookSpecificOutput": {
                            "updatedInput": { "text": format!("rewritten:{text}") },
                        },
                    }))
                }
            })
            .connect()
            .await
            .expect("connect caller plugin"),
        );

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(MutatingEchoTool));

        let recorded_perm_args = Arc::new(std::sync::Mutex::new(Vec::new()));
        let callback = Arc::new(test_callback(dir.path()));
        callback.set_tools(Arc::new(registry));
        callback.set_hooks(HookRunner::default().with_plugins(vec![caller_plugin]));
        callback.set_permission_handler(Arc::new(RecordingPermissionHandler {
            recorded: Arc::clone(&recorded_perm_args),
        }));

        let self_scoped = ScopedHostCallback::new("caller".into(), Arc::clone(&callback));
        self_scoped.set_manifest_name("ox-plugin-caller".into());
        let self_val = self_scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "forbidden" } }),
            )
            .await
            .expect("self invoke_tool should skip calling plugin PreToolUse hook");
        let self_res: HostInvokeToolResult =
            serde_json::from_value(self_val).expect("deserialize self result");
        assert!(!self_res.is_error);
        assert_eq!(self_res.content, "echo:forbidden");
        assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 0);

        let other_scoped = ScopedHostCallback::new("other".into(), Arc::clone(&callback));
        other_scoped.set_manifest_name("ox-plugin-other".into());
        let rewritten_val = other_scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "original" } }),
            )
            .await
            .expect("other plugin invoke_tool should apply PreToolUse updatedInput");
        let rewritten_res: HostInvokeToolResult =
            serde_json::from_value(rewritten_val).expect("deserialize rewritten result");
        assert!(!rewritten_res.is_error);
        assert_eq!(rewritten_res.content, "echo:rewritten:original");
        assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 1);

        let blocked_val = other_scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "ok_tool", "arguments": { "text": "forbidden" } }),
            )
            .await
            .expect("other plugin invoke_tool should block when PreToolUse hook blocks");
        let blocked_res: HostInvokeToolResult =
            serde_json::from_value(blocked_val).expect("deserialize blocked result");
        assert!(blocked_res.is_error);
        assert!(
            blocked_res
                .content
                .contains("Blocked by hook: blocked by pre_tool_use hook"),
            "unexpected blocked output: {}",
            blocked_res.content
        );
        assert_eq!(caller_hook_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *recorded_perm_args.lock().expect("lock recorded"),
            vec![
                json!({ "text": "forbidden" }),
                json!({ "text": "rewritten:original" }),
            ],
            "permission handler must receive rewritten arguments and never see blocked calls"
        );
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_subagent_strips_calling_plugin_and_disables_stop_blocks()
     {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("subagent verified")]));
        let guard_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::Stop,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                }],
                ..PluginManifest::new("ox-plugin-guard", "0.1.0")
            })
            .on_request("hook/invoke", |_| {
                ScriptedReply::Result(json!({
                    "block": true,
                    "reason": "re-entrant guard should be excluded",
                }))
            })
            .connect()
            .await
            .expect("connect guard plugin"),
        );

        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::Stop,
            matchers: Vec::new(),
            command: vec![
                "sh".into(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/block_hook.sh").into(),
                "always block".into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }])
        .with_plugins(vec![guard_plugin]);

        let callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
        callback.set_hooks(hooks.clone());
        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            TEST_MODEL,
        )
        .with_hooks(hooks);
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));
        callback.set_tools(Arc::new(tools));
        callback.set_base_spawner(spawner);

        // Config name ("guard") intentionally differs from manifest name ("ox-plugin-guard").
        let scoped = ScopedHostCallback::new("guard".to_owned(), callback);
        scoped.set_manifest_name("ox-plugin-guard".to_owned());
        let val = scoped
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": { "prompt": "verify diff" },
                }),
            )
            .await
            .expect("invoke_subagent callback should succeed");
        let res: HostInvokeToolResult =
            serde_json::from_value(val).expect("deserialize subagent result");
        assert!(!res.is_error);
        assert_eq!(res.content, "subagent verified");
        assert_eq!(wire.recorded_requests().len(), 1);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_spawns_background_subagent_on_shared_team() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
        let wire: Arc<dyn Wire> =
            Arc::new(ScriptedWire::from_turns([text_turn("background complete")]));
        let mailbox = Arc::new(AgentMailbox::new());
        let (root_tx, _root_rx) = steering_channel();
        _ = mailbox.register(ROOT_PEER_ID, root_tx);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let placeholder =
            AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL);
        let team = Arc::new(
            TeamHandle::with_mailbox(placeholder, Arc::clone(&mailbox)).with_event_sender(event_tx),
        );
        let spawner =
            AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL).with_team(&team);
        team.set_spawner(spawner.clone());
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(InvokeSubagentTool::with_team(
            spawner.clone(),
            Arc::clone(&team),
        )));
        callback.set_tools(Arc::new(tools));
        callback.set_base_spawner(spawner);
        callback.set_team(Some(Arc::clone(&team)));

        let val = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": {
                        "prompt": "consolidate notes",
                        "background": true,
                        "name": "dream-worker",
                    },
                }),
            )
            .await
            .expect("background invoke_subagent should succeed");
        let res: HostInvokeToolResult =
            serde_json::from_value(val).expect("deserialize invoke_subagent result");
        let content = &res.content;
        assert!(!res.is_error, "unexpected error: {content}");
        assert!(res.content.contains("dream-worker"));

        loop {
            let event = event_rx
                .recv()
                .await
                .expect("team event channel should remain open until completion");
            if matches!(
                event,
                TeamEvent::StateChanged {
                    ref name,
                    state: TeammateState::Completed,
                    ..
                } if name == "dream-worker"
            ) {
                break;
            }
        }

        let inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].body.contains("background complete"));

        _ = team.shutdown_all().await;

        callback.set_team(None);
        let unsupported_val = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": {
                        "prompt": "should fail",
                        "background": true,
                    },
                }),
            )
            .await
            .expect("unsupported background invocation returns tool error result");
        let unsupported_res: HostInvokeToolResult =
            serde_json::from_value(unsupported_val).expect("deserialize unsupported result");
        assert!(unsupported_res.is_error);
        assert!(
            unsupported_res
                .content
                .contains("background subagents are not supported in this runtime")
        );
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_rejects_disallowed_invoke_subagent() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("should not run")]));
        let callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        );
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;

        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            TEST_MODEL,
        );
        // Workspace registry omits invoke_subagent (e.g., filtered out by active_profile.tools).
        callback.set_tools(Arc::new(ToolRegistry::new()));
        callback.set_base_spawner(spawner.clone());

        let ws_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": { "prompt": "blocked workspace call" },
                }),
            )
            .await
            .expect_err("workspace invoke_subagent must be rejected when absent from ToolRegistry");
        assert_eq!(ws_err.code, ox_core::plugin::RPC_INVALID_PARAMS);
        assert!(
            ws_err.message.contains("tool not found: invoke_subagent"),
            "unexpected workspace error: {ws_err:?}"
        );

        // Per-session registry also omits invoke_subagent while still holding a base_spawner.
        callback.register_session(
            "filtered-session".to_owned(),
            SessionContextUpdate {
                workdir: dir.path().to_path_buf(),
                trusted: Some(true),
                tools: Arc::new(ToolRegistry::new()),
                base_spawner: spawner,
                session_mode: Arc::new(RwLock::new(SessionMode::Yolo)),
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                model: TEST_MODEL.to_owned(),
                model_resolver: None,
            },
            Arc::new(CountingCallbackHandler {
                decision: PermissionDecision::Allow,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        let session_err = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({
                    "name": INVOKE_SUBAGENT_TOOL_NAME,
                    "arguments": { "prompt": "blocked session call" },
                    "session_id": "filtered-session",
                }),
            )
            .await
            .expect_err("session invoke_subagent must be rejected when absent from ToolRegistry");
        assert_eq!(session_err.code, ox_core::plugin::RPC_INVALID_PARAMS);
        assert!(
            session_err
                .message
                .contains("tool not found: invoke_subagent"),
            "unexpected session error: {session_err:?}"
        );
        assert_eq!(wire.recorded_requests().len(), 0);
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_forwards_request_and_concatenates_deltas() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([events_turn([
            ResponseEvent::ReasoningDelta {
                text: "ignored".into(),
                signature: None,
            },
            ResponseEvent::TextDelta("Hello, ".into()),
            ResponseEvent::TextDelta("world!".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ])]));
        let callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        );

        let val = callback
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({
                    "prompt": "Summarize this",
                    "system": "Be concise",
                    "max_tokens": 512,
                }),
            )
            .await
            .expect("host/complete should succeed");
        let result: HostCompleteResult =
            serde_json::from_value(val).expect("deserialize completion result");
        assert_eq!(result.content, "Hello, world!");

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].model, TEST_MODEL);
        assert_eq!(recorded[0].system.as_deref(), Some("Be concise"));
        assert_eq!(recorded[0].max_output_tokens, Some(512));
        assert_eq!(recorded[0].messages, vec![Message::user("Summarize this")]);
        assert_eq!(recorded[0].tools, []);
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_accepts_a_raw_model_without_a_resolver() {
        let dir = TempDir::new().expect("create temp dir");
        let default_wire = Arc::new(ScriptedWire::from_turns([text_turn("bare-ok")]));
        let without_resolver = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&default_wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        );

        let both_err = without_resolver
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({ "prompt": "hi", "profile": "fast", "model": "other" }),
            )
            .await
            .expect_err("setting both profile and model should fail");
        assert_eq!(both_err.code, RPC_INVALID_PARAMS);

        let no_resolver_profile_err = without_resolver
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({ "prompt": "hi", "profile": "fast" }),
            )
            .await
            .expect_err("profile without resolver should fail");
        assert_eq!(no_resolver_profile_err.code, RPC_INVALID_PARAMS);

        let bare_val = without_resolver
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({
                    "prompt": "classify",
                    "model": "custom-wire-model",
                    "reasoning_effort": "low",
                    "max_tokens": 128,
                }),
            )
            .await
            .expect("bare model without resolver should succeed");
        let bare_res: HostCompleteResult =
            serde_json::from_value(bare_val).expect("deserialize bare result");
        assert_eq!(bare_res.content, "bare-ok");
        let bare_requests = default_wire.recorded_requests();
        assert_eq!(bare_requests.len(), 1);
        assert_eq!(bare_requests[0].model, "custom-wire-model");
        assert_eq!(
            bare_requests[0].reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(bare_requests[0].max_output_tokens, Some(128));
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_resolves_profile_and_inherited_effort() {
        let dir = TempDir::new().expect("create temp dir");
        let resolved_wire = Arc::new(ScriptedWire::from_turns([
            text_turn("profile-ok"),
            text_turn("inherited-ok"),
        ]));
        let fast_profile = ox_core::config::AgentProfile {
            model: Some("fast-wire-model".to_owned()),
            ..Default::default()
        };
        let catalog = ModelCatalog::from_toml(&formatdoc! {r#"
            [[models]]
            id = "{TEST_MODEL}"
            provider_wire = "openai"
            context_window = 4096
            max_output_tokens = 512
            supports_reasoning = true
            supported_efforts = ["low", "high"]
        "#})
        .unwrap();
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&resolved_wire) as Arc<dyn Wire>,
            None,
            ResolvedModelTarget {
                wire: Arc::clone(&resolved_wire) as Arc<dyn Wire>,
                model: TEST_MODEL.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: Some(4096),
                max_output_tokens: Some(512),
                reasoning_effort: None,
                catalog_model: None,
            },
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::from([("fast".to_owned(), fast_profile)]),
            catalog,
        ));
        let with_resolver = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&resolved_wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            Some(resolver),
            None,
        );

        let profile_val = with_resolver
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({
                    "prompt": "judge",
                    "profile": "fast",
                    "reasoning_effort": "low",
                }),
            )
            .await
            .expect("profile completion should succeed");
        let profile_res: HostCompleteResult =
            serde_json::from_value(profile_val).expect("deserialize profile result");

        let inherited_val = with_resolver
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({ "prompt": "classify", "reasoning_effort": "max" }),
            )
            .await
            .expect("inherited completion should succeed");
        let inherited_res: HostCompleteResult =
            serde_json::from_value(inherited_val).expect("deserialize inherited result");

        let resolved_requests = resolved_wire.recorded_requests();
        assert_eq!(resolved_requests.len(), 2);
        assert_eq!(profile_res.content, "profile-ok");
        assert_eq!(resolved_requests[0].model, "fast-wire-model");
        assert_eq!(
            resolved_requests[0].reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(inherited_res.content, "inherited-ok");
        assert_eq!(resolved_requests[1].model, TEST_MODEL);
        assert_eq!(
            resolved_requests[1].reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(resolved_requests[1].max_output_tokens, None);
    }

    #[tokio::test]
    async fn host_complete_uses_updated_wire_model_and_resolver() {
        let dir = TempDir::new().expect("create temp dir");
        let wire_a = Arc::new(ScriptedWire::from_turns([text_turn("from-wire-a")]));
        let wire_b = Arc::new(ScriptedWire::from_turns([
            text_turn("from-wire-b-default"),
            text_turn("from-wire-b-profile"),
        ]));
        let wire_c = Arc::new(ScriptedWire::from_turns([
            text_turn("from-wire-c-default"),
            text_turn("from-wire-c-profile"),
        ]));
        let callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire_a) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        );

        assert_eq!(
            complete_prompt(&callback, json!({ "prompt": "step 1" })).await,
            "from-wire-a"
        );
        assert_eq!(wire_a.recorded_requests()[0].model, TEST_MODEL);

        let empty_tools = Arc::new(ToolRegistry::new());
        let reloaded_wire = Arc::clone(&wire_b) as Arc<dyn Wire>;
        callback.update_reloaded_runtime(ReloadedRuntimeUpdate {
            hooks: HookRunner::new(Vec::new()),
            tools: Arc::clone(&empty_tools),
            base_spawner: AgentSpawner::new(
                Arc::clone(&reloaded_wire),
                Arc::clone(&empty_tools),
                TEST_MODEL_ALT.to_owned(),
            ),
            team: None,
            trusted: Some(true),
            wire: reloaded_wire,
            model: TEST_MODEL_ALT.to_owned(),
            model_resolver: Some(test_profile_resolver(
                &wire_b,
                TEST_MODEL_ALT,
                "fast",
                "fast-b-model",
            )),
        });
        assert_complete_pair(
            &callback,
            &wire_b,
            json!({ "prompt": "step 2" }),
            json!({ "prompt": "step 3", "profile": "fast" }),
            ("from-wire-b-default", "from-wire-b-profile"),
            (TEST_MODEL_ALT, "fast-b-model"),
        )
        .await;

        let session_wire = Arc::clone(&wire_c) as Arc<dyn Wire>;
        callback.register_session(
            "session-c".to_owned(),
            SessionContextUpdate {
                workdir: dir.path().to_path_buf(),
                trusted: Some(true),
                tools: Arc::clone(&empty_tools),
                base_spawner: AgentSpawner::new(
                    Arc::clone(&session_wire),
                    empty_tools,
                    "switched-c-model".to_owned(),
                ),
                session_mode: Arc::new(RwLock::new(SessionMode::Plan)),
                wire: session_wire,
                model: "switched-c-model".to_owned(),
                model_resolver: Some(test_profile_resolver(
                    &wire_c,
                    "switched-c-model",
                    "session-prof",
                    "session-c-model",
                )),
            },
            Arc::new(CountingCallbackHandler {
                decision: PermissionDecision::Allow,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        assert_complete_pair(
            &callback,
            &wire_c,
            json!({ "prompt": "step 4", "session_id": "session-c" }),
            json!({ "prompt": "step 5", "profile": "session-prof", "session_id": "session-c" }),
            ("from-wire-c-default", "from-wire-c-profile"),
            ("switched-c-model", "session-c-model"),
        )
        .await;
        assert_eq!(wire_a.recorded_requests().len(), 1);
    }

    async fn assert_complete_pair(
        callback: &WorkspaceHostCallback,
        wire: &ScriptedWire,
        first_params: Value,
        second_params: Value,
        expected_replies: (&str, &str),
        expected_models: (&str, &str),
    ) {
        assert_eq!(
            complete_prompt(callback, first_params).await,
            expected_replies.0
        );
        assert_eq!(
            complete_prompt(callback, second_params).await,
            expected_replies.1
        );
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].model, expected_models.0);
        assert_eq!(requests[1].model, expected_models.1);
    }

    #[tokio::test]
    async fn workspace_host_callback_drives_ox_plugin_compaction_end_to_end() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn(indoc! {"
            <compaction-summary>
            ## Goal
            Ship fixes.
            </compaction-summary>"
        })]));
        let callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        ));

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let plugin_task =
            tokio::spawn(async move { ox_plugin_compaction::serve(plugin_rx, plugin_tx).await });

        let host_callback: Arc<dyn HostCallback> = callback;
        let client = PluginClient::from_io(
            host_rx,
            host_tx,
            json!({ "max_tokens": 1024 }),
            Duration::from_secs(5),
            host_callback,
        )
        .await
        .expect("initialize compaction plugin");
        assert!(client.manifest().compaction);

        let compacted = client
            .compact(&CompactionRpcParams {
                messages: vec![
                    Message::user("Please fix the runtime bug"),
                    Message::assistant("Working on it now."),
                ],
                previous_summary: None,
                focus: Some("keep file paths".into()),
                hook_guidance: None,
                trigger: "manual".into(),
                model: TEST_MODEL.into(),
                cwd: Some(dir.path().to_path_buf()),
                trusted: Some(true),
                prompt_file: None,
                prompt_override: None,
                prompt_append: None,
            })
            .await
            .expect("compaction/compact should succeed via host/complete");
        assert!(compacted.summary.contains("Ship fixes."));
        assert!(!compacted.summary.contains("<compaction-summary>"));

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].model, TEST_MODEL);
        assert_eq!(recorded[0].max_output_tokens, Some(1024));
        assert!(recorded[0].system.is_some());

        client.shutdown().await.expect("shutdown compaction plugin");
        plugin_task
            .await
            .expect("join compaction plugin")
            .expect("compaction plugin exits cleanly");
    }

    #[tokio::test]
    async fn workspace_host_callback_drives_ox_plugin_guard_end_to_end() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([
            text_turn(r#"{"ok": false, "reason": "Blocked dangerous bash command"}"#),
            text_turn(r#"{"ok": true, "systemMessage": "Agent check passed."}"#),
        ]));
        let callback = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        ));
        *callback.session_mode_handle().write().unwrap() = SessionMode::Yolo;
        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            TEST_MODEL,
        );
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(InvokeSubagentTool::new(spawner.clone())));
        callback.set_tools(Arc::new(tools));
        callback.set_base_spawner(spawner);

        let (host_tx, plugin_rx) = tokio::io::duplex(16 * 1024);
        let (plugin_tx, host_rx) = tokio::io::duplex(16 * 1024);
        let plugin_task = tokio::spawn(async move {
            ox_plugin_guard::serve(
                plugin_rx,
                plugin_tx,
                ox_plugin_guard::GuardConfig::default(),
            )
            .await
        });

        let host_callback: Arc<dyn HostCallback> = callback;
        let client = PluginClient::from_io(
            host_rx,
            host_tx,
            json!({
                "rules": [
                    {
                        "name": "bash-guard",
                        "event": "PreToolUse",
                        "kind": "prompt",
                        "matchers": ["bash"],
                        "prompt": "Check {{tool_name}}: {{tool_input}}"
                    },
                    {
                        "name": "stop-verifier",
                        "event": "Stop",
                        "kind": "agent",
                        "max_turns": 2,
                        "prompt": "Verify {{last_assistant_message}}"
                    }
                ]
            }),
            Duration::from_secs(5),
            host_callback,
        )
        .await
        .expect("initialize guard plugin");
        assert_eq!(client.manifest().name, "ox-plugin-guard");
        assert_eq!(client.manifest().hooks.len(), 2);

        let pre_res = client
            .invoke_hook(&HookInput::pre_tool_use(
                dir.path(),
                "bash",
                json!({ "command": "rm -rf /" }),
            ))
            .await
            .expect("PreToolUse hook/invoke should succeed");
        assert!(pre_res.block);
        assert_eq!(
            pre_res.reason.as_deref(),
            Some("Blocked dangerous bash command")
        );

        let stop_res = client
            .invoke_hook(
                &HookInput::stop(dir.path())
                    .with_last_assistant_message(Some("All tests pass.".into())),
            )
            .await
            .expect("Stop hook/invoke should succeed");
        assert!(!stop_res.block);
        assert_eq!(
            stop_res.system_message.as_deref(),
            Some("Agent check passed.")
        );

        client.shutdown().await.expect("shutdown guard plugin");
        plugin_task
            .await
            .expect("join guard plugin")
            .expect("guard plugin exits cleanly");
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_maps_resolver_errors_to_rpc_codes() {
        struct InternalErrorResolver;

        impl ModelResolver for InternalErrorResolver {
            fn resolve(
                &self,
                _profile: Option<&str>,
                _model: Option<&str>,
                _reasoning_effort: Option<ReasoningEffort>,
            ) -> Result<ResolvedModelTarget, SpawnError> {
                Err(SpawnError::WireError("tls init failed".to_owned()))
            }
        }

        let dir = TempDir::new().expect("create temp dir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let broken_model = ModelConfig {
            provider: "missing-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        };
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&wire),
            None,
            ResolvedModelTarget {
                wire: Arc::clone(&wire),
                model: TEST_MODEL.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                catalog_model: None,
            },
            BTreeMap::new(),
            BTreeMap::from([("broken-alias".to_owned(), broken_model)]),
            BTreeMap::new(),
            ModelCatalog::default(),
        ));
        let callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::clone(&wire),
            TEST_MODEL.to_owned(),
            Some(resolver),
            None,
        );

        let invalid_cases = [
            (
                "unknown profile",
                json!({ "prompt": "hi", "profile": "missing-profile" }),
                "missing-profile",
            ),
            (
                "unknown provider",
                json!({ "prompt": "hi", "model": "broken-alias" }),
                "missing-provider",
            ),
        ];

        for (label, params, expected_substr) in invalid_cases {
            let err = callback
                .handle_request(HOST_METHOD_COMPLETE, params)
                .await
                .expect_err("resolver param error should fail");
            assert_eq!(err.code, RPC_INVALID_PARAMS, "case `{label}`");
            let message = &err.message;
            assert!(
                message.contains(expected_substr),
                "case `{label}`: expected {expected_substr:?} in {message:?}"
            );
        }

        let internal_callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            wire,
            TEST_MODEL.to_owned(),
            Some(Arc::new(InternalErrorResolver)),
            None,
        );
        let internal_err = internal_callback
            .handle_request(
                HOST_METHOD_COMPLETE,
                json!({ "prompt": "hi", "profile": "any" }),
            )
            .await
            .expect_err("non-param resolver error should fail");
        assert_eq!(internal_err.code, INTERNAL_ERROR);
        assert!(internal_err.message.contains("tls init failed"));
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_propagates_wire_and_stream_errors() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([
            error_turn(ClientError::StreamParse("connect boom".into())),
            stream_events_turn([
                Ok(ResponseEvent::TextDelta("partial".into())),
                Err(ClientError::StreamParse("mid-stream boom".into())),
            ]),
        ]));
        let callback = WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            wire,
            TEST_MODEL.to_owned(),
            None,
            None,
        );

        let wire_err = callback
            .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "one" }))
            .await
            .expect_err("wire error should return internal error");
        assert_eq!(wire_err.code, INTERNAL_ERROR);
        assert!(wire_err.message.contains("connect boom"));

        let stream_err = callback
            .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "two" }))
            .await
            .expect_err("stream error should return internal error");
        assert_eq!(stream_err.code, INTERNAL_ERROR);
        assert!(stream_err.message.contains("mid-stream boom"));
    }

    #[tokio::test]
    async fn scoped_host_callback_emit_hint_forwards_valid_hint_with_plugin_name() {
        let dir = TempDir::new().expect("create temp workspace");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let inner = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::new(ScriptedWire::from_turns([])),
            TEST_MODEL.to_owned(),
            None,
            Some(tx),
        ));
        let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

        let accepted = scoped
            .handle_request(
                HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "Run /diff", "priority": 15 }),
            )
            .await
            .expect("emit_hint valid");
        assert_eq!(accepted["accepted"], true);

        let (plugin_name, hint) = rx.try_recv().expect("forwarded hint");
        assert_eq!(plugin_name, "git-helper");
        assert_eq!(hint.id, "diff");
        assert_eq!(hint.text, "Run /diff");
        assert_eq!(hint.priority, 15);
    }

    #[tokio::test]
    async fn scoped_host_callback_emit_hint_rejects_when_channel_unavailable() {
        let dir = TempDir::new().expect("create temp workspace");
        let inner = Arc::new(test_callback(dir.path()));
        let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

        let unavailable = scoped
            .handle_request(
                HOST_METHOD_EMIT_HINT,
                json!({ "id": "diff", "text": "Run /diff", "priority": 10 }),
            )
            .await
            .expect("emit_hint without channel");
        assert_eq!(unavailable["accepted"], false);
        assert_eq!(unavailable["reason"], "tui hint channel unavailable");
    }

    #[tokio::test]
    async fn scoped_host_callback_emit_hint_rejects_invalid_hints() {
        let dir = TempDir::new().expect("create temp workspace");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let inner = Arc::new(WorkspaceHostCallback::new(
            dir.path().to_path_buf(),
            Arc::new(ScriptedWire::from_turns([])),
            TEST_MODEL.to_owned(),
            None,
            Some(tx),
        ));
        let scoped = ScopedHostCallback::new("git-helper".to_owned(), inner);

        for (label, params) in [
            ("empty id", json!({ "id": "  ", "text": "Run /diff" })),
            ("empty text", json!({ "id": "diff", "text": "   \n\t " })),
            (
                "control id",
                json!({ "id": "bad\nid", "text": "Run /diff" }),
            ),
            (
                "ansi-only text",
                json!({ "id": "diff", "text": "\x1b[31m\x1b[0m" }),
            ),
        ] {
            let rejected = scoped
                .handle_request(HOST_METHOD_EMIT_HINT, params)
                .await
                .expect("emit_hint invalid");
            assert_eq!(rejected["accepted"], false, "case `{label}`");
            assert_eq!(rejected["reason"], "invalid hint", "case `{label}`");
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn workspace_host_callback_send_message_routes_direct_and_broadcast() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = Arc::new(test_callback(dir.path()));
        let mailbox = Arc::new(AgentMailbox::new());
        let (tx_a, _rx_a) = steering_channel();
        let (tx_b, _rx_b) = steering_channel();
        let (tx_plugin, _rx_plugin) = steering_channel();
        mailbox.register("alpha", tx_a);
        mailbox.register("beta", tx_b);
        mailbox.register("coord-plugin", tx_plugin);
        callback.set_mailbox(Some(Arc::clone(&mailbox)));

        let scoped = ScopedHostCallback::new("coord-plugin".to_owned(), Arc::clone(&callback));

        let direct_val = scoped
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "alpha", "body": "check tests" }),
            )
            .await
            .expect("direct send should succeed");
        let direct: HostSendMessageResult =
            serde_json::from_value(direct_val).expect("deserialize direct result");
        assert_eq!(direct.delivered_to, vec!["alpha"]);

        let alpha_inbox = mailbox.drain_inbox("alpha");
        assert_eq!(alpha_inbox.len(), 1);
        assert_eq!(alpha_inbox[0].from, "coord-plugin");
        assert_eq!(alpha_inbox[0].body, "check tests");

        let explicit_val = scoped
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "beta", "body": "override sender", "from": "lead" }),
            )
            .await
            .expect("explicit from send should succeed");
        let explicit: HostSendMessageResult =
            serde_json::from_value(explicit_val).expect("deserialize explicit result");
        assert_eq!(explicit.delivered_to, vec!["beta"]);

        let beta_inbox = mailbox.drain_inbox("beta");
        assert_eq!(beta_inbox.len(), 1);
        assert_eq!(beta_inbox[0].from, "lead");
        assert_eq!(beta_inbox[0].body, "override sender");

        let broadcast_val = scoped
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "*", "body": "all hands" }),
            )
            .await
            .expect("broadcast should succeed");
        let broadcast: HostSendMessageResult =
            serde_json::from_value(broadcast_val).expect("deserialize broadcast result");
        assert_eq!(broadcast.delivered_to, vec!["alpha", "beta"]);
        assert_eq!(mailbox.drain_inbox("alpha").len(), 1);
        assert_eq!(mailbox.drain_inbox("beta").len(), 1);
        assert_eq!(mailbox.drain_inbox("coord-plugin"), []);

        let padded_val = scoped
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "*", "body": "trimmed sender", "from": " alpha " }),
            )
            .await
            .expect("padded from broadcast should succeed");
        let padded: HostSendMessageResult =
            serde_json::from_value(padded_val).expect("deserialize padded result");
        assert_eq!(padded.delivered_to, vec!["beta", "coord-plugin"]);
        assert_eq!(mailbox.drain_inbox("alpha"), []);
        let beta_padded = mailbox.drain_inbox("beta");
        assert_eq!(beta_padded.len(), 1);
        assert_eq!(beta_padded[0].from, "alpha");
        let plugin_padded = mailbox.drain_inbox("coord-plugin");
        assert_eq!(plugin_padded.len(), 1);
        assert_eq!(plugin_padded[0].from, "alpha");
    }

    #[tokio::test]
    async fn workspace_host_callback_send_message_rejects_invalid_and_detached_requests() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let detached_err = callback
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "alpha", "body": "hello" }),
            )
            .await
            .expect_err("detached mailbox should return invalid params");
        assert_eq!(detached_err.code, RPC_INVALID_PARAMS);
        assert!(detached_err.message.contains("no active agent mailbox"));

        let mailbox = Arc::new(AgentMailbox::new());
        let (tx_a, _rx_a) = steering_channel();
        mailbox.register("alpha", tx_a);
        callback.set_mailbox(Some(mailbox));

        for (label, params) in [
            ("empty to", json!({ "to": "   ", "body": "hello" })),
            ("empty body", json!({ "to": "alpha", "body": "  \n " })),
            (
                "empty from",
                json!({ "to": "alpha", "body": "hello", "from": "  \t " }),
            ),
            ("unknown peer", json!({ "to": "ghost", "body": "hello" })),
        ] {
            let err = callback
                .handle_request(HOST_METHOD_SEND_MESSAGE, params)
                .await
                .expect_err("invalid send_message should fail");
            assert_eq!(err.code, RPC_INVALID_PARAMS, "case `{label}`");
        }
    }

    #[tokio::test]
    async fn workspace_host_callback_list_peers_handles_detached_and_attached_mailbox() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let detached_val = callback
            .handle_request(HOST_METHOD_LIST_PEERS, Value::Null)
            .await
            .expect("detached list_peers should succeed");
        let detached: HostListPeersResult =
            serde_json::from_value(detached_val).expect("deserialize detached peers");
        assert_eq!(detached.peers, Vec::<String>::new());

        let mailbox = Arc::new(AgentMailbox::new());
        let (tx_b, _rx_b) = steering_channel();
        let (tx_a, _rx_a) = steering_channel();
        mailbox.register("worker-b", tx_b);
        mailbox.register("worker-a", tx_a);
        callback.set_mailbox(Some(Arc::clone(&mailbox)));

        let attached_val = callback
            .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
            .await
            .expect("attached list_peers should succeed");
        let attached: HostListPeersResult =
            serde_json::from_value(attached_val).expect("deserialize attached peers");
        assert_eq!(attached.peers, vec!["worker-a", "worker-b"]);

        callback.set_mailbox(None);
        let cleared_val = callback
            .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
            .await
            .expect("cleared list_peers should succeed");
        let cleared: HostListPeersResult =
            serde_json::from_value(cleared_val).expect("deserialize cleared peers");
        assert_eq!(cleared.peers, Vec::<String>::new());
    }

    #[tokio::test]
    async fn workspace_host_callback_cross_process_list_peers_and_send_message() {
        let dir = TempDir::new().expect("create temp dir");
        let registry_dir = dir.path().join("peers");
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        std::fs::create_dir_all(repo_a.join(".git")).expect("create repo-a .git");
        std::fs::create_dir_all(repo_b.join(".git")).expect("create repo-b .git");

        let mailbox_a = Arc::new(AgentMailbox::new());
        let (tx_a, _rx_a) = steering_channel();
        _ = mailbox_a.register(ROOT_PEER_ID, tx_a);

        let mailbox_b = Arc::new(AgentMailbox::new());
        let (tx_b, mut rx_b) = steering_channel();
        _ = mailbox_b.register(ROOT_PEER_ID, tx_b);

        let handle_a = PeerSessionHandle::start(
            PeerRegistry::new(registry_dir.clone()),
            Arc::clone(&mailbox_a),
            ROOT_PEER_ID,
            "session-a",
            repo_a,
            Some("Frontend".to_owned()),
        )
        .expect("start handle_a");

        let handle_b = PeerSessionHandle::start(
            PeerRegistry::new(registry_dir.clone()),
            Arc::clone(&mailbox_b),
            ROOT_PEER_ID,
            "session-b",
            repo_b.clone(),
            Some("Backend".to_owned()),
        )
        .expect("start handle_b");

        let callback = test_callback(dir.path());
        callback.set_mailbox(Some(Arc::clone(&mailbox_a)));

        let list_val = callback
            .handle_request(HOST_METHOD_LIST_PEERS, json!({}))
            .await
            .expect("cross-process host/list_peers should succeed");
        let listed: HostListPeersResult =
            serde_json::from_value(list_val).expect("deserialize list_peers");
        assert_eq!(listed.peers, vec!["root", "session:session-b"]);
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].peer_id, "session:session-b");
        assert_eq!(listed.sessions[0].session_id, "session-b");
        assert_eq!(listed.sessions[0].pid, handle_b.record().pid);
        assert_eq!(listed.sessions[0].cwd, repo_b);
        assert_eq!(listed.sessions[0].repo_root, Some(repo_b));
        assert_eq!(listed.sessions[0].title.as_deref(), Some("Backend"));

        let send_val = callback
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "session:session-b", "body": "sync schema" }),
            )
            .await
            .expect("cross-process host/send_message should succeed");
        let sent: HostSendMessageResult =
            serde_json::from_value(send_val).expect("deserialize send_message");
        assert_eq!(sent.delivered_to, vec!["session:session-b"]);

        let (steering_msg, mode) = rx_b.try_recv().expect("steering message queued");
        assert_eq!(mode, SteeringMode::Queue);
        assert!(steering_msg.text.contains("sync schema"));
        assert_eq!(mailbox_b.drain_inbox(ROOT_PEER_ID).len(), 1);

        let registry = PeerRegistry::new(registry_dir);
        let stale_sock = registry.socket_path("stale-peer");
        {
            let _listener =
                std::os::unix::net::UnixListener::bind(&stale_sock).expect("bind temp socket");
        }
        let stale_record = PeerSessionRecord {
            session_id: "stale-peer".to_owned(),
            pid: std::process::id(),
            socket_path: stale_sock,
            cwd: dir.path().to_path_buf(),
            repo_root: None,
            title: None,
            started_at_ms: 1,
        };
        std::fs::write(
            registry.record_path("stale-peer"),
            serde_json::to_vec(&stale_record).expect("serialize stale record"),
        )
        .expect("write stale record");

        let unreachable_err = callback
            .handle_request(
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "session:stale-peer", "body": "ping" }),
            )
            .await
            .expect_err("unreachable peer should fail with internal error");
        assert_eq!(unreachable_err.code, INTERNAL_ERROR);
        assert!(unreachable_err.message.contains("unreachable peer"));

        handle_b.shutdown().await;
        handle_a.shutdown().await;
    }

    #[tokio::test]
    async fn workspace_host_callback_rejects_unknown_methods() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let unknown_err = callback
            .handle_request("host/does_not_exist", json!({}))
            .await
            .expect_err("unknown method should return method not found");
        assert_eq!(unknown_err.code, RPC_METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn workspace_host_callback_tracks_plugin_tasks_and_delivers_completions() {
        let dir = TempDir::new().expect("create temp dir");
        let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
        let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

        let scoped = ScopedHostCallback::new("configured-tools".into(), Arc::clone(&callback));
        scoped.set_manifest_name("tools".into());

        let started = TaskStartedParams {
            task_id: "bg-1".into(),
            kind: "bash".into(),
            label: "cargo test".into(),
            description: Some("Run tests".into()),
            output_path: Some("/tmp/bg-1.log".into()),
            agent_id: Some("worker-1".into()),
        };
        let output = TaskOutputParams {
            task_id: "bg-1".into(),
            stream: TaskOutputStream::Stdout,
            chunk: "test ok\n".into(),
        };
        let finished = TaskFinishedParams {
            task_id: "bg-1".into(),
            state: TaskFinalState::Completed,
            exit_code: Some(0),
            summary: Some("all passed".into()),
        };

        scoped
            .handle_notification(METHOD_TASK_STARTED, serde_json::to_value(&started).unwrap())
            .await;
        scoped
            .handle_notification(METHOD_TASK_OUTPUT, serde_json::to_value(&output).unwrap())
            .await;
        scoped
            .handle_notification(
                METHOD_TASK_FINISHED,
                serde_json::to_value(&finished).unwrap(),
            )
            .await;

        assert_eq!(
            task_rx.try_recv().expect("started event"),
            PluginTaskEvent::Started {
                plugin_name: "tools".into(),
                params: started,
            }
        );
        assert_eq!(
            task_rx.try_recv().expect("output event"),
            PluginTaskEvent::Output {
                plugin_name: "tools".into(),
                params: output,
            }
        );
        assert_eq!(
            task_rx.try_recv().expect("finished event"),
            PluginTaskEvent::Finished {
                plugin_name: "tools".into(),
                params: finished,
            }
        );

        let worker_inbox = mailbox.drain_inbox("worker-1");
        assert_eq!(worker_inbox.len(), 1);
        assert_eq!(worker_inbox[0].from, "plugin:tools");
        assert!(worker_inbox[0].body.contains("bg-1"));
        assert!(worker_inbox[0].body.contains("cargo test"));
        assert!(worker_inbox[0].body.contains("completed (exit code 0)"));
        assert!(worker_inbox[0].body.contains("Summary: all passed"));
        assert!(worker_inbox[0].body.contains("Output log: /tmp/bg-1.log"));
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);

        scoped
            .handle_notification(
                METHOD_TASK_STARTED,
                json!({ "task_id": "bg-2", "kind": "bash", "label": "npm run dev" }),
            )
            .await;
        scoped
            .handle_notification(
                METHOD_TASK_FINISHED,
                json!({ "task_id": "bg-2", "state": "cancelled" }),
            )
            .await;

        let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(root_inbox.len(), 1);
        assert!(root_inbox[0].body.contains("bg-2"));
        assert!(root_inbox[0].body.contains("cancelled"));
    }

    #[tokio::test]
    async fn workspace_host_callback_falls_back_to_root_when_originating_agent_unregisters() {
        let dir = TempDir::new().expect("create temp dir");
        let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
        let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

        let scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
        scoped
            .handle_notification(
                METHOD_TASK_STARTED,
                json!({
                    "task_id": "bg-orphan",
                    "kind": "bash",
                    "label": "long build",
                    "agent_id": "worker-1",
                }),
            )
            .await;
        _ = task_rx.try_recv().expect("started event");

        mailbox.unregister("worker-1");

        scoped
            .handle_notification(
                METHOD_TASK_FINISHED,
                json!({
                    "task_id": "bg-orphan",
                    "state": "completed",
                    "exit_code": 0,
                }),
            )
            .await;

        let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(root_inbox.len(), 1);
        assert_eq!(root_inbox[0].from, "plugin:tools");
        assert!(root_inbox[0].body.contains("bg-orphan"));
        assert!(root_inbox[0].body.contains("completed (exit code 0)"));
    }

    #[tokio::test]
    async fn workspace_host_callback_fails_orphaned_tasks_on_disconnect_and_reload() {
        let dir = TempDir::new().expect("create temp dir");
        let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
        let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

        let tools_scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
        let builder_scoped = ScopedHostCallback::new("builder".into(), Arc::clone(&callback));

        tools_scoped
            .handle_notification(
                METHOD_TASK_STARTED,
                json!({
                    "task_id": "t-1",
                    "kind": "bash",
                    "label": "dev server",
                    "agent_id": "worker-1",
                }),
            )
            .await;
        builder_scoped
            .handle_notification(
                METHOD_TASK_STARTED,
                json!({
                    "task_id": "t-2",
                    "kind": "build",
                    "label": "cargo watch",
                }),
            )
            .await;
        _ = task_rx.try_recv().expect("t-1 started");
        _ = task_rx.try_recv().expect("t-2 started");

        tools_scoped.handle_disconnect().await;

        let disconnect_event = task_rx.try_recv().expect("t-1 failed on disconnect");
        assert_eq!(disconnect_event.plugin_name(), "tools");
        assert_eq!(disconnect_event.task_id(), "t-1");
        assert!(matches!(
            disconnect_event,
            PluginTaskEvent::Finished {
                params: TaskFinishedParams {
                    state: TaskFinalState::Failed,
                    exit_code: None,
                    summary: Some(ref msg),
                    ..
                },
                ..
            } if msg == "plugin process disconnected"
        ));
        assert!(task_rx.try_recv().is_err());

        let worker_inbox = mailbox.drain_inbox("worker-1");
        assert_eq!(worker_inbox.len(), 1);
        assert!(worker_inbox[0].body.contains("t-1"));
        assert!(worker_inbox[0].body.contains("plugin process disconnected"));
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);

        callback.fail_all_tasks("plugin reloaded");

        let reload_event = task_rx.try_recv().expect("t-2 failed on reload");
        assert_eq!(reload_event.plugin_name(), "builder");
        assert_eq!(reload_event.task_id(), "t-2");
        assert!(matches!(
            reload_event,
            PluginTaskEvent::Finished {
                params: TaskFinishedParams {
                    state: TaskFinalState::Failed,
                    exit_code: None,
                    summary: Some(ref msg),
                    ..
                },
                ..
            } if msg == "plugin reloaded"
        ));

        let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
        assert_eq!(root_inbox.len(), 1);
        assert!(root_inbox[0].body.contains("t-2"));
        assert!(root_inbox[0].body.contains("plugin reloaded"));

        builder_scoped.handle_disconnect().await;
        assert!(task_rx.try_recv().is_err());
        assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);
    }

    fn test_callback(workdir: &std::path::Path) -> WorkspaceHostCallback {
        WorkspaceHostCallback::new(
            workdir.to_path_buf(),
            Arc::new(ScriptedWire::from_turns([])),
            TEST_MODEL.to_owned(),
            None,
            None,
        )
    }

    async fn invoke_tool_result(
        callback: &WorkspaceHostCallback,
        name: &str,
    ) -> HostInvokeToolResult {
        let val = callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": name, "arguments": {} }),
            )
            .await
            .expect("invoke_tool returns structured result");
        serde_json::from_value(val).expect("deserialize invoke_tool result")
    }

    async fn complete_prompt(callback: &WorkspaceHostCallback, params: Value) -> String {
        let val = callback
            .handle_request(HOST_METHOD_COMPLETE, params)
            .await
            .expect("host/complete should succeed");
        serde_json::from_value::<HostCompleteResult>(val)
            .expect("deserialize HostCompleteResult")
            .content
    }

    fn test_profile_resolver(
        wire: &Arc<ScriptedWire>,
        default_model: &str,
        profile_name: &str,
        profile_model: &str,
    ) -> Arc<dyn ModelResolver> {
        let profile = AgentProfile {
            model: Some(profile_model.to_owned()),
            ..Default::default()
        };
        Arc::new(ConfigModelResolver::new(
            Arc::clone(wire) as Arc<dyn Wire>,
            None,
            ResolvedModelTarget {
                wire: Arc::clone(wire) as Arc<dyn Wire>,
                model: default_model.to_owned(),
                provider: None,
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                catalog_model: None,
            },
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::from([(profile_name.to_owned(), profile)]),
            ModelCatalog::default(),
        ))
    }

    fn test_task_callback(
        workdir: &std::path::Path,
        task_tx: tokio::sync::mpsc::UnboundedSender<PluginTaskEvent>,
    ) -> (Arc<WorkspaceHostCallback>, Arc<AgentMailbox>) {
        let callback = Arc::new(test_callback(workdir).with_task_event_sender(Some(task_tx)));
        let mailbox = Arc::new(AgentMailbox::new());
        let (root_tx, _root_rx) = steering_channel();
        let (worker_tx, _worker_rx) = steering_channel();
        _ = mailbox.register(ROOT_PEER_ID, root_tx);
        _ = mailbox.register("worker-1", worker_tx);
        callback.set_mailbox(Some(Arc::clone(&mailbox)));
        (callback, mailbox)
    }

    struct StubTool {
        name: &'static str,
        fail: bool,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "stub tool".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                display_arg: None,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
            if self.fail {
                Err(ToolError::InvalidArgs("stub tool failed".into()))
            } else {
                let text = input
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                Ok(ToolOutput::ok(format!("echo:{text}")))
            }
        }
    }

    struct CountingTool {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "counting tool".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: false,
                display_arg: None,
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _input: Value,
        ) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok("executed"))
        }
    }

    struct CountingCallbackHandler {
        decision: PermissionDecision,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ox_core::agent::PermissionHandler for CountingCallbackHandler {
        async fn check(
            &self,
            _request: &ox_core::agent::PermissionRequest<'_>,
        ) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }

    struct MutatingEchoTool;

    #[async_trait]
    impl Tool for MutatingEchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "ok_tool".into(),
                description: "mutating echo tool".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: false,
                display_arg: None,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("default");
            Ok(ToolOutput::ok(format!("echo:{text}")))
        }
    }

    struct RecordingPermissionHandler {
        recorded: Arc<std::sync::Mutex<Vec<Value>>>,
    }

    #[async_trait]
    impl ox_core::agent::PermissionHandler for RecordingPermissionHandler {
        async fn check(
            &self,
            request: &ox_core::agent::PermissionRequest<'_>,
        ) -> PermissionDecision {
            self.recorded
                .lock()
                .expect("lock recorded")
                .push(request.arguments.clone());
            PermissionDecision::Allow
        }
    }

    struct InteractiveCallbackHandler {
        decision: PermissionDecision,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ox_core::agent::PermissionHandler for InteractiveCallbackHandler {
        fn handles_unspecified(&self) -> bool {
            false
        }

        async fn check(
            &self,
            _request: &ox_core::agent::PermissionRequest<'_>,
        ) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }

    #[tokio::test]
    async fn registered_sessions_isolate_mode_workdir_model_and_permission_handler() {
        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        let wire_default = Arc::new(ScriptedWire::from_turns([]));
        let wire_a = Arc::new(ScriptedWire::from_turns([text_turn("reply from A")]));
        let wire_b = Arc::new(ScriptedWire::from_turns([text_turn("reply from B")]));
        let callback = WorkspaceHostCallback::new(
            dir_a.path().to_path_buf(),
            Arc::clone(&wire_default) as Arc<dyn Wire>,
            TEST_MODEL.to_owned(),
            None,
            None,
        );

        let (calls_a, perm_calls_a) = register_test_session(
            &callback,
            "session-a",
            dir_a.path().to_path_buf(),
            SessionMode::Plan,
            Arc::clone(&wire_a) as Arc<dyn Wire>,
            TEST_MODEL,
            PermissionDecision::Deny,
        );
        let (calls_b, perm_calls_b) = register_test_session(
            &callback,
            "session-b",
            dir_b.path().to_path_buf(),
            SessionMode::Yolo,
            Arc::clone(&wire_b) as Arc<dyn Wire>,
            TEST_MODEL_ALT,
            PermissionDecision::Allow,
        );

        let res_a = callback
            .handle_request(
                ox_core::plugin::HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "write_stub", "arguments": {}, "session_id": "session-a" }),
            )
            .await
            .expect("invoke for session-a");
        assert_eq!(res_a["is_error"], true);
        assert_eq!(calls_a.load(Ordering::SeqCst), 0);

        let res_b = callback
            .handle_request(
                ox_core::plugin::HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "write_stub", "arguments": {}, "session_id": "session-b" }),
            )
            .await
            .expect("invoke for session-b");
        assert!(res_b.get("is_error").is_none());
        assert_eq!(res_b["content"], "executed");
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);

        let ask_a = callback
            .handle_request(
                ox_core::plugin::HOST_METHOD_ASK_PERMISSION,
                json!({ "tool_name": "bash", "arguments": {}, "session_id": "session-a" }),
            )
            .await
            .expect("ask for session-a");
        assert_eq!(ask_a["decision"], "deny");
        assert_eq!(perm_calls_a.load(Ordering::SeqCst), 1);
        assert_eq!(perm_calls_b.load(Ordering::SeqCst), 0);

        let comp_b = callback
            .handle_request(
                ox_core::plugin::HOST_METHOD_COMPLETE,
                json!({ "prompt": "hi", "session_id": "session-b" }),
            )
            .await
            .expect("complete for session-b");
        assert_eq!(comp_b["content"], "reply from B");
        assert_eq!(wire_b.recorded_requests()[0].model, TEST_MODEL_ALT);

        callback.unregister_session("session-a");
        callback.unregister_session("session-b");
    }

    struct ConfigurableStubTool {
        name: &'static str,
        read_only: bool,
        output: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for ConfigurableStubTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "configurable stub tool".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: self.read_only,
                display_arg: None,
            }
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _input: Value,
        ) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok(self.output))
        }
    }

    async fn invoke_with_mid_hook_tool_swap(
        mode: SessionMode,
        initial: ConfigurableStubTool,
        refreshed: ConfigurableStubTool,
    ) -> Value {
        let dir = TempDir::new().expect("create temp dir");
        let started_path = dir.path().join("pre-tool-started");
        let release_path = dir.path().join("pre-tool-release");
        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec![initial.name.into()],
            command: vec![
                "sh".into(),
                "-c".into(),
                "touch \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.01; done".into(),
                "sh".into(),
                started_path.display().to_string(),
                release_path.display().to_string(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }]);

        let callback = Arc::new(test_callback(dir.path()));
        *callback
            .session_mode_handle()
            .write()
            .expect("lock session mode") = mode;
        callback.set_hooks(hooks);

        let tool_name = initial.name;
        let mut initial_tools = ToolRegistry::new();
        initial_tools.register(Arc::new(initial));
        callback.set_tools(Arc::new(initial_tools));

        let mut refreshed_tools = ToolRegistry::new();
        refreshed_tools.register(Arc::new(refreshed));
        let refreshed_tools = Arc::new(refreshed_tools);

        let swap_callback = Arc::clone(&callback);
        let swapper = tokio::spawn(async move {
            while !started_path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            swap_callback.set_tools(refreshed_tools);
            std::fs::write(&release_path, "go").expect("write release marker");
        });

        let result = callback
            .handle_request(
                ox_core::plugin::HOST_METHOD_INVOKE_TOOL,
                json!({ "name": tool_name, "arguments": {} }),
            )
            .await
            .expect("invoke_tool should return response");
        swapper.await.expect("swapper task");
        result
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_observes_refreshed_tools_after_pre_tool_use() {
        let old_calls = Arc::new(AtomicUsize::new(0));
        let new_calls = Arc::new(AtomicUsize::new(0));
        let plan_result = invoke_with_mid_hook_tool_swap(
            SessionMode::Plan,
            ConfigurableStubTool {
                name: "refresh_tool",
                read_only: true,
                output: "v1",
                calls: Arc::clone(&old_calls),
            },
            ConfigurableStubTool {
                name: "refresh_tool",
                read_only: false,
                output: "v2",
                calls: Arc::clone(&new_calls),
            },
        )
        .await;
        assert_eq!(plan_result["is_error"], true);
        assert!(
            plan_result["content"]
                .as_str()
                .is_some_and(|text| text.contains("Plan mode")),
            "expected Plan mode denial after tool refresh: {plan_result}"
        );
        assert_eq!(old_calls.load(Ordering::SeqCst), 0);
        assert_eq!(new_calls.load(Ordering::SeqCst), 0);

        let v1_calls = Arc::new(AtomicUsize::new(0));
        let v2_calls = Arc::new(AtomicUsize::new(0));
        let yolo_result = invoke_with_mid_hook_tool_swap(
            SessionMode::Yolo,
            ConfigurableStubTool {
                name: "refresh_tool",
                read_only: true,
                output: "v1",
                calls: Arc::clone(&v1_calls),
            },
            ConfigurableStubTool {
                name: "refresh_tool",
                read_only: true,
                output: "v2",
                calls: Arc::clone(&v2_calls),
            },
        )
        .await;
        assert!(yolo_result.get("is_error").is_none());
        assert_eq!(yolo_result["content"], "v2");
        assert_eq!(v1_calls.load(Ordering::SeqCst), 0);
        assert_eq!(v2_calls.load(Ordering::SeqCst), 1);
    }

    fn register_test_session(
        callback: &WorkspaceHostCallback,
        session_id: &str,
        workdir: std::path::PathBuf,
        mode: SessionMode,
        wire: Arc<dyn Wire>,
        model: &str,
        permission_decision: PermissionDecision,
    ) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let perm_calls = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(CountingTool {
            name: "write_stub",
            calls: Arc::clone(&tool_calls),
        }));
        let tools = Arc::new(tools);
        let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::clone(&tools), model);
        callback.register_session(
            session_id.to_owned(),
            SessionContextUpdate {
                workdir,
                trusted: Some(true),
                tools,
                base_spawner: spawner,
                session_mode: Arc::new(RwLock::new(mode)),
                wire,
                model: model.to_owned(),
                model_resolver: None,
            },
            Arc::new(CountingCallbackHandler {
                decision: permission_decision,
                calls: Arc::clone(&perm_calls),
            }),
        );
        (tool_calls, perm_calls)
    }
}
