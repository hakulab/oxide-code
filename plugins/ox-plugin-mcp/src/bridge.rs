//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

mod server;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::iter::Peekable;
use std::str::Chars;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use futures_util::future::join_all;
use indoc::indoc;
use ox_jsonrpc::{parse_optional_params, parse_params};
use ox_protocol::display::sanitize_single_line;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub use self::server::serve;
use crate::auth::oauth::{run_interactive_auth, run_interactive_auth_with_options};
use crate::auth::token_store::TokenStore;
use crate::config::{HttpServerConfig, McpConfig, McpServerConfig, redact_serde_string_literals};
use crate::mcp::{
    McpClient, McpError, build_http_client, format_stderr_suffix, is_transient_mcp_error,
};
use crate::protocol::{
    CommandInvokeParams, HostLogLevel, HostLogParams, InitializeParams, METHOD_SERVICE_RESTART,
    PluginCapabilities, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode, PluginManifest, PluginServiceState, PluginServiceStatus,
    PromptSection, RpcError, RpcRequest, RpcResponse, ServiceRestartParams, ServiceRestartResult,
    ToolCallParams, ToolDefinition, split_command_name, split_tool_name,
};

const LOG_TARGET: &str = "ox_plugin_mcp";
const MCP_COMMAND_NAME: &str = "mcp";

pub(super) struct DispatchResult {
    pub(super) response: Option<RpcResponse>,
    pub(super) shutdown: bool,
    pub(super) logs: Vec<HostLogParams>,
}

impl DispatchResult {
    fn reply(response: RpcResponse, logs: Vec<HostLogParams>) -> Self {
        Self {
            response: Some(response),
            shutdown: false,
            logs,
        }
    }

    fn shutdown(response: RpcResponse) -> Self {
        Self {
            response: Some(response),
            shutdown: true,
            logs: Vec::new(),
        }
    }

    fn ignore() -> Self {
        Self {
            response: None,
            shutdown: false,
            logs: Vec::new(),
        }
    }
}

fn warn_host_log(message: String) -> HostLogParams {
    HostLogParams {
        level: HostLogLevel::Warn,
        message,
        target: Some(LOG_TARGET.to_owned()),
    }
}

/// Runs standalone interactive OAuth 2.1 authentication for `server` from `config` and persists
/// the resulting token in the XDG state token store.
pub async fn authenticate_server_cli(config: &McpConfig, server: &str) -> anyhow::Result<String> {
    authenticate_server_cli_impl(config, server, None, None).await
}

type OAuthUrlHook = Arc<dyn Fn(&str) + Send + Sync>;

async fn authenticate_server_cli_impl(
    config: &McpConfig,
    server: &str,
    token_store: Option<TokenStore>,
    oauth_url_hook: Option<OAuthUrlHook>,
) -> anyhow::Result<String> {
    config.validate()?;
    let http = resolve_oauth_http_server(config, server).map_err(|msg| anyhow!("{msg}"))?;
    let cancel = CancellationToken::new();
    run_oauth_for_http_server(&http, token_store, oauth_url_hook, &cancel)
        .await
        .map_err(|msg| anyhow!("{msg}"))?;
    Ok(format!("Authenticated MCP server `{server}`."))
}

fn resolve_oauth_http_server(config: &McpConfig, server: &str) -> Result<HttpServerConfig, String> {
    let Some(raw) = config.servers.get(server) else {
        let configured: Vec<&str> = config.servers.keys().map(String::as_str).collect();
        let detail = if configured.is_empty() {
            "no MCP servers are configured".to_owned()
        } else {
            format!("configured servers: {}", configured.join(", "))
        };
        return Err(format!("unknown MCP server `{server}` ({detail})"));
    };
    let resolved = config.resolve_server(raw);
    let McpServerConfig::Http(http) = resolved else {
        return Err(format!(
            "MCP server `{server}` is a stdio server and does not support OAuth"
        ));
    };
    if http.oauth.is_none() {
        return Err(format!(
            "MCP server `{server}` does not have `[oauth]` configured"
        ));
    }
    Ok(http)
}

