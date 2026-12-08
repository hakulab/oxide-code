//! Host callback implementation for workspace plugins.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use ox_core::client::{Request, ResponseEvent, Wire};
use ox_core::hooks::{HookInput, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::plugin::{
    HOST_METHOD_LOG, HostAskPermissionParams, HostAskPermissionResult, HostCallback,
    HostCompleteParams, HostCompleteResult, HostInvokeToolParams, HostInvokeToolResult,
    HostLogLevel, HostLogParams, HostRequest, PluginHint, RpcError,
};
use ox_core::tools::{ToolContext, ToolRegistry};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub(crate) struct WorkspaceHostCallback {
    workdir: RwLock<PathBuf>,
    hooks: OnceLock<HookRunner>,
    tools: RwLock<Option<Arc<ToolRegistry>>>,
    completion: RwLock<Option<(Arc<dyn Wire>, String)>>,
    hint_tx: RwLock<Option<mpsc::UnboundedSender<(String, PluginHint)>>>,
}

impl WorkspaceHostCallback {
    pub(crate) fn new(workdir: PathBuf) -> Self {
        Self {
            workdir: RwLock::new(workdir),
            hooks: OnceLock::new(),
            tools: RwLock::new(None),
            completion: RwLock::new(None),
            hint_tx: RwLock::new(None),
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

    pub(crate) fn set_hooks(&self, hooks: HookRunner) {
        _ = self.hooks.set(hooks);
    }

    pub(crate) fn set_tools(&self, tools: Arc<ToolRegistry>) {
        let mut guard = self.tools.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tools);
    }

    pub(crate) fn set_completion(&self, wire: Arc<dyn Wire>, model: String) {
        let mut guard = self
            .completion
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some((wire, model));
    }

    pub(crate) fn set_hint_sender(&self, tx: mpsc::UnboundedSender<(String, PluginHint)>) {
        let mut guard = self.hint_tx.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tx);
    }

    async fn handle_request_for(
        &self,
        plugin_name: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match HostRequest::parse(method, params)? {
            Some(HostRequest::Log(log_params)) => Ok(Self::handle_log(&log_params)),
            Some(HostRequest::AskPermission(perm)) => self.handle_ask_permission(perm).await,
            Some(HostRequest::InvokeTool(invoke)) => self.handle_invoke_tool(invoke).await,
            Some(HostRequest::Complete(complete)) => self.handle_complete(complete).await,
            Some(HostRequest::EmitHint(hint)) => Ok(self.handle_emit_hint(plugin_name, hint)),
            None => Err(RpcError::method_not_found(method)),
        }
    }

    fn handle_log(log_params: &HostLogParams) -> Value {
        emit_plugin_log(log_params);
        json!({})
    }

    async fn handle_ask_permission(
        &self,
        perm: HostAskPermissionParams,
    ) -> Result<Value, RpcError> {
        let outcome = if let Some(hooks) = self.hooks.get() {
            let workdir = self.workdir();
            let input = HookInput::permission_request(
                &workdir,
                perm.tool_name,
                perm.arguments,
                perm.reason,
            );
            hooks.evaluate_permission(&input).await
        } else {
            None
        };
        let result = match outcome {
            Some(outcome) => HostAskPermissionResult {
                decision: outcome.decision,
                reason: outcome.reason,
            },

            None => HostAskPermissionResult {
                decision: PermissionDecision::Ask,
                reason: None,
            },
        };
        serde_json::to_value(result).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize permission result: {err}"))
        })
    }

    async fn handle_invoke_tool(&self, invoke: HostInvokeToolParams) -> Result<Value, RpcError> {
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
        let ctx = ToolContext::new(self.workdir());
        let result = match tool.execute(&ctx, invoke.arguments).await {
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
        let completion = self
            .completion
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some((wire, model)) = completion else {
            return Err(RpcError::internal_error(
                "completion wire is not initialized",
            ));
        };
        let req = Request {
            model,
            system: complete.system,
            messages: vec![Message::user(complete.prompt)],
            tools: Vec::new(),
            max_output_tokens: complete.max_tokens,
            reasoning_effort: None,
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
        let sender = self
            .hint_tx
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(tx) = sender
            && tx.send((plugin_name.to_owned(), hint)).is_ok()
        {
            json!({ "accepted": true })
        } else {
            json!({ "accepted": false, "reason": "tui hint channel unavailable" })
        }
    }
}

#[async_trait]
impl HostCallback for WorkspaceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.handle_request_for("plugin", method, params).await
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
    pub(super) plugin_name: String,
    pub(super) inner: Arc<WorkspaceHostCallback>,
}

