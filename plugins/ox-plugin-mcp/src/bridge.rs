//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

mod server;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;

use futures_util::future::join_all;
use indoc::indoc;
use ox_jsonrpc::parse_optional_params;
use ox_protocol::display::sanitize_single_line;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use self::server::serve;
use crate::config::{McpConfig, McpServerConfig};
use crate::mcp::McpClient;
use crate::protocol::{
    CommandInvokeParams, CommandInvokeResult, METHOD_SERVICE_RESTART, PluginCommand,
    PluginManifest, PluginServiceState, PluginServiceStatus, PromptSection, RpcError, RpcRequest,
    RpcResponse, ServiceRestartParams, ServiceRestartResult, ToolCallParams, ToolCallResult,
    ToolDefinition, split_command_name, split_tool_name,
};

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    config: Option<InlineMcpConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct InlineMcpConfig {
    defer_tools: Option<bool>,
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
}

/// Stateful bridge holding connected MCP servers for a plugin session.
struct McpBridge {
    config: McpConfig,
    clients: BTreeMap<String, McpClient>,
    failed_servers: BTreeMap<String, String>,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
    prompt_sections: Vec<PromptSection>,
    initialized: bool,
}

impl McpBridge {
    /// Creates a new bridge for the given MCP configuration.
    fn new(config: McpConfig) -> Self {
        Self {
            config,
            clients: BTreeMap::new(),
            failed_servers: BTreeMap::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            prompt_sections: Vec::new(),
            initialized: false,
        }
    }