async fn run_oauth_for_http_server(
    http: &HttpServerConfig,
    token_store: Option<TokenStore>,
    oauth_url_hook: Option<OAuthUrlHook>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let oauth_config = http
        .oauth
        .as_ref()
        .expect("validated oauth config is present");
    let http_client = build_http_client(http)
        .await
        .map_err(|err| err.to_string())?;
    let store = match token_store {
        Some(store) => store,
        None => TokenStore::default_store().map_err(|err| err.to_string())?,
    };
    if let Some(hook) = oauth_url_hook {
        _ = run_interactive_auth_with_options(
            &http.url,
            oauth_config,
            &http_client,
            &store,
            Duration::from_secs(10),
            cancel,
            move |url| hook(url),
        )
        .await
        .map_err(|err| err.to_string())?;
    } else {
        _ = run_interactive_auth(&http.url, oauth_config, &http_client, &store, cancel)
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct InlineMcpConfig {
    defer_tools: Option<bool>,
    timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    max_list_pages: Option<usize>,
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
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

    /// Handles a single incoming JSON-RPC request without holding the mutex across upstream MCP I/O.
    async fn dispatch_request(bridge: &Mutex<Self>, req: RpcRequest) -> DispatchResult {
        let Some(id) = req.id else {
            return DispatchResult::ignore();
        };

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
            "shutdown" => {
                Self::begin_shutdown(bridge).await;
                DispatchResult::shutdown(RpcResponse::ok(id, json!({})))
            }
            other => DispatchResult::reply(
                RpcResponse::err(id, RpcError::method_not_found(other)),
                logs,
            ),
        }
    }

    /// Marks the bridge as shutting down so no concurrent request can lazily re-initialize it.
    async fn begin_shutdown(bridge: &Mutex<Self>) {
        let mut guard = bridge.lock().await;
        guard.shutting_down = true;
        guard.shutdown_token.cancel();
    }

    /// Shuts down all connected MCP servers cleanly without holding the lock across transport I/O.
    async fn shutdown_shared(bridge: &Mutex<Self>) {
        Self::begin_shutdown(bridge).await;
        let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
        let _lifecycle_guard = lifecycle.lock().await;
        let clients = {
            let mut guard = bridge.lock().await;
            guard.shutting_down = true;
            guard.drain_for_shutdown()
        };
        shutdown_clients(clients).await;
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
        Self::ensure_initialized(bridge, logs).await;
        let guard = bridge.lock().await;
        RpcResponse::ok(id, json!({ "tools": &guard.tools }))
    }

    async fn handle_tool_call(
        bridge: &Mutex<Self>,
        id: Value,
        raw_params: Value,
        logs: &mut Vec<HostLogParams>,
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

        Self::ensure_initialized(bridge, logs).await;
        let mut client = {
            let guard = bridge.lock().await;
            match guard.resolve_client(server_name) {
                Ok(client) => client,
                Err(err) => return RpcResponse::err(id, err),
            }
        };

        if client.is_http() && client.is_closed() {
            match Self::reconnect_server(bridge, server_name, Some(&client), logs).await {
                Ok(_) => {
                    let guard = bridge.lock().await;
                    match guard.resolve_client(server_name) {
                        Ok(fresh) => client = fresh,
                        Err(err) => return RpcResponse::err(id, err),
                    }
                }
                Err(err) => return RpcResponse::err(id, err),
            }
        }

        match client.call_tool(tool_name, params.arguments).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),
            Err(err) => {
                if client.is_http() && (client.is_closed() || is_transient_mcp_error(&err)) {
                    logs.push(warn_host_log(format!(
                        "MCP HTTP server `{server_name}` failed transiently during tool/call, reconnecting without replaying the call: {err}"
                    )));
                    _ = Self::reconnect_server(bridge, server_name, Some(&client), logs).await;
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

    async fn handle_command_list(
        bridge: &Mutex<Self>,
        id: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        Self::ensure_initialized(bridge, logs).await;
        let snapshot: Vec<(String, Arc<McpClient>)> = {
            let guard = bridge.lock().await;
            guard
                .clients
                .iter()
                .map(|(name, client)| (name.clone(), Arc::clone(client)))
                .collect()
        };

        let results = join_all(snapshot.into_iter().map(|(name, client)| async move {
            let outcome = client.list_prompts(None).await;
            (name, client, outcome)
        }))
        .await;

        let mut reconnect_candidates = Vec::new();
        {
            let mut guard = bridge.lock().await;
            for (name, client, outcome) in results {
                match outcome {
                    Ok(server_commands) => {
                        if guard
                            .clients
                            .get(&name)
                            .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        {
                            guard.commands_by_server.insert(name, server_commands);
                        }
                    }

                    Err(err)
                        if client.is_http()
                            && (client.is_closed() || is_transient_mcp_error(&err)) =>
                    {
                        reconnect_candidates.push((name, client, err));
                    }

                    Err(err) => {
                        let stderr_suffix = if client.is_closed() {
                            format_stderr_suffix(client.stderr_tail().as_deref())
                        } else {
                            String::new()
                        };
                        tracing::debug!(
                            server = %name,
                            error = %err,
                            "failed to refresh prompts from MCP server, retaining prior commands"
                        );
                        logs.push(warn_host_log(format!(
                            "failed to refresh prompts from MCP server `{name}`: {err}{stderr_suffix}"
                        )));
                    }
                }
            }
        }

        for (name, client, err) in reconnect_candidates {
            tracing::debug!(
                server = %name,
                error = %err,
                "attempting mid-session HTTP reconnect after transient prompts/list failure"
            );
            if let Err(reconnect_err) =
                Self::reconnect_server(bridge, &name, Some(&client), logs).await
            {
                logs.push(warn_host_log(format!(
                    "failed to reconnect MCP server `{name}` during command/list: {}",
                    reconnect_err.message
                )));
            }
        }

        let mut guard = bridge.lock().await;
        let bridge = &mut *guard;
        bridge
            .commands_by_server
            .retain(|name, _| bridge.clients.contains_key(name));
        bridge.rebuild_commands();

        RpcResponse::ok(id, json!({ "commands": &bridge.commands }))
    }

    async fn handle_command_invoke(
        bridge: &Mutex<Self>,
        id: Value,
        raw_params: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        let params: CommandInvokeParams = match parse_params("command/invoke", raw_params) {
            Ok(parsed) => parsed,
            Err(err) => return RpcResponse::err(id, err),
        };

        match Self::invoke_command(bridge, params, logs).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn invoke_command(
        bridge: &Mutex<Self>,
        params: CommandInvokeParams,
        logs: &mut Vec<HostLogParams>,
    ) -> Result<PluginCommandOutput, RpcError> {
        if params.name == MCP_COMMAND_NAME {
            return Self::handle_mcp_command(bridge, &params.args, logs).await;
        }

        let Some((server_name, prompt_name)) = split_command_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "command name `{}` must be qualified as `<server>:<prompt>`",
                params.name
            )));
        };

        Self::ensure_initialized(bridge, logs).await;
        let (mut client, declared_command) = {
            let guard = bridge.lock().await;
            let client = guard.resolve_client(server_name)?;
            let cmd = guard
                .commands
                .iter()
                .find(|c| c.name == params.name)
                .cloned();
            (client, cmd)
        };

        let declared_args = declared_command
            .as_ref()
            .map_or(&[][..], |cmd| cmd.arguments.as_slice());
        let arguments = parse_command_args(&params.args, declared_args);

        if let Some(cmd) = &declared_command {
            let missing: Vec<&str> = cmd
                .arguments
                .iter()
                .filter(|arg| {
                    arg.required && arguments.get(&arg.name).is_none_or(|v| v.trim().is_empty())
                })
                .map(|arg| arg.name.as_str())
                .collect();
            if !missing.is_empty() {
                return Err(RpcError::invalid_params(format!(
                    "missing required arguments for `{}`: {}",
                    params.name,
                    missing.join(", ")
                )));
            }
        }

        if client.is_http() && client.is_closed() {
            _ = Self::reconnect_server(bridge, server_name, Some(&client), logs).await?;
            let guard = bridge.lock().await;
            client = guard.resolve_client(server_name)?;
        }

        match client.get_prompt(prompt_name, &arguments).await {
            Ok(output) => Ok(output),
            Err(err)
                if client.is_http() && (client.is_closed() || is_transient_mcp_error(&err)) =>
            {
                logs.push(warn_host_log(format!(
                    "MCP HTTP server `{server_name}` failed transiently during command/invoke, reconnecting and retrying once: {err}"
                )));
                match Self::reconnect_server(bridge, server_name, Some(&client), logs).await {
                    Ok((status, _)) if status.state == PluginServiceState::Ready => {
                        let fresh_client = {
                            let guard = bridge.lock().await;
                            guard.resolve_client(server_name)?
                        };
                        fresh_client
                            .get_prompt(prompt_name, &arguments)
                            .await
                            .map_err(|retry_err| RpcError::internal_error(retry_err.to_string()))
                    }
                    Ok((status, _)) => Err(RpcError::internal_error(
                        status.error.unwrap_or_else(|| err.to_string()),
                    )),
                    Err(_) => Err(RpcError::internal_error(err.to_string())),
                }
            }
            Err(err) => {
                if client.is_closed() {
                    let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
                    logs.push(warn_host_log(format!(
                        "MCP server `{server_name}` exited unexpectedly during command/invoke: {err}{stderr_suffix}"
                    )));
                }
                Err(RpcError::internal_error(err.to_string()))
            }
        }
    }

    async fn handle_mcp_command(
        bridge: &Mutex<Self>,
        raw_args: &str,
        logs: &mut Vec<HostLogParams>,
    ) -> Result<PluginCommandOutput, RpcError> {
        let tokens: Vec<&str> = raw_args.split_whitespace().collect();
        match tokens.as_slice() {
            ["reconnect"] => {
                let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
                let _lifecycle_guard = lifecycle.lock().await;
                {
                    let guard = bridge.lock().await;
                    if guard.shutting_down {
                        return Err(RpcError::invalid_request("bridge is shutting down"));
                    }
                    if guard.config.servers.is_empty() {
                        return Ok(PluginCommandOutput {
                            content: "No MCP servers are configured.".to_owned(),
                            description: Some("Reconnect MCP servers".to_owned()),
                            mode: PluginCommandOutputMode::Markdown,
                            view: None,
                            manifest: None,
                        });
                    }
                }

                let manifest = Box::pin(Self::initialize_locked_lifecycle(bridge, logs)).await;
                let mut content = String::from("Reconnected MCP servers:\n");
                for status in &manifest.services {
                    _ = writeln!(content, "- {}", format_service_status_bullet(status));
                }

                Ok(PluginCommandOutput {
                    content: content.trim_end().to_owned(),
                    description: Some("Reconnect MCP servers".to_owned()),
                    mode: PluginCommandOutputMode::Markdown,
                    view: None,
                    manifest: Some(manifest),
                })
            }

            ["reconnect", server] => {
                let configured: Vec<String> = {
                    let guard = bridge.lock().await;
                    guard.config.servers.keys().cloned().collect()
                };
                if !configured.iter().any(|name| name == server) {
                    let detail = if configured.is_empty() {
                        "no MCP servers are configured".to_owned()
                    } else {
                        format!("configured servers: {}", configured.join(", "))
                    };
                    return Err(RpcError::invalid_params(format!(
                        "unknown MCP server `{server}` ({detail})"
                    )));
                }

                let (status, manifest) = Self::reconnect_server(bridge, server, None, logs).await?;
                let content = format_single_reconnect_summary(&status);
                Ok(PluginCommandOutput {
                    content,
                    description: Some(format!("Reconnect MCP server `{server}`")),
                    mode: PluginCommandOutputMode::Markdown,
                    view: None,
                    manifest: Some(manifest),
                })
            }

            ["auth", server] => Self::handle_mcp_auth_command(bridge, server, logs).await,

            _ => Err(RpcError::invalid_params(
                "usage: /mcp reconnect [server] | /mcp auth <server>",
            )),
        }
    }

    async fn handle_mcp_auth_command(
        bridge: &Mutex<Self>,
        server: &str,
        logs: &mut Vec<HostLogParams>,
    ) -> Result<PluginCommandOutput, RpcError> {
        let (http_config, token_store, oauth_url_hook, shutdown_token) = {
            let guard = bridge.lock().await;
            if guard.shutting_down {
                return Err(RpcError::invalid_request("bridge is shutting down"));
            }
            let http = resolve_oauth_http_server(&guard.config, server)
                .map_err(RpcError::invalid_params)?;
            (
                http,
                guard.token_store.clone(),
                guard.oauth_url_hook.clone(),
                guard.shutdown_token.clone(),
            )
        };

        run_oauth_for_http_server(&http_config, token_store, oauth_url_hook, &shutdown_token)
            .await
            .map_err(RpcError::internal_error)?;

        let (status, manifest) = Self::reconnect_server(bridge, server, None, logs).await?;
        let content = match status.state {
            PluginServiceState::Ready => match status.summary.as_deref() {
                Some(summary) => {
                    format!("Authenticated and connected MCP server `{server}`: ready ({summary}).")
                }
                None => format!("Authenticated and connected MCP server `{server}`: ready."),
            },
            _ => format_single_reconnect_summary(&status),
        };
        Ok(PluginCommandOutput {
            content,
            description: Some(format!("Authenticate MCP server `{server}`")),
            mode: PluginCommandOutputMode::Markdown,
            view: None,
            manifest: Some(manifest),
        })
    }

    async fn handle_prompt_sections(
        bridge: &Mutex<Self>,
        id: Value,
        logs: &mut Vec<HostLogParams>,
    ) -> RpcResponse {
        Self::ensure_initialized(bridge, logs).await;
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

        match Self::reconnect_server(bridge, &params.name, None, logs).await {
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

    async fn reconnect_server(
        bridge: &Mutex<Self>,
        name: &str,
        expected: Option<&Arc<McpClient>>,
        logs: &mut Vec<HostLogParams>,
    ) -> Result<(PluginServiceStatus, PluginManifest), RpcError> {
        let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
        let _lifecycle_guard = lifecycle.lock().await;
        let (already_initialized, server_known) = {
            let guard = bridge.lock().await;
            if guard.shutting_down {
                return Err(RpcError::invalid_request("bridge is shutting down"));
            }
            (guard.initialized, guard.config.servers.contains_key(name))
        };
        if !server_known {
            return Err(RpcError::invalid_params(format!(
                "unknown MCP server `{name}`"
            )));
        }
        if !already_initialized {
            let manifest = Box::pin(Self::initialize_locked_lifecycle(bridge, logs)).await;
            let service = manifest
                .services
                .iter()
                .find(|s| s.name == name)
                .cloned()
                .unwrap_or_else(|| PluginServiceStatus {
                    name: name.to_owned(),
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some("server status unavailable after initialization".to_owned()),
                });
            return Ok((service, manifest));
        }

        let (server_config, deferred, old_client, token_store, shutdown_token) = {
            let mut guard = bridge.lock().await;
            if let Some(expected_client) = expected
                && guard
                    .clients
                    .get(name)
                    .is_some_and(|current| !Arc::ptr_eq(current, expected_client))
            {
                let manifest = guard.build_manifest();
                let service = manifest
                    .services
                    .iter()
                    .find(|s| s.name == name)
                    .cloned()
                    .unwrap_or_else(|| PluginServiceStatus {
                        name: name.to_owned(),
                        state: PluginServiceState::Ready,
                        summary: None,
                        error: None,
                    });
                return Ok((service, manifest));
            }
            let Some(raw_server_config) = guard.config.servers.get(name) else {
                return Err(RpcError::invalid_params(format!(
                    "unknown MCP server `{name}`"
                )));
            };
            let deferred = guard.config.should_defer_tools(raw_server_config);
            let server_config = guard.config.resolve_server(raw_server_config);
            let old_client = guard.clients.remove(name);
            guard.failed_servers.remove(name);
            guard.tools_by_server.remove(name);
            guard.commands_by_server.remove(name);
            guard.rebuild_tools();
            guard.rebuild_commands();
            let token_store = guard.token_store.clone();
            let shutdown_token = guard.shutdown_token.clone();
            (
                server_config,
                deferred,
                old_client,
                token_store,
                shutdown_token,
            )
        };

        if let Some(old_client) = old_client {
            old_client.shutdown_shared().await;
        }

        let outcome = Box::pin(initialize_server(
            name,
            &server_config,
            deferred,
            token_store,
            &shutdown_token,
        ))
        .await;

        let mut guard = bridge.lock().await;
        if guard.shutting_down {
            drop(guard);
            if let Ok(output) = outcome {
                output.client.shutdown().await;
            }
            return Err(RpcError::invalid_request("bridge is shutting down"));
        }
        let service = guard.apply_restart_outcome(name.to_owned(), outcome, logs);
        Ok((service, guard.build_manifest()))
    }

    fn apply_restart_outcome(
        &mut self,
        name: String,
        outcome: Result<ServerInitOutput, ServerFailure>,
        logs: &mut Vec<HostLogParams>,
    ) -> PluginServiceStatus {
        let service = match outcome {
            Ok(output) => {
                let summary = format_tool_count(output.tools.len());
                self.tools_by_server.insert(name.clone(), output.tools);
                self.commands_by_server
                    .insert(name.clone(), output.commands);
                self.clients.insert(name.clone(), Arc::new(output.client));
                PluginServiceStatus {
                    name,
                    state: PluginServiceState::Ready,
                    summary: Some(summary),
                    error: None,
                }
            }

            Err(failure) => {
                tracing::debug!(
                    server = %name,
                    state = ?failure.state,
                    error = %failure.message,
                    "MCP server failed to restart"
                );
                if failure.state != PluginServiceState::AuthRequired {
                    logs.push(warn_host_log(format!(
                        "MCP server `{name}` failed to restart: {}",
                        failure.message
                    )));
                }
                let state = failure.state;
                let message = failure.message.clone();
                self.failed_servers.insert(name.clone(), failure);
                PluginServiceStatus {
                    name,
                    state,
                    summary: None,
                    error: Some(message),
                }
            }
        };

        self.rebuild_tools();
        self.rebuild_commands();
        service
    }

    async fn ensure_initialized(bridge: &Mutex<Self>, logs: &mut Vec<HostLogParams>) {
        let lifecycle = {
            let guard = bridge.lock().await;
            if guard.initialized || guard.shutting_down {
                return;
            }
            Arc::clone(&guard.lifecycle)
        };
        let _lifecycle_guard = lifecycle.lock().await;
        let should_init = {
            let guard = bridge.lock().await;
            !guard.initialized && !guard.shutting_down
        };
        if should_init {
            _ = Self::initialize_locked_lifecycle(bridge, logs).await;
        }
    }

    async fn initialize_locked_lifecycle(
        bridge: &Mutex<Self>,
        logs: &mut Vec<HostLogParams>,
    ) -> PluginManifest {
        let (old_clients, server_entries, token_store, shutdown_token) = {
            let mut guard = bridge.lock().await;
            let old_clients = guard.drain_for_shutdown();
            let server_entries: Vec<(String, McpServerConfig, bool)> = guard
                .config
                .servers
                .iter()
                .map(|(name, server_config)| {
                    let deferred = guard.config.should_defer_tools(server_config);
                    let resolved = guard.config.resolve_server(server_config);
                    (name.clone(), resolved, deferred)
                })
                .collect();
            let token_store = guard.token_store.clone();
            let shutdown_token = guard.shutdown_token.clone();
            (old_clients, server_entries, token_store, shutdown_token)
        };

        shutdown_clients(old_clients).await;

        let results: Vec<(String, Result<ServerInitOutput, ServerFailure>)> = join_all(
            server_entries
                .into_iter()
                .map(|(name, server_config, deferred)| {
                    let cancel = shutdown_token.clone();
                    let store = token_store.clone();
                    async move {
                        let outcome =
                            initialize_server(&name, &server_config, deferred, store, &cancel)
                                .await;
                        (name, outcome)
                    }
                }),
        )
        .await;

        let mut clients = BTreeMap::new();
        let mut failed_servers = BTreeMap::new();
        let mut tools_by_server = BTreeMap::new();
        let mut commands_by_server = BTreeMap::new();

        for (name, outcome) in results {
            match outcome {
                Ok(output) => {
                    tools_by_server.insert(name.clone(), output.tools);
                    commands_by_server.insert(name.clone(), output.commands);
                    clients.insert(name, Arc::new(output.client));
                }

                Err(failure) => {
                    tracing::debug!(
                        server = %name,
                        state = ?failure.state,
                        error = %failure.message,
                        "MCP server failed to initialize, continuing without it"
                    );
                    if failure.state != PluginServiceState::AuthRequired {
                        logs.push(warn_host_log(format!(
                            "MCP server `{name}` failed to initialize: {}",
                            failure.message
                        )));
                    }
                    failed_servers.insert(name, failure);
                }
            }
        }

        let (shutting_down, manifest) = {
            let mut guard = bridge.lock().await;
            if guard.shutting_down {
                (true, guard.build_manifest())
            } else {
                guard.clients = clients;
                guard.failed_servers = failed_servers;
                guard.tools_by_server = tools_by_server;
                guard.commands_by_server = commands_by_server;
                guard.rebuild_tools();
                guard.rebuild_commands();
                guard.initialized = true;
                return guard.build_manifest();
            }
        };
        if shutting_down {
            shutdown_clients(clients.into_values()).await;
        }
        manifest
    }

    fn drain_for_shutdown(&mut self) -> Vec<Arc<McpClient>> {
        self.initialized = false;
        self.failed_servers.clear();
        self.tools_by_server.clear();
        self.commands_by_server.clear();
        self.tools.clear();
        self.commands.clear();
        self.prompt_sections.clear();
        std::mem::take(&mut self.clients).into_values().collect()
    }

    fn merge_initialize_config(&mut self, params: Value) -> Result<(), RpcError> {
        let parsed: InitializeParams<Option<InlineMcpConfig>> =
            parse_optional_params("initialize", params).map_err(|mut err| {
                err.message = redact_serde_string_literals(&err.message);
                err
            })?;
        let Some(inline) = parsed.config else {
            return Ok(());
        };
        if inline.defer_tools.is_none()
            && inline.timeout_ms.is_none()
            && inline.startup_timeout_ms.is_none()
            && inline.max_list_pages.is_none()
            && inline.servers.is_empty()
        {
            return Ok(());
        }

        let candidate = McpConfig {
            defer_tools: inline.defer_tools.unwrap_or(self.config.defer_tools),
            timeout_ms: inline.timeout_ms.or(self.config.timeout_ms),
            startup_timeout_ms: inline.startup_timeout_ms.or(self.config.startup_timeout_ms),
            max_list_pages: inline.max_list_pages.or(self.config.max_list_pages),
            servers: inline.servers,
        };
        candidate
            .validate()
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))?;

        self.config.defer_tools = candidate.defer_tools;
        self.config.timeout_ms = candidate.timeout_ms;
        self.config.startup_timeout_ms = candidate.startup_timeout_ms;
        self.config.max_list_pages = candidate.max_list_pages;
        self.config.servers.extend(candidate.servers);
        Ok(())
    }

    fn rebuild_tools(&mut self) {
        self.tools = self
            .tools_by_server
            .values()
            .flat_map(|server_tools| server_tools.iter().cloned())
            .collect();
        self.prompt_sections = build_mcp_tools_prompt_section(&self.tools)
            .into_iter()
            .collect();
    }

    fn rebuild_commands(&mut self) {
        let mut commands = vec![mcp_management_command()];
        commands.extend(
            self.commands_by_server
                .values()
                .flat_map(|server_commands| server_commands.iter().cloned()),
        );
        self.commands = commands;
    }

    fn build_manifest(&self) -> PluginManifest {
        let mut services = Vec::with_capacity(self.config.servers.len());
        for name in self.config.servers.keys() {
            if self.clients.contains_key(name) {
                let tool_count = self.tools_by_server.get(name).map_or(0, Vec::len);
                services.push(PluginServiceStatus {
                    name: name.clone(),
                    state: PluginServiceState::Ready,
                    summary: Some(format_tool_count(tool_count)),
                    error: None,
                });
            } else if let Some(failure) = self.failed_servers.get(name) {
                services.push(PluginServiceStatus {
                    name: name.clone(),
                    state: failure.state,
                    summary: None,
                    error: Some(failure.message.clone()),
                });
            }
        }

        PluginManifest {
            capabilities: PluginCapabilities {
                dynamic_commands: true,
                dynamic_prompt_sections: true,
                service_restart: true,
                ..PluginCapabilities::default()
            },
            tools: self.tools.clone(),
            commands: self.commands.clone(),
            prompt_sections: self.prompt_sections.clone(),
            services,
            ..PluginManifest::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
        }
    }

    fn resolve_client(&self, server_name: &str) -> Result<Arc<McpClient>, RpcError> {
        if let Some(client) = self.clients.get(server_name) {
            return Ok(Arc::clone(client));
        }
        if let Some(failure) = self.failed_servers.get(server_name) {
            return Err(RpcError::internal_error(format!(
                "MCP server `{server_name}` is unavailable: {}",
                failure.message
            )));
        }
        Err(RpcError::invalid_params(format!(
            "unknown MCP server `{server_name}`"
        )))
    }
}

