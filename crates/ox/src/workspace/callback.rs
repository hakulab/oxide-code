//! Host callback implementation for workspace plugins.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use ox_core::agent::PermissionHandler;
use ox_core::client::{Request, ResponseEvent, Wire};
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::mailbox::{AgentMailbox, MailboxError, PeerSessionRecord};
use ox_core::message::Message;
use ox_core::permissions::{
    PermissionGateContext, evaluate_permission_request, evaluate_tool_permission,
    format_permission_denied,
};
use ox_core::plugin::{
    HOST_METHOD_LOG, HostAskPermissionParams, HostAskPermissionResult, HostCallback,
    HostCompleteParams, HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult,
    HostListPeersResult, HostLogLevel, HostLogParams, HostRequest, HostSendMessageParams,
    HostSendMessageResult, PluginHint, RpcError,
};
use ox_core::subagent::{
    AgentSpawner, INVOKE_SUBAGENT_TOOL_NAME, InvokeSubagentTool, ModelResolver, SpawnError,
    TeamHandle,
};
use ox_core::tools::{Tool as _, ToolContext, ToolRegistry};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub(crate) struct WorkspaceHostCallback {
    workdir: RwLock<PathBuf>,
    trusted: RwLock<Option<bool>>,
    hooks: RwLock<Option<HookRunner>>,
    tools: RwLock<Option<Arc<ToolRegistry>>>,
    base_spawner: RwLock<Option<AgentSpawner>>,
    team: RwLock<Option<Arc<TeamHandle>>>,
    mailbox: RwLock<Option<Arc<AgentMailbox>>>,
    permission_handler: RwLock<Option<Arc<dyn PermissionHandler>>>,
    session_id: Arc<RwLock<Option<String>>>,
    wire: Arc<dyn Wire>,
    model: String,
    model_resolver: Option<Arc<dyn ModelResolver>>,
    hint_tx: Option<mpsc::UnboundedSender<(String, PluginHint)>>,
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
            workdir: RwLock::new(workdir),
            trusted: RwLock::new(None),
            hooks: RwLock::new(None),
            tools: RwLock::new(None),
            base_spawner: RwLock::new(None),
            team: RwLock::new(None),
            mailbox: RwLock::new(None),
            permission_handler: RwLock::new(None),
            session_id: Arc::new(RwLock::new(None)),
            wire,
            model,
            model_resolver,
            hint_tx,
        }
    }

    fn workdir(&self) -> PathBuf {
        self.workdir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_workdir(&self, workdir: PathBuf) {
        let mut guard = self.workdir.write().unwrap_or_else(PoisonError::into_inner);
        *guard = workdir;
    }

    fn trusted(&self) -> Option<bool> {
        *self.trusted.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_trusted(&self, trusted: Option<bool>) {
        let mut guard = self.trusted.write().unwrap_or_else(PoisonError::into_inner);
        *guard = trusted;
    }

    pub(super) fn set_hooks(&self, hooks: HookRunner) {
        let mut guard = self.hooks.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        let mut guard = self.tools.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tools);
    }

    pub(crate) fn set_base_spawner(&self, spawner: AgentSpawner) {
        let mut guard = self
            .base_spawner
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(spawner);
    }

    pub(crate) fn set_team(&self, team: Option<Arc<TeamHandle>>) {
        let mut guard = self.team.write().unwrap_or_else(PoisonError::into_inner);
        *guard = team;
    }

    pub(crate) fn set_mailbox(&self, mailbox: Option<Arc<AgentMailbox>>) {
        let mut guard = self.mailbox.write().unwrap_or_else(PoisonError::into_inner);
        *guard = mailbox;
    }

    pub(crate) fn set_permission_handler(&self, handler: Arc<dyn PermissionHandler>) {
        let mut guard = self
            .permission_handler
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(handler);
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

    fn permission_handler(&self) -> Option<Arc<dyn PermissionHandler>> {
        self.permission_handler
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        let workdir = self.workdir();
        let session_id = self.current_session_id();
        let hooks = self
            .hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runner| runner.without_plugin(plugin_name))
            .unwrap_or_default();
        let handler = self.permission_handler();
        let gate_ctx = PermissionGateContext {
            cwd: &workdir,
            trusted: self.trusted(),
            session_id: session_id.as_deref(),
            hooks: &hooks,
            handler: handler.as_deref(),
        };
        let outcome = evaluate_permission_request(
            &gate_ctx,
            &perm.tool_name,
            &perm.arguments,
            perm.reason.as_deref(),
        )
        .await;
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
        let workdir = self.workdir();
        let session_id = self.current_session_id();
        let hooks = self
            .hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runner| runner.without_plugin(plugin_name))
            .unwrap_or_default();
        let handler = self.permission_handler();

        let gate_ctx = PermissionGateContext {
            cwd: &workdir,
            trusted: self.trusted(),
            session_id: session_id.as_deref(),
            hooks: &hooks,
            handler: handler.as_deref(),
        };
        let perm_outcome =
            evaluate_tool_permission(&gate_ctx, &invoke.name, &invoke.arguments, None).await;
        if perm_outcome.decision != PermissionDecision::Allow {
            let result = HostInvokeToolResult {
                content: format_permission_denied(
                    perm_outcome.decision,
                    perm_outcome.reason.as_deref(),
                ),
                is_error: true,
            };
            return serde_json::to_value(result).map_err(|err| {
                RpcError::internal_error(format!("failed to serialize tool result: {err}"))
            });
        }

        let mut ctx = ToolContext::new(workdir);
        if let Some(trusted) = self.trusted() {
            ctx = ctx.with_trusted(trusted);
        }
        if let Some(sid) = session_id {
            ctx = ctx.with_session_id(sid);
        }
        let base_spawner = if invoke.name == INVOKE_SUBAGENT_TOOL_NAME {
            self.base_spawner
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        } else {
            None
        };
        let outcome = if let Some(mut spawner) = base_spawner {
            spawner = spawner.with_hooks(hooks).with_max_stop_blocks(0);
            if let Some(handler) = handler {
                spawner = spawner.with_permission_handler(handler);
            }
            let team = self
                .team
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let tool = match team {
                Some(team) => InvokeSubagentTool::with_team(spawner, team),
                None => InvokeSubagentTool::new(spawner),
            };
            tool.execute(&ctx, invoke.arguments).await
        } else {
            let tools = self
                .tools
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let Some(tools) = tools else {
                return Err(RpcError::internal_error("tool registry is not initialized"));
            };
            let Some(tool) = tools.get(&invoke.name) else {
                return Err(RpcError::invalid_params(format!(
                    "tool not found: {}",
                    invoke.name
                )));
            };
            tool.execute(&ctx, invoke.arguments).await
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

    async fn handle_complete(&self, complete: HostCompleteParams) -> Result<Value, RpcError> {
        if complete.profile.is_some() && complete.model.is_some() {
            return Err(RpcError::invalid_params(
                "cannot specify both `profile` and `model` in `host/complete`",
            ));
        }

        let has_target = complete.profile.is_some() || complete.model.is_some();
        let (wire, model, max_output_tokens, reasoning_effort) = if let Some(resolver) =
            &self.model_resolver
            && (has_target || complete.reasoning_effort.is_some())
        {
            let target = resolver
                .resolve(
                    complete.profile.as_deref(),
                    complete.model.as_deref(),
                    complete.reasoning_effort,
                )
                .map_err(|err| match err {
                    SpawnError::UnknownProfile(_) | SpawnError::UnknownProvider { .. } => {
                        RpcError::invalid_params(err.to_string())
                    }
                    other => RpcError::internal_error(other.to_string()),
                })?;
            let max_output_tokens = if has_target {
                complete.max_tokens.or(target.max_output_tokens)
            } else {
                complete.max_tokens
            };
            (
                target.wire,
                target.model,
                max_output_tokens,
                target.reasoning_effort,
            )
        } else if let Some(profile) = complete.profile {
            return Err(RpcError::invalid_params(format!(
                "unknown profile `{profile}`"
            )));
        } else {
            (
                Arc::clone(&self.wire),
                complete.model.unwrap_or_else(|| self.model.clone()),
                complete.max_tokens,
                complete.reasoning_effort,
            )
        };

        let req = Request {
            model,
            system: complete.system,
            messages: vec![Message::user(complete.prompt)],
            tools: Vec::new(),
            max_output_tokens,
            reasoning_effort,
        };
        let mut stream = wire
            .stream(req)
            .await
            .map_err(|err| RpcError::internal_error(format!("completion request failed: {err}")))?;
        let mut content = String::new();
        while let Some(event) = stream.next().await {
            let event = event.map_err(|err| {
                RpcError::internal_error(format!("completion stream failed: {err}"))
            })?;
            if let ResponseEvent::TextDelta(delta) = event {
                content.push_str(&delta);
            }
        }
        serde_json::to_value(HostCompleteResult { content }).map_err(|err| {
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

        let mailbox = self
            .mailbox
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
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
        let mailbox = self
            .mailbox
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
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
        if method == HOST_METHOD_LOG
            && let Ok(log_params) = serde_json::from_value::<HostLogParams>(params)
        {
            emit_plugin_log(&log_params);
        }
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
}

#[async_trait]
impl HostCallback for ScopedHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let hook_plugin_name = self
            .manifest_name
            .get()
            .map_or(self.plugin_name.as_str(), String::as_str);
        self.inner
            .handle_request_for(&self.plugin_name, hook_plugin_name, method, params)
            .await
    }

    async fn handle_notification(&self, method: &str, params: Value) {
        self.inner.handle_notification(method, params).await;
    }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use indoc::{formatdoc, indoc};
    use ox_core::agent::{SteeringMode, steering_channel};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ClientError, ReasoningEffort, ResponseEvent, StopReason, Wire};
    use ox_core::hooks::{
        HookConfig, HookErrorPolicy, HookEvent, HookInput, HookRunner, PermissionDecision,
    };
    use ox_core::mailbox::{
        AgentMailbox, PeerRegistry, PeerSessionHandle, PeerSessionRecord, ROOT_PEER_ID,
    };
    use ox_core::message::{Message, ToolSpec};
    use ox_core::plugin::{
        CompactionRpcParams, HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE,
        HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG,
        HOST_METHOD_SEND_MESSAGE, HostAskPermissionResult, HostCallback, HostCompleteResult,
        HostInvokeToolResult, HostListPeersResult, HostSendMessageResult, PluginClient,
        PluginHookSubscription, PluginManifest, RPC_INVALID_PARAMS, RPC_METHOD_NOT_FOUND,
    };
    use ox_core::subagent::{
        AgentSpawner, ConfigModelResolver, INVOKE_SUBAGENT_TOOL_NAME, ResolvedModelTarget,
        TeamEvent, TeamHandle, TeammateState,
    };
    use ox_core::test_support::{
        ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, error_turn, events_turn,
        stream_events_turn, text_turn,
    };
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
    use ox_jsonrpc::INTERNAL_ERROR;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{ScopedHostCallback, WorkspaceHostCallback};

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
        assert_eq!(unset_res.reason, None);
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
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"approved"}}\n'"#
                        .into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["deny_tool".into()],
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}\n'"#
                        .into(),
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
                None,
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
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by policy"}}\n'"#
                        .into(),
                ],
                timeout_ms: Some(5_000),
                on_error: HookErrorPolicy::default(),
            },
            HookConfig {
                event: HookEvent::PermissionRequest,
                matchers: vec!["ask_tool".into()],
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm invoke"}}\n'"#
                        .into(),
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
    async fn workspace_host_callback_invoke_tool_excludes_calling_plugin_from_permission_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_ref = Arc::clone(&hook_calls);

        let caller_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "ox-plugin-caller".into(),
                version: "0.1.0".into(),
                protocol_version: None,
                supported_protocol_versions: Vec::new(),
                capabilities: ox_core::plugin::PluginCapabilities::default(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                }],
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
                services: Vec::new(),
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
    async fn workspace_host_callback_invoke_subagent_strips_calling_plugin_and_disables_stop_blocks()
     {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("subagent verified")]));
        let guard_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "ox-plugin-guard".into(),
                version: "0.1.0".into(),
                protocol_version: None,
                supported_protocol_versions: Vec::new(),
                capabilities: ox_core::plugin::PluginCapabilities::default(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: vec![PluginHookSubscription {
                    event: HookEvent::Stop,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                }],
                prompt_sections: Vec::new(),
                attachment_converters: Vec::new(),
                hints: Vec::new(),
                compaction: false,
                services: Vec::new(),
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
                "-c".into(),
                r"printf 'always block\n' >&2; exit 2".into(),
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
        callback.set_hooks(hooks.clone());
        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            TEST_MODEL,
        )
        .with_hooks(hooks);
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
                display_name: None,
                context_window: Some(4096),
                max_output_tokens: Some(512),
                reasoning_effort: None,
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
                active_skills: None,
                subagent_outputs: None,
            })
            .await
            .expect("compaction/compact should succeed via host/complete");
        assert!(compacted.summary.contains("Ship fixes."));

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
        callback.set_base_spawner(AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            TEST_MODEL,
        ));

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
    async fn workspace_host_callback_invoke_tool_spawns_background_subagent_on_shared_team() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());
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
    async fn workspace_host_callback_rejects_unknown_methods() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = test_callback(dir.path());

        let unknown_err = callback
            .handle_request("host/does_not_exist", json!({}))
            .await
            .expect_err("unknown method should return method not found");
        assert_eq!(unknown_err.code, RPC_METHOD_NOT_FOUND);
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
                read_only: false,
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
            _tool_name: &str,
            _arguments: &Value,
            _reason: Option<&str>,
        ) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }
}
