//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

mod auth;
mod commands;
mod lifecycle;
mod server;

use std::collections::BTreeMap;
use std::sync::Arc;

use ox_jsonrpc::parse_params;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use self::auth::OAuthUrlHook;
pub use self::auth::authenticate_server_cli;
#[cfg(test)]
use self::auth::authenticate_server_cli_impl;
use self::commands::mcp_management_command;
#[cfg(test)]
use self::commands::parse_command_args;
pub use self::server::serve;
use crate::auth::token_store::TokenStore;
use crate::config::McpConfig;
use crate::mcp::{McpClient, McpError, format_stderr_suffix, is_transient_mcp_error};
use crate::protocol::{
    HostLogLevel, HostLogParams, METHOD_SERVICE_RESTART, PluginCommand, PluginServiceState,
    PromptSection, RpcError, RpcRequest, RpcResponse, ServiceRestartParams, ServiceRestartResult,
    ToolCallParams, ToolDefinition, split_tool_name,
};

const LOG_TARGET: &str = "ox_plugin_mcp";

struct DispatchResult {
    response: RpcResponse,
    logs: Vec<HostLogParams>,
}

impl DispatchResult {
    fn reply(response: RpcResponse, logs: Vec<HostLogParams>) -> Self {
        Self { response, logs }
    }
}

fn warn_host_log(message: String) -> HostLogParams {
    HostLogParams {
        level: HostLogLevel::Warn,
        message,
        target: Some(LOG_TARGET.to_owned()),
    }
}

#[derive(Debug, Clone)]
struct ServerFailure {
    state: PluginServiceState,
    message: String,
}

/// Stateful bridge holding connected MCP servers for a plugin session.
struct McpBridge {
    lifecycle: Arc<Mutex<()>>,
    config: McpConfig,
    token_store: Option<TokenStore>,
    oauth_url_hook: Option<OAuthUrlHook>,
    clients: BTreeMap<String, Arc<McpClient>>,
    failed_servers: BTreeMap<String, ServerFailure>,
    tools_by_server: BTreeMap<String, Vec<ToolDefinition>>,
    commands_by_server: BTreeMap<String, Vec<PluginCommand>>,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
    prompt_sections: Vec<PromptSection>,
    shutdown_token: CancellationToken,
    initialized: bool,
    shutting_down: bool,
}

impl McpBridge {
    fn new(config: McpConfig) -> Self {
        Self {
            lifecycle: Arc::new(Mutex::new(())),
            config,
            token_store: None,
            oauth_url_hook: None,
            clients: BTreeMap::new(),
            failed_servers: BTreeMap::new(),
            tools_by_server: BTreeMap::new(),
            commands_by_server: BTreeMap::new(),
            tools: Vec::new(),
            commands: vec![mcp_management_command()],
            prompt_sections: Vec::new(),
            shutdown_token: CancellationToken::new(),
            initialized: false,
            shutting_down: false,
        }
    }

    #[cfg(test)]
    fn with_token_store(mut self, token_store: TokenStore) -> Self {
        self.token_store = Some(token_store);
        self
    }

    #[cfg(test)]
    fn with_oauth_url_hook(mut self, hook: OAuthUrlHook) -> Self {
        self.oauth_url_hook = Some(hook);
        self
    }

    /// Handles one incoming JSON-RPC request without holding the mutex across upstream I/O.
    async fn dispatch_request(
        bridge: &Mutex<Self>,
        req: RpcRequest,
        cancel: CancellationToken,
    ) -> DispatchResult {
        let id = req
            .id
            .expect("serve_ndjson_concurrent filters notifications");

        let mut logs = Vec::new();
        match req.method.as_str() {
            "initialize" => {
                let resp = Self::handle_initialize(
                    bridge,
                    id,
                    req.params.unwrap_or(Value::Null),
                    &mut logs,
                )
                .await;
                DispatchResult::reply(resp, logs)
            }
            "tools/list" => {
                let resp = Self::handle_tools_list(bridge, id, &mut logs).await;
                DispatchResult::reply(resp, logs)
            }
            "tool/call" => {
                let resp = Self::handle_tool_call(
                    bridge,
                    id,
                    req.params.unwrap_or(Value::Null),
                    &mut logs,
                    &cancel,
                )
                .await;
                DispatchResult::reply(resp, logs)
            }
            "command/list" => {
                let resp = Self::handle_command_list(bridge, id, &mut logs).await;
                DispatchResult::reply(resp, logs)
            }
            "command/invoke" => {
                let resp = Self::handle_command_invoke(
                    bridge,
                    id,
                    req.params.unwrap_or(Value::Null),
                    &mut logs,
                )
                .await;
                DispatchResult::reply(resp, logs)
            }
            "prompt/sections" => {
                let resp = Self::handle_prompt_sections(bridge, id, &mut logs).await;
                DispatchResult::reply(resp, logs)
            }
            METHOD_SERVICE_RESTART => {
                let resp = Self::handle_service_restart(
                    bridge,
                    id,
                    req.params.unwrap_or(Value::Null),
                    &mut logs,
                )
                .await;
                DispatchResult::reply(resp, logs)
            }
            other => DispatchResult::reply(
                RpcResponse::err(id, RpcError::method_not_found(other)),
                logs,
            ),
        }
    }