async fn shutdown_clients(clients: impl IntoIterator<Item = Arc<McpClient>>) {
    join_all(clients.into_iter().map(McpClient::shutdown_shared)).await;
}

enum CommandArgToken {
    Named(String, String),
    Positional(String),
}

fn parse_command_args(raw_args: &str, declared: &[PluginCommandArg]) -> BTreeMap<String, String> {
    let mut parsed = BTreeMap::new();
    let mut positionals = Vec::new();

    for token in tokenize_command_args(raw_args) {
        match token {
            CommandArgToken::Named(key, value) if declared.iter().any(|arg| arg.name == key) => {
                parsed.insert(key, value);
            }
            CommandArgToken::Named(key, value) => {
                positionals.push(format!("{key}={value}"));
            }
            CommandArgToken::Positional(value) => {
                positionals.push(value);
            }
        }
    }

    let unassigned: Vec<&str> = declared
        .iter()
        .map(|arg| arg.name.as_str())
        .filter(|name| !parsed.contains_key(*name))
        .collect();
    let mut pos_iter = positionals.into_iter();
    for (idx, name) in unassigned.iter().enumerate() {
        if idx + 1 == unassigned.len() {
            let rest: Vec<String> = pos_iter.collect();
            if !rest.is_empty() {
                parsed.insert((*name).to_owned(), rest.join(" "));
            }
            break;
        }
        let Some(value) = pos_iter.next() else {
            break;
        };
        parsed.insert((*name).to_owned(), value);
    }

    parsed
}

