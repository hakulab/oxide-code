//! Slash command dispatch, `/mcp` management commands, argument parsing, and status formatting.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::iter::Peekable;
use std::str::Chars;
use std::sync::Arc;

use futures_util::future::join_all;
use ox_jsonrpc::parse_params;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::auth::{resolve_oauth_http_server, run_oauth_for_http_server};
use super::lifecycle::link_cancellation;
use super::{McpBridge, request_cancelled, warn_host_log};
use crate::auth::oauth::OAuthError;
use crate::mcp::{McpClient, McpError, format_stderr_suffix, is_transient_mcp_error};
use crate::protocol::{
    CommandInvokeParams, HostLogParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode, PluginServiceState, PluginServiceStatus, RpcError, RpcResponse,
    split_command_name,
};

const MCP_COMMAND_NAME: &str = "mcp";

impl McpBridge {
    pub(super) async fn handle_command_list(
        bridge: &Mutex<Self>,
        id: Value,
        logs: &mut Vec<HostLogParams>,
        cancel: &CancellationToken,
    ) -> RpcResponse {
        if let Err(err) = Self::ensure_initialized(bridge, logs, Some(cancel)).await {
            return RpcResponse::err(id, err);
        }
        let snapshot: Vec<(String, Arc<McpClient>)> = {
            let guard = bridge.lock().await;
            guard
                .clients
                .iter()
                .map(|(name, client)| (name.clone(), Arc::clone(client)))
                .collect()
        };

        let results = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return RpcResponse::err(id, request_cancelled());
            }
            results = join_all(snapshot.into_iter().map(|(name, client)| async move {
                let outcome = client.list_prompts(None).await;
                (name, client, outcome)
            })) => results,
        };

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
                Self::reconnect_server(bridge, &name, Some(&client), logs, Some(cancel)).await
            {
                if cancel.is_cancelled() {
                    return RpcResponse::err(id, request_cancelled());
                }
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

    pub(super) async fn handle_command_invoke(
        bridge: &Mutex<Self>,
        id: Value,
        raw_params: Value,
        logs: &mut Vec<HostLogParams>,
        cancel: &CancellationToken,
    ) -> RpcResponse {
        let params: CommandInvokeParams = match parse_params("command/invoke", raw_params) {
            Ok(parsed) => parsed,
            Err(err) => return RpcResponse::err(id, err),
        };

        match Self::invoke_command(bridge, params, logs, cancel).await {
            Ok(result) => RpcResponse::ok_serialize(id, &result),
            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn invoke_command(
        bridge: &Mutex<Self>,
        params: CommandInvokeParams,
        logs: &mut Vec<HostLogParams>,
        cancel: &CancellationToken,
    ) -> Result<PluginCommandOutput, RpcError> {
        if params.name == MCP_COMMAND_NAME {
            return Self::handle_mcp_command(bridge, &params.args, logs, cancel).await;
        }

        let Some((server_name, prompt_name)) = split_command_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "command name `{}` must be qualified as `<server>:<prompt>`",
                params.name
            )));
        };

        Self::ensure_initialized(bridge, logs, Some(cancel)).await?;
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
            _ = Self::reconnect_server(bridge, server_name, Some(&client), logs, Some(cancel))
                .await?;
            let guard = bridge.lock().await;
            client = guard.resolve_client(server_name)?;
        }

        match client.get_prompt(prompt_name, &arguments, cancel).await {
            Ok(output) => Ok(output),
            Err(err) if matches!(err, McpError::Cancelled) || cancel.is_cancelled() => {
                Err(request_cancelled())
            }
            Err(err)
                if client.is_http() && (client.is_closed() || is_transient_mcp_error(&err)) =>
            {
                logs.push(warn_host_log(format!(
                    "MCP HTTP server `{server_name}` failed transiently during command/invoke, reconnecting and retrying once: {err}"
                )));
                match Self::reconnect_server(bridge, server_name, Some(&client), logs, Some(cancel))
                    .await
                {
                    Ok((status, _)) if status.state == PluginServiceState::Ready => {
                        let fresh_client = {
                            let guard = bridge.lock().await;
                            guard.resolve_client(server_name)?
                        };
                        match fresh_client
                            .get_prompt(prompt_name, &arguments, cancel)
                            .await
                        {
                            Ok(output) => Ok(output),
                            Err(retry_err)
                                if matches!(retry_err, McpError::Cancelled)
                                    || cancel.is_cancelled() =>
                            {
                                Err(request_cancelled())
                            }
                            Err(retry_err) => Err(RpcError::internal_error(retry_err.to_string())),
                        }
                    }
                    Ok((status, _)) => Err(RpcError::internal_error(
                        status.error.unwrap_or_else(|| err.to_string()),
                    )),
                    Err(reconnect_err) if cancel.is_cancelled() => Err(reconnect_err),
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
        cancel: &CancellationToken,
    ) -> Result<PluginCommandOutput, RpcError> {
        let tokens: Vec<&str> = raw_args.split_whitespace().collect();
        match tokens.as_slice() {
            ["reconnect"] => {
                let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
                let Some(_lifecycle_guard) =
                    Self::acquire_lifecycle_lock(&lifecycle, Some(cancel)).await
                else {
                    return Err(request_cancelled());
                };
                {
                    let guard = bridge.lock().await;
                    if guard.is_shutting_down() {
                        return Err(RpcError::invalid_request("bridge is shutting down"));
                    }
                    if guard.config.servers.is_empty() {
                        return Ok(PluginCommandOutput {
                            content: "No MCP servers are configured.".to_owned(),
                            description: Some("Reconnect MCP servers".to_owned()),
                            mode: PluginCommandOutputMode::Markdown,
                            view: None,
                            manifest: None,
                            context_tags: Vec::new(),
                        });
                    }
                }

                let manifest = Box::pin(Self::initialize_locked_lifecycle(
                    bridge,
                    logs,
                    Some(cancel),
                ))
                .await;
                if cancel.is_cancelled() {
                    return Err(request_cancelled());
                }
                if bridge.lock().await.is_shutting_down() {
                    return Err(RpcError::invalid_request("bridge is shutting down"));
                }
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
                    context_tags: Vec::new(),
                })
            }

            ["reconnect", server] => {
                let unknown_err = {
                    let guard = bridge.lock().await;
                    (!guard.config.servers.contains_key(*server))
                        .then(|| guard.config.unknown_server_message(server))
                };
                if let Some(message) = unknown_err {
                    return Err(RpcError::invalid_params(message));
                }

                let (status, manifest) =
                    Self::reconnect_server(bridge, server, None, logs, Some(cancel)).await?;
                let content = format_single_reconnect_summary(&status);
                Ok(PluginCommandOutput {
                    content,
                    description: Some(format!("Reconnect MCP server `{server}`")),
                    mode: PluginCommandOutputMode::Markdown,
                    view: None,
                    manifest: Some(manifest),
                    context_tags: Vec::new(),
                })
            }

            ["auth", server] => Self::handle_mcp_auth_command(bridge, server, logs, cancel).await,

            _ => Err(RpcError::invalid_params(
                "usage: /mcp reconnect [server] | /mcp auth <server>",
            )),
        }
    }

    async fn handle_mcp_auth_command(
        bridge: &Mutex<Self>,
        server: &str,
        logs: &mut Vec<HostLogParams>,
        cancel: &CancellationToken,
    ) -> Result<PluginCommandOutput, RpcError> {
        if cancel.is_cancelled() {
            return Err(request_cancelled());
        }
        let (http_config, token_store, oauth_url_hook, shutdown_token) = {
            let guard = bridge.lock().await;
            if guard.is_shutting_down() {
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

        let linked_cancel = link_cancellation(&shutdown_token, Some(cancel));
        let auth_result = run_oauth_for_http_server(
            &http_config,
            token_store,
            oauth_url_hook,
            &linked_cancel.token,
        )
        .await;
        drop(linked_cancel);
        auth_result.map_err(|err| match err {
            OAuthError::Cancelled if cancel.is_cancelled() => request_cancelled(),
            OAuthError::Cancelled if shutdown_token.is_cancelled() => {
                RpcError::invalid_request("bridge is shutting down")
            }
            OAuthError::Cancelled => request_cancelled(),
            other => RpcError::internal_error(other.to_string()),
        })?;

        let (status, manifest) =
            Self::reconnect_server(bridge, server, None, logs, Some(cancel)).await?;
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
            context_tags: Vec::new(),
        })
    }
}

enum CommandArgToken {
    Named(String, String),
    Positional(String),
}

pub(super) fn parse_command_args(
    raw_args: &str,
    declared: &[PluginCommandArg],
) -> BTreeMap<String, String> {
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

pub(super) fn mcp_management_command() -> PluginCommand {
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
        inline_trigger: None,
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
        PluginServiceState::Unknown => format!("`{}`: unknown", status.name),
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
        PluginServiceState::Unknown => {
            format!("Reconnected MCP server `{}`: unknown.", status.name)
        }
    }
}