    /// Handles a single incoming JSON-RPC request and returns `(response, should_exit)`.
    async fn handle_request(&mut self, req: RpcRequest) -> (Option<RpcResponse>, bool) {
        let Some(id) = req.id else {
            return (None, false);
        };

        match req.method.as_str() {
            "initialize" => (
                Some(
                    self.handle_initialize(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "tools/list" => (Some(self.handle_tools_list(id).await), false),
            "tool/call" => (
                Some(
                    self.handle_tool_call(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "command/list" => (Some(self.handle_command_list(id).await), false),
            "command/invoke" => (
                Some(
                    self.handle_command_invoke(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "prompt/sections" => (Some(self.handle_prompt_sections(id).await), false),
            METHOD_SERVICE_RESTART => (
                Some(
                    self.handle_service_restart(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "shutdown" => {
                self.shutdown().await;
                (Some(RpcResponse::ok(id, json!({}))), true)
            }
            other => (
                Some(RpcResponse::err(id, RpcError::method_not_found(other))),
                false,
            ),
        }
    }

    async fn handle_initialize(&mut self, id: Value, params: Value) -> RpcResponse {
        if let Err(err) = self.merge_initialize_config(params) {
            return RpcResponse::err(id, err);
        }
        let manifest = self.initialize().await;
        RpcResponse::ok_serialize(id, &manifest)
    }

    fn merge_initialize_config(&mut self, params: Value) -> Result<(), RpcError> {
        let parsed: InitializeParams = parse_optional_params("initialize", params)?;
        let Some(inline) = parsed.config else {
            return Ok(());
        };
        if inline.defer_tools.is_none() && inline.servers.is_empty() {
            return Ok(());
        }

        let candidate = McpConfig {
            defer_tools: inline.defer_tools.unwrap_or(self.config.defer_tools),
            servers: inline.servers,
        };
        candidate
            .validate()
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))?;

        if let Some(defer_tools) = inline.defer_tools {
            self.config.defer_tools = defer_tools;
        }
        self.config.servers.extend(candidate.servers);
        Ok(())
    }

    async fn handle_tools_list(&mut self, id: Value) -> RpcResponse {
        self.ensure_initialized().await;
        RpcResponse::ok(id, json!({ "tools": &self.tools }))
    }

    async fn handle_tool_call(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "tool/call", raw_params, Self::call_tool)
            .await
    }

    async fn handle_command_list(&mut self, id: Value) -> RpcResponse {
        self.ensure_initialized().await;
        self.refresh_commands().await;
        RpcResponse::ok(id, json!({ "commands": &self.commands }))
    }

    async fn handle_command_invoke(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "command/invoke", raw_params, Self::invoke_command)
            .await
    }

    async fn handle_prompt_sections(&mut self, id: Value) -> RpcResponse {
        self.ensure_initialized().await;
        RpcResponse::ok(id, json!({ "sections": &self.prompt_sections }))
    }

    async fn handle_service_restart(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.ensure_initialized().await;
        let params: ServiceRestartParams = match serde_json::from_value(raw_params) {
            Ok(parsed) => parsed,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!(
                        "invalid {METHOD_SERVICE_RESTART} params: {err}"
                    )),
                );
            }
        };

        let Some(server_config) = self.config.servers.get(&params.name).cloned() else {
            return RpcResponse::err(
                id,
                RpcError::invalid_params(format!("unknown MCP server `{}`", params.name)),
            );
        };
        let deferred = self.config.should_defer_tools(&server_config);

        if let Some(old_client) = self.clients.remove(&params.name) {
            old_client.shutdown().await;
        }
        self.failed_servers.remove(&params.name);
        self.tools
            .retain(|tool| split_tool_name(&tool.name).is_none_or(|(s, _)| s != params.name));
        self.commands
            .retain(|cmd| split_command_name(&cmd.name).is_none_or(|(s, _)| s != params.name));

        let service = match initialize_server(&params.name, &server_config, deferred).await {
            Ok(output) => {
                let summary = format_tool_count(output.tools.len());
                self.tools.extend(output.tools);
                self.commands.extend(output.commands);
                self.clients.insert(params.name.clone(), output.client);
                PluginServiceStatus {
                    name: params.name,
                    state: PluginServiceState::Ready,
                    summary: Some(summary),
                    error: None,
                }
            }

            Err(err) => {
                tracing::warn!(
                    server = %params.name,
                    error = %err,
                    "MCP server failed to restart"
                );
                self.failed_servers.insert(params.name.clone(), err.clone());
                PluginServiceStatus {
                    name: params.name,
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some(err),
                }
            }
        };

        self.prompt_sections = build_mcp_tools_prompt_section(&self.tools)
            .into_iter()
            .collect();

        let result = ServiceRestartResult {
            service,
            manifest: Some(self.build_manifest()),
        };
        RpcResponse::ok_serialize(id, &result)
    }

    /// Shuts down all connected MCP servers cleanly.
    async fn shutdown(&mut self) {
        self.initialized = false;
        self.failed_servers.clear();
        self.tools.clear();
        self.commands.clear();
        self.prompt_sections.clear();
        let clients = std::mem::take(&mut self.clients);
        for (_, client) in clients {
            client.shutdown().await;
        }
    }

    async fn initialize(&mut self) -> PluginManifest {
        self.shutdown().await;

        let server_entries: Vec<(String, McpServerConfig, bool)> = self
            .config
            .servers
            .iter()
            .map(|(name, server_config)| {
                let deferred = self.config.should_defer_tools(server_config);
                (name.clone(), server_config.clone(), deferred)
            })
            .collect();

        let results: Vec<(String, Result<ServerInitOutput, String>)> =
            join_all(server_entries.into_iter().map(
                |(name, server_config, deferred)| async move {
                    let outcome = initialize_server(&name, &server_config, deferred).await;
                    (name, outcome)
                },
            ))
            .await;

        let mut clients = BTreeMap::new();
        let mut failed_servers = BTreeMap::new();
        let mut tools = Vec::new();
        let mut commands = Vec::new();

        for (name, outcome) in results {
            match outcome {
                Ok(output) => {
                    tools.extend(output.tools);
                    commands.extend(output.commands);
                    clients.insert(name, output.client);
                }

                Err(err) => {
                    tracing::warn!(
                        server = %name,
                        error = %err,
                        "MCP server failed to initialize, continuing without it"
                    );
                    failed_servers.insert(name, err);
                }
            }
        }

        let prompt_sections: Vec<PromptSection> =
            build_mcp_tools_prompt_section(&tools).into_iter().collect();

        self.clients = clients;
        self.failed_servers = failed_servers;
        self.tools = tools;
        self.commands = commands;
        self.prompt_sections = prompt_sections;
        self.initialized = true;

        self.build_manifest()
    }

    fn build_manifest(&self) -> PluginManifest {
        let mut services = Vec::with_capacity(self.config.servers.len());
        for name in self.config.servers.keys() {
            if self.clients.contains_key(name) {
                let tool_count = self
                    .tools
                    .iter()
                    .filter(|tool| {
                        split_tool_name(&tool.name).is_some_and(|(server, _)| server == name)
                    })
                    .count();
                services.push(PluginServiceStatus {
                    name: name.clone(),
                    state: PluginServiceState::Ready,
                    summary: Some(format_tool_count(tool_count)),
                    error: None,
                });
            } else if let Some(err) = self.failed_servers.get(name) {
                services.push(PluginServiceStatus {
                    name: name.clone(),
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some(err.clone()),
                });
            }
        }

        PluginManifest {
            capabilities: ox_protocol::plugin::PluginCapabilities {
                dynamic_commands: true,
                dynamic_prompt_sections: true,
                service_restart: true,
                ..ox_protocol::plugin::PluginCapabilities::default()
            },
            tools: self.tools.clone(),
            commands: self.commands.clone(),
            prompt_sections: self.prompt_sections.clone(),
            services,
            ..PluginManifest::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
        }
    }

    async fn ensure_initialized(&mut self) {
        if !self.initialized {
            _ = self.initialize().await;
        }
    }

    async fn dispatch_initialized<'a, P, R, F, Fut>(
        &'a mut self,
        id: Value,
        method: &str,
        raw_params: Value,
        handler: F,
    ) -> RpcResponse
    where
        P: DeserializeOwned,
        R: Serialize,
        F: FnOnce(&'a Self, P) -> Fut,
        Fut: Future<Output = Result<R, RpcError>> + 'a,
    {
        self.ensure_initialized().await;
        let params: P = match serde_json::from_value(raw_params) {
            Ok(parsed) => parsed,

            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!("invalid {method} params: {err}")),
                );
            }
        };
        match handler(self, params).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),

            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn call_tool(&self, params: ToolCallParams) -> Result<ToolCallResult, RpcError> {
        let Some((server_name, tool_name)) = split_tool_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "tool name `{}` must be qualified as `<server>__<tool>`",
                params.name
            )));
        };

        let client = self.resolve_client(server_name)?;

        client
            .call_tool(tool_name, params.arguments)
            .await
            .map_err(|err| RpcError::internal_error(err.to_string()))
    }

    async fn refresh_commands(&mut self) {
        let results: Vec<(&String, Result<Vec<PluginCommand>, crate::mcp::McpError>)> =
            join_all(self.clients.iter().map(|(name, client)| async move {
                let outcome = client.list_prompts(name).await;
                (name, outcome)
            }))
            .await;

        let mut commands = Vec::new();
        for (name, outcome) in results {
            match outcome {
                Ok(server_commands) => commands.extend(server_commands),

                Err(err) => {
                    tracing::warn!(
                        server = %name,
                        error = %err,
                        "failed to refresh prompts from MCP server"
                    );
                }
            }
        }
        self.commands = commands;
    }

    async fn invoke_command(
        &self,
        params: CommandInvokeParams,
    ) -> Result<CommandInvokeResult, RpcError> {
        let Some((server_name, prompt_name)) = split_command_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "command name `{}` must be qualified as `<server>:<prompt>`",
                params.name
            )));
        };

        let client = self.resolve_client(server_name)?;

        if let Some(cmd) = self.commands.iter().find(|c| c.name == params.name) {
            let missing: Vec<&str> = cmd
                .arguments
                .iter()
                .filter(|arg| {
                    arg.required
                        && params
                            .arguments
                            .get(&arg.name)
                            .is_none_or(|v| v.trim().is_empty())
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

        client
            .get_prompt(prompt_name, &params.arguments)
            .await
            .map_err(|err| RpcError::internal_error(err.to_string()))
    }

    fn resolve_client(&self, server_name: &str) -> Result<&McpClient, RpcError> {
        if let Some(client) = self.clients.get(server_name) {
            return Ok(client);
        }
        if let Some(reason) = self.failed_servers.get(server_name) {
            return Err(RpcError::internal_error(format!(
                "MCP server `{server_name}` is unavailable: {reason}"
            )));
        }
        Err(RpcError::invalid_params(format!(
            "unknown MCP server `{server_name}`"
        )))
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
) -> Result<ServerInitOutput, String> {
    let startup_timeout = server_config.startup_timeout();
    let timeout_ms = u64::try_from(startup_timeout.as_millis()).unwrap_or(u64::MAX);

    tokio::time::timeout(startup_timeout, async {
        let client = McpClient::connect(server_config)
            .await
            .map_err(|err| err.to_string())?;

        let tools = match client.list_tools(name, deferred).await {
            Ok(tools) => tools,

            Err(err) => {
                client.shutdown().await;
                return Err(format!("failed to list tools: {err}"));
            }
        };

        let commands = match client.list_prompts(name).await {
            Ok(commands) => commands,

            Err(err) => {
                client.shutdown().await;
                return Err(format!("failed to list prompts: {err}"));
            }
        };

        Ok(ServerInitOutput {
            client,
            tools,
            commands,
        })
    })
    .await
    .unwrap_or_else(|_| Err(format!("startup timed out after {timeout_ms}ms")))
}

fn build_mcp_tools_prompt_section(tools: &[ToolDefinition]) -> Option<PromptSection> {
    let mut by_server: BTreeMap<&str, Vec<&ToolDefinition>> = BTreeMap::new();
    for tool in tools.iter().filter(|tool| tool.deferred) {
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