fn tokenize_command_args(input: &str) -> Vec<CommandArgToken> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }

        if ch == '"' || ch == '\'' {
            let value = read_quoted(&mut chars, ch);
            tokens.push(CommandArgToken::Positional(value));
            continue;
        }

        let mut head = String::new();
        let mut is_named = false;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            if c == '=' && !head.is_empty() {
                chars.next();
                is_named = true;
                break;
            }
            head.push(c);
            chars.next();
        }

        if is_named {
            let value = match chars.peek().copied() {
                Some(quote @ ('"' | '\'')) => read_quoted(&mut chars, quote),
                _ => read_unquoted(&mut chars),
            };
            tokens.push(CommandArgToken::Named(head, value));
        } else {
            tokens.push(CommandArgToken::Positional(head));
        }
    }

    tokens
}

fn read_quoted(chars: &mut Peekable<Chars<'_>>, quote: char) -> String {
    chars.next();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            break;
        }
        if quote == '"'
            && c == '\\'
            && let Some(&next @ ('"' | '\\')) = chars.peek()
        {
            value.push(next);
            chars.next();
            continue;
        }
        value.push(c);
    }
    value
}

fn read_unquoted(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut value = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            break;
        }
        value.push(c);
        chars.next();
    }
    value
}

fn mcp_management_command() -> PluginCommand {
    PluginCommand {
        name: MCP_COMMAND_NAME.to_owned(),
        description:
            "Manage MCP server connections (`/mcp reconnect [server]`, `/mcp auth <server>`)"
                .to_owned(),
        default_keybinding: None,
        arguments: vec![
            PluginCommandArg {
                name: "action".to_owned(),
                description: Some("Management action (`reconnect` or `auth`)".to_owned()),
                required: true,
            },
            PluginCommandArg {
                name: "server".to_owned(),
                description: Some("MCP server name".to_owned()),
                required: false,
            },
        ],
    }
}

