//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

mod server;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;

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
    CommandInvokeParams, CommandInvokeResult, PluginCommand, PluginManifest, PromptSection,
    RpcError, RpcRequest, RpcResponse, ToolCallParams, ToolCallResult, ToolDefinition,
    split_command_name, split_tool_name,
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
        match self.initialize().await {
            Ok(manifest) => json_response(id, manifest),
            Err(err) => RpcResponse::err(id, RpcError::internal_error(err)),
        }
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
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        RpcResponse::ok(id, json!({ "tools": &self.tools }))
    }

    async fn handle_tool_call(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "tool/call", raw_params, Self::call_tool)
            .await
    }

    async fn handle_command_list(&mut self, id: Value) -> RpcResponse {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        if let Err(err) = self.refresh_commands().await {
            return RpcResponse::err(id, RpcError::internal_error(err));
        }
        RpcResponse::ok(id, json!({ "commands": &self.commands }))
    }

    async fn handle_command_invoke(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "command/invoke", raw_params, Self::invoke_command)
            .await
    }

    async fn handle_prompt_sections(&mut self, id: Value) -> RpcResponse {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        RpcResponse::ok(id, json!({ "sections": &self.prompt_sections }))
    }

    /// Shuts down all connected MCP servers cleanly.
    async fn shutdown(&mut self) {
        self.initialized = false;
        self.tools.clear();
        self.commands.clear();
        self.prompt_sections.clear();
        let clients = std::mem::take(&mut self.clients);
        for (_, client) in clients {
            client.shutdown().await;
        }
    }

    async fn initialize(&mut self) -> Result<PluginManifest, String> {
        self.shutdown().await;
        let mut clients = BTreeMap::new();
        let mut tools = Vec::new();
        let mut commands = Vec::new();

        let init_result: Result<(), String> = async {
            for (name, server_config) in &self.config.servers {
                let client = McpClient::connect(server_config)
                    .await
                    .map_err(|err| format!("failed to connect to MCP server `{name}`: {err}"))?;
                let deferred = self.config.should_defer_tools(server_config);
                let server_tools = match client.list_tools(name, deferred).await {
                    Ok(server_tools) => server_tools,

                    Err(err) => {
                        client.shutdown().await;
                        return Err(format!(
                            "failed to list tools from MCP server `{name}`: {err}"
                        ));
                    }
                };
                let server_commands = match client.list_prompts(name).await {
                    Ok(server_commands) => server_commands,

                    Err(err) => {
                        client.shutdown().await;
                        return Err(format!(
                            "failed to list prompts from MCP server `{name}`: {err}"
                        ));
                    }
                };
                tools.extend(server_tools);
                commands.extend(server_commands);
                clients.insert(name.clone(), client);
            }
            Ok(())
        }
        .await;

        if let Err(err) = init_result {
            for (_, client) in clients {
                client.shutdown().await;
            }
            return Err(err);
        }

        let prompt_sections: Vec<PromptSection> =
            build_mcp_tools_prompt_section(&tools).into_iter().collect();

        self.clients = clients;
        self.tools.clone_from(&tools);
        self.commands.clone_from(&commands);
        self.prompt_sections.clone_from(&prompt_sections);
        self.initialized = true;

        Ok(PluginManifest {
            name: env!("CARGO_PKG_NAME").to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: Some(ox_protocol::plugin::PROTOCOL_VERSION),
            supported_protocol_versions: Vec::new(),
            capabilities: ox_protocol::plugin::PluginCapabilities {
                cancellation: false,
                dynamic_commands: true,
                dynamic_prompt_sections: true,
                background_tasks: false,
            },
            tools,
            commands,
            hooks: Vec::new(),
            prompt_sections,
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
        })
    }

    async fn ensure_initialized(&mut self) -> Result<(), RpcError> {
        if !self.initialized {
            self.initialize().await.map_err(RpcError::internal_error)?;
        }
        Ok(())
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
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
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
            Ok(result) => json_response(id, result),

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

        let Some(client) = self.clients.get(server_name) else {
            return Err(RpcError::invalid_params(format!(
                "unknown MCP server `{server_name}`"
            )));
        };

        client
            .call_tool(tool_name, params.arguments)
            .await
            .map_err(|err| RpcError::internal_error(err.to_string()))
    }

    async fn refresh_commands(&mut self) -> Result<(), String> {
        let mut commands = Vec::new();
        for (name, client) in &self.clients {
            let server_commands = client
                .list_prompts(name)
                .await
                .map_err(|err| format!("failed to list prompts from MCP server `{name}`: {err}"))?;
            commands.extend(server_commands);
        }
        self.commands = commands;
        Ok(())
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

        let Some(client) = self.clients.get(server_name) else {
            return Err(RpcError::invalid_params(format!(
                "unknown MCP server `{server_name}`"
            )));
        };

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

fn json_response(id: Value, value: impl Serialize) -> RpcResponse {
    match serde_json::to_value(value) {
        Ok(val) => RpcResponse::ok(id, val),
        Err(err) => RpcResponse::err(id, RpcError::internal_error(err.to_string())),
    }
}