#[async_trait]
impl HostCallback for ScopedHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.inner
            .handle_request_for(&self.plugin_name, method, params)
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
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ox_core::client::{ClientError, ResponseEvent, StopReason, Wire};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use ox_core::message::{Message, ToolSpec};
    use ox_core::plugin::{
        CompactionRpcParams, HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE,
        HOST_METHOD_EMIT_HINT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LOG, HostAskPermissionResult,
        HostCallback, HostCompleteResult, HostInvokeToolResult, PluginClient, RPC_INVALID_PARAMS,
        RPC_METHOD_NOT_FOUND,
    };
    use ox_core::test_support::ScriptedWire;
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
    use ox_jsonrpc::INTERNAL_ERROR;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{ScopedHostCallback, WorkspaceHostCallback};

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

    #[tokio::test]
    async fn workspace_host_callback_handles_log_requests_for_all_levels() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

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
    async fn workspace_host_callback_ignores_log_and_unknown_notifications() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        callback
            .handle_notification(
                HOST_METHOD_LOG,
                json!({
                    "level": "info",
                    "message": "notification message",
                }),
            )
            .await;
        callback
            .handle_notification(HOST_METHOD_LOG, json!({ "level": "invalid" }))
            .await;
        callback.handle_notification("host/other", json!({})).await;
    }

    #[tokio::test]
    async fn workspace_host_callback_rejects_invalid_log_params() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        let err = callback
            .handle_request(HOST_METHOD_LOG, json!({ "level": "bogus", "message": "x" }))
            .await
            .expect_err("malformed host/log params should fail");
        assert_eq!(err.code, RPC_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn workspace_host_callback_ask_permission_defaults_to_ask_without_hooks() {
        let dir = TempDir::new().expect("create temp dir");
        let unset = WorkspaceHostCallback::new(dir.path().to_path_buf());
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
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());
        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PermissionRequest,
                matcher: Some("allow_tool".into()),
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
                matcher: Some("deny_tool".into()),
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

        let allow_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "allow_tool",
                    "arguments": {},
                }),
            )
            .await
            .expect("allow hook should succeed");
        let allow_res: HostAskPermissionResult =
            serde_json::from_value(allow_val).expect("deserialize allow result");
        assert_eq!(allow_res.decision, PermissionDecision::Allow);
        assert_eq!(allow_res.reason.as_deref(), Some("approved"));

        let deny_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "deny_tool",
                    "arguments": {},
                    "reason": "needs access",
                }),
            )
            .await
            .expect("deny hook should succeed");
        let deny_res: HostAskPermissionResult =
            serde_json::from_value(deny_val).expect("deserialize deny result");
        assert_eq!(deny_res.decision, PermissionDecision::Deny);
        assert_eq!(deny_res.reason.as_deref(), Some("blocked by policy"));

        let nomatch_val = callback
            .handle_request(
                HOST_METHOD_ASK_PERMISSION,
                json!({
                    "tool_name": "other_tool",
                    "arguments": {},
                }),
            )
            .await
            .expect("unmatched tool should default to ask");
        let nomatch_res: HostAskPermissionResult =
            serde_json::from_value(nomatch_val).expect("deserialize ask result");
        assert_eq!(nomatch_res.decision, PermissionDecision::Ask);
        assert_eq!(nomatch_res.reason, None);
    }

    #[tokio::test]
    async fn workspace_host_callback_invoke_tool_errors_when_registry_uninitialized() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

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
    async fn workspace_host_callback_invoke_tool_executes_registered_tools() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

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
    async fn workspace_host_callback_invoke_tool_rejects_missing_tool_and_bad_params() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());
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
    async fn workspace_host_callback_rejects_unknown_methods() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        let unknown_err = callback
            .handle_request("host/does_not_exist", json!({}))
            .await
            .expect_err("unknown method should return method not found");
        assert_eq!(unknown_err.code, RPC_METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_errors_when_wire_uninitialized() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

        let err = callback
            .handle_request(HOST_METHOD_COMPLETE, json!({ "prompt": "hi" }))
            .await
            .expect_err("uninitialized completion wire should fail");
        assert_eq!(err.code, INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_forwards_request_and_concatenates_deltas() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::ReasoningDelta {
                text: "ignored".into(),
                signature: None,
            }),
            Ok(ResponseEvent::TextDelta("Hello, ".into())),
            Ok(ResponseEvent::TextDelta("world!".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));
        callback.set_completion(
            Arc::clone(&wire) as Arc<dyn Wire>,
            "claude-sonnet-5-5".to_owned(),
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
        assert_eq!(recorded[0].model, "claude-sonnet-5-5");
        assert_eq!(recorded[0].system.as_deref(), Some("Be concise"));
        assert_eq!(recorded[0].max_output_tokens, Some(512));
        assert_eq!(recorded[0].messages, vec![Message::user("Summarize this")]);
        assert_eq!(recorded[0].tools, []);
    }

    #[tokio::test]
    async fn workspace_host_callback_complete_propagates_wire_and_stream_errors() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());
        let wire = Arc::new(ScriptedWire::new(vec![
            Err(ClientError::StreamParse("connect boom".into())),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("partial".into())),
                Err(ClientError::StreamParse("mid-stream boom".into())),
            ]),
        ]));
        callback.set_completion(wire, "mock-model".to_owned());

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
    async fn workspace_host_callback_drives_ox_plugin_compaction_end_to_end() {
        let dir = TempDir::new().expect("create temp dir");
        let callback = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta(
                "<compaction-summary>\n## Goal\nShip fixes.\n</compaction-summary>".into(),
            )),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])]));
        callback.set_completion(
            Arc::clone(&wire) as Arc<dyn Wire>,
            "gemini-4-hydrogen".to_owned(),
        );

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
                model: "gemini-4-hydrogen".into(),
                cwd: Some(dir.path().to_path_buf()),
                prompt_file: None,
                prompt_override: None,
                active_skills: None,
            })
            .await
            .expect("compaction/compact should succeed via host/complete");
        assert!(compacted.summary.contains("Ship fixes."));

        let recorded = wire.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].model, "gemini-4-hydrogen");
        assert_eq!(recorded[0].max_output_tokens, Some(1024));
        assert!(recorded[0].system.is_some());

        client.shutdown().await.expect("shutdown compaction plugin");
        plugin_task
            .await
            .expect("join compaction plugin")
            .expect("compaction plugin exits cleanly");
    }

    #[tokio::test]
    async fn workspace_host_callback_set_tools_replaces_earlier_registry() {
        let dir = TempDir::new().expect("create temp workspace");
        let callback = WorkspaceHostCallback::new(dir.path().to_path_buf());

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
    async fn scoped_host_callback_emit_hint_rejects_when_channel_unavailable() {
        let dir = TempDir::new().expect("create temp workspace");
        let inner = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let scoped = ScopedHostCallback {
            plugin_name: "git-helper".to_owned(),
            inner,
        };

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
        let inner = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.set_hint_sender(tx);
        let scoped = ScopedHostCallback {
            plugin_name: "git-helper".to_owned(),
            inner,
        };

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
    async fn scoped_host_callback_emit_hint_forwards_valid_hint_with_plugin_name() {
        let dir = TempDir::new().expect("create temp workspace");
        let inner = Arc::new(WorkspaceHostCallback::new(dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.set_hint_sender(tx);
        let scoped = ScopedHostCallback {
            plugin_name: "git-helper".to_owned(),
            inner,
        };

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
}