fn format_service_status_bullet(status: &PluginServiceStatus) -> String {
    match status.state {
        PluginServiceState::Ready => match status.summary.as_deref() {
            Some(summary) => format!("`{}`: ready ({summary})", status.name),
            None => format!("`{}`: ready", status.name),
        },
        PluginServiceState::AuthRequired => match status.error.as_deref() {
            Some(error) => format!("`{}`: auth required ({error})", status.name),
            None => format!("`{}`: auth required", status.name),
        },
        PluginServiceState::Failed => match status.error.as_deref() {
            Some(error) => format!("`{}`: failed ({error})", status.name),
            None => format!("`{}`: failed", status.name),
        },
        PluginServiceState::Degraded => format!("`{}`: degraded", status.name),
    }
}

fn format_single_reconnect_summary(status: &PluginServiceStatus) -> String {
    match status.state {
        PluginServiceState::Ready => match status.summary.as_deref() {
            Some(summary) => format!(
                "Reconnected MCP server `{}`: ready ({summary}).",
                status.name
            ),
            None => format!("Reconnected MCP server `{}`: ready.", status.name),
        },
        PluginServiceState::AuthRequired => match status.error.as_deref() {
            Some(error) => format!(
                "MCP server `{}` requires authentication: {error}",
                status.name
            ),
            None => format!("MCP server `{}` requires authentication.", status.name),
        },
        PluginServiceState::Failed => match status.error.as_deref() {
            Some(error) => format!("Failed to reconnect MCP server `{}`: {error}", status.name),
            None => format!("Failed to reconnect MCP server `{}`.", status.name),
        },
        PluginServiceState::Degraded => {
            format!("Reconnected MCP server `{}`: degraded.", status.name)
        }
    }
}

