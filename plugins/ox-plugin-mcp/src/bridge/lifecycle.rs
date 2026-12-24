//! MCP server initialization, reconnection, manifest building, and shutdown lifecycle.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use futures_util::future::join_all;
use indoc::indoc;
use ox_jsonrpc::parse_optional_params;
use ox_protocol::display::sanitize_single_line;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::commands::mcp_management_command;
use super::{McpBridge, ServerFailure, warn_host_log};
use crate::auth::token_store::TokenStore;
use crate::config::{McpConfig, McpServerConfig, redact_serde_string_literals};
use crate::mcp::{McpClient, McpError, format_stderr_suffix};
use crate::protocol::{
    HostLogParams, InitializeParams, PluginCapabilities, PluginCommand, PluginManifest,
    PluginServiceState, PluginServiceStatus, PromptSection, RpcError, ToolDefinition,
    split_tool_name,
};

#[derive(Debug, Default, Deserialize)]
struct InlineMcpConfig {
    defer_tools: Option<bool>,
    timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    max_list_pages: Option<usize>,
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
}

struct ServerInitOutput {
    client: McpClient,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
}

impl McpBridge {
    /// Marks the bridge as shutting down so no concurrent request can lazily re-initialize it.
    pub(super) async fn begin_shutdown(bridge: &Mutex<Self>) {
        let mut guard = bridge.lock().await;
        guard.shutting_down = true;
        guard.shutdown_token.cancel();
    }

    /// Shuts down all connected MCP servers cleanly without holding the lock across transport I/O.
    pub(super) async fn shutdown_shared(bridge: &Mutex<Self>) {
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

    pub(super) async fn reconnect_server(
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

    pub(super) async fn ensure_initialized(bridge: &Mutex<Self>, logs: &mut Vec<HostLogParams>) {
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

    pub(super) async fn initialize_locked_lifecycle(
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

    pub(super) fn merge_initialize_config(&mut self, params: Value) -> Result<(), RpcError> {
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

    pub(super) fn rebuild_commands(&mut self) {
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
}

async fn shutdown_clients(clients: impl IntoIterator<Item = Arc<McpClient>>) {
    join_all(clients.into_iter().map(McpClient::shutdown_shared)).await;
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

fn format_tool_count(tool_count: usize) -> String {
    if tool_count == 1 {
        "1 tool".to_owned()
    } else {
        format!("{tool_count} tools")
    }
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
