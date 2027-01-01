//! MCP server initialization, reconnection, manifest building, and shutdown lifecycle.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use futures_util::future::join_all;
use indoc::indoc;
use ox_jsonrpc::parse_optional_params;
use ox_protocol::display::sanitize_single_line;
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::commands::mcp_management_command;
use super::{McpBridge, ServerFailure, request_cancelled, warn_host_log};
use crate::auth::token_store::TokenStore;
use crate::config::{McpConfigOverlay, McpServerConfig, redact_serde_string_literals};
use crate::mcp::{McpClient, McpError, format_stderr_suffix};
use crate::protocol::{
    HostLogParams, InitializeParams, PluginCapabilities, PluginCommand, PluginManifest,
    PluginServiceState, PluginServiceStatus, PromptSection, RpcError, ToolDefinition,
    split_tool_name,
};

struct ServerInitOutput {
    client: McpClient,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
}

impl McpBridge {
    /// Shuts down all connected MCP servers cleanly without holding the lock across transport I/O.
    pub(super) async fn shutdown_shared(bridge: &Mutex<Self>) {
        let lifecycle = {
            let guard = bridge.lock().await;
            guard.shutdown_token.cancel();
            Arc::clone(&guard.lifecycle)
        };
        let _lifecycle_guard = lifecycle.lock().await;
        let clients = {
            let mut guard = bridge.lock().await;
            guard.drain_for_shutdown()
        };
        shutdown_clients(clients).await;
    }