fn format_tool_count(tool_count: usize) -> String {
    if tool_count == 1 {
        "1 tool".to_owned()
    } else {
        format!("{tool_count} tools")
    }
}

struct ServerInitOutput {
    client: McpClient,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
}

async fn initialize_server(
    name: &str,
    server_config: &McpServerConfig,
    deferred: bool,
    token_store: Option<TokenStore>,
    cancel: &CancellationToken,
) -> Result<ServerInitOutput, ServerFailure> {
    let startup_timeout = server_config.startup_timeout();
    let subagent_only = server_config.subagent_only();
    let deadline = tokio::time::Instant::now() + startup_timeout;

    let client = McpClient::connect_with_token_store(
        name,
        server_config,
        Some(startup_timeout),
        token_store,
        cancel,
    )
    .await
    .map_err(|err| match err {
        McpError::AuthRequired { message, .. } => ServerFailure {
            state: PluginServiceState::AuthRequired,
            message,
        },
        other => ServerFailure {
            state: PluginServiceState::Failed,
            message: other.to_string(),
        },
    })?;

    let tools_timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
    let tools = match client
        .list_tools(deferred, subagent_only, Some(tools_timeout))
        .await
    {
        Ok(tools) => tools,

        Err(err) => {
            let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
            client.shutdown().await;
            return Err(ServerFailure {
                state: PluginServiceState::Failed,
                message: format!("failed to list tools: {err}{stderr_suffix}"),
            });
        }
    };

    let prompts_timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
    let commands = match client.list_prompts(Some(prompts_timeout)).await {
        Ok(commands) => commands,

        Err(err) => {
            let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
            client.shutdown().await;
            return Err(ServerFailure {
                state: PluginServiceState::Failed,
                message: format!("failed to list prompts: {err}{stderr_suffix}"),
            });
        }
    };

    Ok(ServerInitOutput {
        client,
        tools,
        commands,
    })
}

fn build_mcp_tools_prompt_section(tools: &[ToolDefinition]) -> Option<PromptSection> {
    let mut by_server: BTreeMap<&str, Vec<&ToolDefinition>> = BTreeMap::new();
    for tool in tools
        .iter()
        .filter(|tool| tool.deferred && !tool.subagent_only)
    {
        let server = split_tool_name(&tool.name).map_or("mcp", |(s, _)| s);
        by_server.entry(server).or_default().push(tool);
    }

    if by_server.is_empty() {
        return None;
    }

    let mut content = String::from(indoc! {"
        ## MCP Tools (Deferred)

        The following MCP tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them.
    "});

    for (server, server_tools) in by_server {
        _ = writeln!(content, "\n### {server}");
        for tool in server_tools {
            match sanitize_single_line(&tool.description) {
                Some(desc) => _ = writeln!(content, "- `{}`: {desc}", tool.name),
                None => _ = writeln!(content, "- `{}`", tool.name),
            }
        }
    }

    Some(PromptSection {
        name: "mcp_tools".to_owned(),
        content,
    })
}

#[cfg(test)]
mod tests;