    async fn handle_initialize(
        bridge: &Mutex<Self>,
        id: Value,
        params: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
        let _lifecycle_guard = lifecycle.lock().await;
        {
            let mut guard = bridge.lock().await;
            if let Err(err) = guard.merge_initialize_config(params) {
                return RpcResponse::err(id, err);
            }
        }
        let manifest = Self::initialize_locked_lifecycle(bridge, logs).await;
        RpcResponse::ok_serialize(id, &manifest)
    }

    async fn handle_tools_list(
        bridge: &Mutex<Self>,
        id: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        _ = Self::ensure_initialized(bridge, logs, None).await;
        let guard = bridge.lock().await;
        RpcResponse::ok(id, json!({ "tools": &guard.tools }))
    }

    async fn handle_tool_call(
        bridge: &Mutex<Self>,
        id: Value,
        raw_params: Value,
        logs: &mut Vec<HostLogParams>,
        cancel: &CancellationToken,
    ) -> RpcResponse {
        let params: ToolCallParams = match parse_params("tool/call", raw_params) {
            Ok(parsed) => parsed,
            Err(err) => return RpcResponse::err(id, err),
        };

        let Some((server_name, tool_name)) = split_tool_name(&params.name) else {
            return RpcResponse::err(
                id,
                RpcError::invalid_params(format!(
                    "tool name `{}` must be qualified as `<server>__<tool>`",
                    params.name
                )),
            );
        };

        if !Self::ensure_initialized(bridge, logs, Some(cancel)).await {
            return RpcResponse::err(id, RpcError::request_cancelled("request cancelled"));
        }

        let mut client = {
            let guard = bridge.lock().await;
            match guard.resolve_client(server_name) {
                Ok(client) => client,
                Err(err) => return RpcResponse::err(id, err),
            }
        };

        if client.is_http() && client.is_closed() {
            match Self::reconnect_server(bridge, server_name, Some(&client), logs, Some(cancel))
                .await
            {
                Ok(_) => {
                    if cancel.is_cancelled() {
                        return RpcResponse::err(
                            id,
                            RpcError::request_cancelled("request cancelled"),
                        );
                    }
                    let guard = bridge.lock().await;
                    match guard.resolve_client(server_name) {
                        Ok(fresh) => client = fresh,
                        Err(err) => return RpcResponse::err(id, err),
                    }
                }
                Err(err) => return RpcResponse::err(id, err),
            }
        }

        match client.call_tool(tool_name, params.arguments, cancel).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),
            Err(McpError::Cancelled) => {
                RpcResponse::err(id, RpcError::request_cancelled("request cancelled"))
            }
            Err(_) if cancel.is_cancelled() => {
                RpcResponse::err(id, RpcError::request_cancelled("request cancelled"))
            }
            Err(err) => {
                if client.is_http() && (client.is_closed() || is_transient_mcp_error(&err)) {
                    logs.push(warn_host_log(format!(
                        "MCP HTTP server `{server_name}` failed transiently during tool/call, reconnecting without replaying the call: {err}"
                    )));
                    _ = Self::reconnect_server(bridge, server_name, Some(&client), logs, None)
                        .await;
                } else if client.is_closed() {
                    let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
                    logs.push(warn_host_log(format!(
                        "MCP server `{server_name}` exited unexpectedly during tool/call: {err}{stderr_suffix}"
                    )));
                }
                RpcResponse::err(id, RpcError::internal_error(err.to_string()))
            }
        }
    }

    async fn handle_prompt_sections(
        bridge: &Mutex<Self>,
        id: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        _ = Self::ensure_initialized(bridge, logs, None).await;
        let guard = bridge.lock().await;
        RpcResponse::ok(id, json!({ "sections": &guard.prompt_sections }))
    }

    async fn handle_service_restart(
        bridge: &Mutex<Self>,
        id: Value,
        raw_params: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        let params: ServiceRestartParams = match parse_params(METHOD_SERVICE_RESTART, raw_params) {
            Ok(parsed) => parsed,
            Err(err) => return RpcResponse::err(id, err),
        };

        match Self::reconnect_server(bridge, &params.name, None, logs, None).await {
            Ok((service, manifest)) => {
                let result = ServiceRestartResult {
                    service,
                    manifest: Some(manifest),
                };
                RpcResponse::ok_serialize(id, &result)
            }
            Err(err) => RpcResponse::err(id, err),
        }
    }

    fn resolve_client(&self, server_name: &str) -> Result<Arc<McpClient>, RpcError> {
        if self.shutting_down {
            return Err(RpcError::invalid_request("bridge is shutting down"));
        }
        if let Some(client) = self.clients.get(server_name) {
            return Ok(Arc::clone(client));
        }
        if let Some(failure) = self.failed_servers.get(server_name) {
            return Err(RpcError::internal_error(format!(
                "MCP server `{server_name}` is unavailable: {}",
                failure.message
            )));
        }
        if self.config.servers.contains_key(server_name) {
            return Err(RpcError::internal_error(format!(
                "MCP server `{server_name}` is reconnecting"
            )));
        }
        Err(RpcError::invalid_params(format!(
            "unknown MCP server `{server_name}`"
        )))
    }
}

#[cfg(test)]
mod tests;
