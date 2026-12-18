//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

mod server;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::iter::Peekable;
use std::str::Chars;
use std::sync::Arc;

use futures_util::future::join_all;
use indoc::indoc;
use ox_jsonrpc::parse_optional_params;
use ox_protocol::display::sanitize_single_line;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

pub use self::server::serve;
use crate::config::{McpConfig, McpServerConfig};
use crate::mcp::{McpClient, format_stderr_suffix};
use crate::protocol::{
    CommandInvokeParams, HostLogLevel, HostLogParams, METHOD_SERVICE_RESTART, PluginCapabilities,
    PluginCommand, PluginCommandArg, PluginCommandOutput, PluginManifest, PluginServiceState,
    PluginServiceStatus, PromptSection, RpcError, RpcRequest, RpcResponse, ServiceRestartParams,
    ServiceRestartResult, ToolCallParams, ToolDefinition, split_command_name, split_tool_name,
};

const LOG_TARGET: &str = "ox_plugin_mcp";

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

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    config: Option<InlineMcpConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct InlineMcpConfig {
    defer_tools: Option<bool>,
    timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
}

/// Stateful bridge holding connected MCP servers for a plugin session.
struct McpBridge {
    lifecycle: Arc<Mutex<()>>,
    config: McpConfig,
    clients: BTreeMap<String, Arc<McpClient>>,
    failed_servers: BTreeMap<String, String>,
    tools_by_server: BTreeMap<String, Vec<ToolDefinition>>,
    commands_by_server: BTreeMap<String, Vec<PluginCommand>>,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
    prompt_sections: Vec<PromptSection>,
    initialized: bool,
    shutting_down: bool,
}

impl McpBridge {
    fn new(config: McpConfig) -> Self {
        Self {
            lifecycle: Arc::new(Mutex::new(())),
            config,
            clients: BTreeMap::new(),
            failed_servers: BTreeMap::new(),
            tools_by_server: BTreeMap::new(),
            commands_by_server: BTreeMap::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            prompt_sections: Vec::new(),
            initialized: false,
            shutting_down: false,
        }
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
        bridge.lock().await.shutting_down = true;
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
        for client in clients {
            client.shutdown_shared().await;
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
        let params: ToolCallParams = match serde_json::from_value(raw_params) {
            Ok(parsed) => parsed,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!("invalid tool/call params: {err}")),
                );
            }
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
        let client = {
            let guard = bridge.lock().await;
            match guard.resolve_client(server_name) {
                Ok(client) => client,
                Err(err) => return RpcResponse::err(id, err),
            }
        };