    pub(super) async fn acquire_lifecycle_lock<'a>(
        lifecycle: &'a Mutex<()>,
        cancel: Option<&CancellationToken>,
    ) -> Option<MutexGuard<'a, ()>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let guard = match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => return None,
                guard = lifecycle.lock() => guard,
            },
            None => lifecycle.lock().await,
        };
        (!cancel.is_some_and(CancellationToken::is_cancelled)).then_some(guard)
    }

    pub(super) async fn reconnect_server(
        bridge: &Mutex<Self>,
        name: &str,
        expected: Option<&Arc<McpClient>>,
        logs: &mut Vec<HostLogParams>,
        cancel: Option<&CancellationToken>,
    ) -> Result<(PluginServiceStatus, PluginManifest), RpcError> {
        let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
        let Some(_lifecycle_guard) = Self::acquire_lifecycle_lock(&lifecycle, cancel).await else {
            return Err(request_cancelled());
        };
        let (already_initialized, server_known) = {
            let guard = bridge.lock().await;
            if guard.is_shutting_down() {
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
            let manifest = Box::pin(Self::initialize_locked_lifecycle(bridge, logs, cancel)).await;
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(request_cancelled());
            }
            let service = find_service_status(
                &manifest,
                name,
                "server status unavailable after initialization",
            );
            return Ok((service, manifest));
        }

        let (server_config, deferred, old_client, token_store, shutdown_token) = {
            let mut guard = bridge.lock().await;
            if let Some(expected_client) = expected
                && !guard
                    .clients
                    .get(name)
                    .is_some_and(|current| Arc::ptr_eq(current, expected_client))
            {
                let manifest = guard.build_manifest();
                let service = find_service_status(&manifest, name, "server status unavailable");
                return Ok((service, manifest));
            }
            let Some((server_config, deferred, old_client)) =
                guard.detach_server_for_reconnect(name)
            else {
                return Err(RpcError::invalid_params(format!(
                    "unknown MCP server `{name}`"
                )));
            };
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
            if expected.is_some() {
                old_client.shutdown_if_unique().await;
            } else {
                old_client.shutdown_shared().await;
            }
        }

        let linked_cancel = link_cancellation(&shutdown_token, cancel);
        let outcome = Box::pin(initialize_server(
            name,
            &server_config,
            deferred,
            token_store,
            &linked_cancel.token,
        ))
        .await;
        drop(linked_cancel);

        let mut guard = bridge.lock().await;
        if guard.is_shutting_down() {
            drop(guard);
            if let Ok(output) = outcome {
                output.client.shutdown().await;
            }
            return Err(RpcError::invalid_request("bridge is shutting down"));
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            guard.record_cancelled_reconnect(name);
            drop(guard);
            if let Ok(output) = outcome {
                output.client.shutdown().await;
            }
            return Err(request_cancelled());
        }
        let service = guard.apply_restart_outcome(name.to_owned(), outcome, logs);
        let manifest = guard.build_manifest();
        drop(guard);
        Ok((service, manifest))
    }

    fn detach_server_for_reconnect(
        &mut self,
        name: &str,
    ) -> Option<(McpServerConfig, bool, Option<Arc<McpClient>>)> {
        let raw_server_config = self.config.servers.get(name)?;
        let deferred = self.config.should_defer_tools(raw_server_config);
        let server_config = self.config.resolve_server(raw_server_config);
        let old_client = self.clients.remove(name);
        self.failed_servers.remove(name);
        self.tools_by_server.remove(name);
        self.commands_by_server.remove(name);
        self.rebuild_tools();
        self.rebuild_commands();
        Some((server_config, deferred, old_client))
    }

    fn record_cancelled_reconnect(&mut self, name: &str) {
        self.failed_servers.insert(
            name.to_owned(),
            ServerFailure {
                state: PluginServiceState::Failed,
                message: "reconnect cancelled".to_owned(),
            },
        );
        self.rebuild_tools();
        self.rebuild_commands();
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

    /// Initializes the bridge once unless already initialized or shutting down, returning
    /// `-32800` if `cancel` triggers.
    pub(super) async fn ensure_initialized(
        bridge: &Mutex<Self>,
        logs: &mut Vec<HostLogParams>,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), RpcError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(request_cancelled());
        }
        let lifecycle = {
            let guard = bridge.lock().await;
            if guard.initialized || guard.is_shutting_down() {
                return Ok(());
            }
            Arc::clone(&guard.lifecycle)
        };
        let Some(_lifecycle_guard) = Self::acquire_lifecycle_lock(&lifecycle, cancel).await else {
            return Err(request_cancelled());
        };
        let should_init = {
            let guard = bridge.lock().await;
            !guard.initialized && !guard.is_shutting_down()
        };
        if should_init {
            _ = Self::initialize_locked_lifecycle(bridge, logs, None).await;
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            Err(request_cancelled())
        } else {
            Ok(())
        }
    }

    pub(super) async fn initialize_locked_lifecycle(
        bridge: &Mutex<Self>,
        logs: &mut Vec<HostLogParams>,
        cancel: Option<&CancellationToken>,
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

        let linked_cancel = link_cancellation(&shutdown_token, cancel);
        let results: Vec<(String, Result<ServerInitOutput, ServerFailure>)> = join_all(
            server_entries
                .into_iter()
                .map(|(name, server_config, deferred)| {
                    let cancel = linked_cancel.token.clone();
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
        drop(linked_cancel);

        if shutdown_token.is_cancelled() || cancel.is_some_and(CancellationToken::is_cancelled) {
            shutdown_clients(
                results
                    .into_iter()
                    .filter_map(|(_, outcome)| outcome.ok().map(|out| Arc::new(out.client))),
            )
            .await;
            return bridge.lock().await.build_manifest();
        }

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

        let (discard, manifest) = {
            let mut guard = bridge.lock().await;
            if guard.is_shutting_down() || cancel.is_some_and(CancellationToken::is_cancelled) {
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
        if discard {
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
        let parsed: InitializeParams<Option<McpConfigOverlay>> =
            parse_optional_params("initialize", params).map_err(|mut err| {
                err.message = redact_serde_string_literals(&err.message);
                err
            })?;
        let Some(inline) = parsed.config else {
            return Ok(());
        };
        if inline.is_empty() {
            return Ok(());
        }
        self.config
            .apply_overlay(inline)
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))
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
                cancellation: true,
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

fn find_service_status(
    manifest: &PluginManifest,
    name: &str,
    fallback_error: &str,
) -> PluginServiceStatus {
    manifest
        .services
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .unwrap_or_else(|| PluginServiceStatus {
            name: name.to_owned(),
            state: PluginServiceState::Failed,
            summary: None,
            error: Some(fallback_error.to_owned()),
        })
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

    let list_timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
    let discovery = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            client.shutdown().await;
            return Err(ServerFailure {
                state: PluginServiceState::Failed,
                message: McpError::Cancelled.to_string(),
            });
        }
        res = async {
            tokio::join!(
                client.list_tools(deferred, subagent_only, Some(list_timeout)),
                client.list_prompts(Some(list_timeout)),
            )
        } => res,
    };

    let (context, err) = match discovery {
        (Ok(tools), Ok(commands)) => {
            return Ok(ServerInitOutput {
                client,
                tools,
                commands,
            });
        }
        (Err(err), _) => ("failed to list tools", err),
        (Ok(_), Err(err)) => ("failed to list prompts", err),
    };
    let stderr_suffix = format_stderr_suffix(client.stderr_tail().as_deref());
    client.shutdown().await;
    Err(ServerFailure {
        state: PluginServiceState::Failed,
        message: format!("{context}: {err}{stderr_suffix}"),
    })
}

fn format_tool_count(tool_count: usize) -> String {
    if tool_count == 1 {
        "1 tool".to_owned()
    } else {
        format!("{tool_count} tools")
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct LinkedCancel {
    pub(super) token: CancellationToken,
    _forward: Option<AbortOnDrop>,
}

pub(super) fn link_cancellation(
    shutdown_token: &CancellationToken,
    request_cancel: Option<&CancellationToken>,
) -> LinkedCancel {
    let Some(req_cancel) = request_cancel else {
        return LinkedCancel {
            token: shutdown_token.clone(),
            _forward: None,
        };
    };
    let token = shutdown_token.child_token();
    if req_cancel.is_cancelled() {
        token.cancel();
        return LinkedCancel {
            token,
            _forward: None,
        };
    }
    let target = token.clone();
    let req_cancel = req_cancel.clone();
    let handle = tokio::spawn(async move {
        req_cancel.cancelled().await;
        target.cancel();
    });
    LinkedCancel {
        token,
        _forward: Some(AbortOnDrop(handle)),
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