        match client.call_tool(tool_name, params.arguments).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),
            Err(err) => {
                if client.is_closed() {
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
            let outcome = client.list_prompts(&name, None).await;
            (name, client, outcome)
        }))
        .await;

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
        let params: CommandInvokeParams = match serde_json::from_value(raw_params) {
            Ok(parsed) => parsed,
            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!("invalid command/invoke params: {err}")),
                );
            }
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
        let Some((server_name, prompt_name)) = split_command_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "command name `{}` must be qualified as `<server>:<prompt>`",
                params.name
            )));
        };

        Self::ensure_initialized(bridge, logs).await;
        let (client, declared_command) = {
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

        client.get_prompt(prompt_name, &arguments).await.map_err(|err| {
            if client.is_closed() {
                let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
                logs.push(warn_host_log(format!(
                    "MCP server `{server_name}` exited unexpectedly during command/invoke: {err}{stderr_suffix}"
                )));
            }
            RpcError::internal_error(err.to_string())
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

        let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
        let _lifecycle_guard = lifecycle.lock().await;
        let (already_initialized, server_known) = {
            let guard = bridge.lock().await;
            if guard.shutting_down {
                return RpcResponse::err(id, RpcError::invalid_request("bridge is shutting down"));
            }
            (
                guard.initialized,
                guard.config.servers.contains_key(&params.name),
            )
        };
        if !server_known {
            return RpcResponse::err(
                id,
                RpcError::invalid_params(format!("unknown MCP server `{}`", params.name)),
            );
        }
        if !already_initialized {
            let manifest = Self::initialize_locked_lifecycle(bridge, logs).await;
            let service = manifest
                .services
                .iter()
                .find(|s| s.name == params.name)
                .cloned()
                .unwrap_or_else(|| PluginServiceStatus {
                    name: params.name,
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some("server status unavailable after initialization".to_owned()),
                });
            let result = ServiceRestartResult {
                service,
                manifest: Some(manifest),
            };
            return RpcResponse::ok_serialize(id, &result);
        }
        let (server_config, deferred, old_client) = {
            let mut guard = bridge.lock().await;
            let Some(raw_server_config) = guard.config.servers.get(&params.name) else {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!("unknown MCP server `{}`", params.name)),
                );
            };
            let deferred = guard.config.should_defer_tools(raw_server_config);
            let server_config = guard.config.resolve_server(raw_server_config);
            let old_client = guard.clients.remove(&params.name);
            guard.failed_servers.remove(&params.name);
            guard.tools_by_server.remove(&params.name);
            guard.commands_by_server.remove(&params.name);
            guard.rebuild_tools();
            guard.rebuild_commands();
            (server_config, deferred, old_client)
        };

        if let Some(old_client) = old_client {
            old_client.shutdown_shared().await;
        }

        let outcome = initialize_server(&params.name, &server_config, deferred).await;

        let mut guard = bridge.lock().await;
        if guard.shutting_down {
            drop(guard);
            if let Ok(output) = outcome {
                output.client.shutdown().await;
            }
            return RpcResponse::err(id, RpcError::invalid_request("bridge is shutting down"));
        }
        let service = guard.apply_restart_outcome(params.name, outcome, logs);
        let result = ServiceRestartResult {
            service,
            manifest: Some(guard.build_manifest()),
        };
        RpcResponse::ok_serialize(id, &result)
    }

    fn apply_restart_outcome(
        &mut self,
        name: String,
        outcome: Result<ServerInitOutput, String>,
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

            Err(err) => {
                tracing::debug!(
                    server = %name,
                    error = %err,
                    "MCP server failed to restart"
                );
                logs.push(warn_host_log(format!(
                    "MCP server `{name}` failed to restart: {err}"
                )));
                self.failed_servers.insert(name.clone(), err.clone());
                PluginServiceStatus {
                    name,
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: Some(err),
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
        let (old_clients, server_entries) = {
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
            (old_clients, server_entries)
        };

        for client in old_clients {
            client.shutdown_shared().await;
        }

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
        let mut tools_by_server = BTreeMap::new();
        let mut commands_by_server = BTreeMap::new();

        for (name, outcome) in results {
            match outcome {
                Ok(output) => {
                    tools_by_server.insert(name.clone(), output.tools);
                    commands_by_server.insert(name.clone(), output.commands);
                    clients.insert(name, Arc::new(output.client));
                }

                Err(err) => {
                    tracing::debug!(
                        server = %name,
                        error = %err,
                        "MCP server failed to initialize, continuing without it"
                    );
                    logs.push(warn_host_log(format!(
                        "MCP server `{name}` failed to initialize: {err}"
                    )));
                    failed_servers.insert(name, err);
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
            for client in clients.into_values() {
                client.shutdown_shared().await;
            }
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
        let parsed: InitializeParams = parse_optional_params("initialize", params)?;
        let Some(inline) = parsed.config else {
            return Ok(());
        };
        if inline.defer_tools.is_none()
            && inline.timeout_ms.is_none()
            && inline.startup_timeout_ms.is_none()
            && inline.servers.is_empty()
        {
            return Ok(());
        }

        let candidate = McpConfig {
            defer_tools: inline.defer_tools.unwrap_or(self.config.defer_tools),
            timeout_ms: inline.timeout_ms.or(self.config.timeout_ms),
            startup_timeout_ms: inline.startup_timeout_ms.or(self.config.startup_timeout_ms),
            servers: inline.servers,
        };
        candidate
            .validate()
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))?;

        self.config.defer_tools = candidate.defer_tools;
        self.config.timeout_ms = candidate.timeout_ms;
        self.config.startup_timeout_ms = candidate.startup_timeout_ms;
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
        self.commands = self
            .commands_by_server
            .values()
            .flat_map(|server_commands| server_commands.iter().cloned())
            .collect();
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
    let deadline = tokio::time::Instant::now() + startup_timeout;

    tokio::time::timeout(startup_timeout, async {
        let client = McpClient::connect(name, server_config)
            .await
            .map_err(|err| err.to_string())?;

        let tools_timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        let tools = match client.list_tools(name, deferred, Some(tools_timeout)).await {
            Ok(tools) => tools,

            Err(err) => {
                client.shutdown().await;
                return Err(format!("failed to list tools: {err}"));
            }
        };

        let prompts_timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        let commands = match client.list_prompts(name, Some(prompts_timeout)).await {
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
