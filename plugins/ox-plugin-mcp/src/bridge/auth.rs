//! Standalone and in-session OAuth 2.1 authentication runners for HTTP MCP servers.

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use tokio_util::sync::CancellationToken;

use crate::auth::oauth::{OAuthError, run_interactive_auth, run_interactive_auth_with_options};
use crate::auth::token_store::{TokenStore, default_token_store};
use crate::config::{HttpServerConfig, McpConfig, McpServerConfig};
use crate::mcp::build_http_client;

pub(super) type OAuthUrlHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Runs standalone interactive OAuth 2.1 authentication for `server` from `config` and persists
/// the resulting token in the XDG state token store.
pub async fn authenticate_server_cli(config: &McpConfig, server: &str) -> anyhow::Result<String> {
    authenticate_server_cli_impl(config, server, None, None).await
}

pub(super) async fn authenticate_server_cli_impl(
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
        .map_err(|err| anyhow!("{err}"))?;
    Ok(format!("Authenticated MCP server `{server}`."))
}

pub(super) fn resolve_oauth_http_server(
    config: &McpConfig,
    server: &str,
) -> Result<HttpServerConfig, String> {
    let Some(raw) = config.servers.get(server) else {
        return Err(config.unknown_server_message(server));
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

pub(super) async fn run_oauth_for_http_server(
    http: &HttpServerConfig,
    token_store: Option<TokenStore>,
    oauth_url_hook: Option<OAuthUrlHook>,
    cancel: &CancellationToken,
) -> Result<(), OAuthError> {
    let oauth_config = http
        .oauth
        .as_ref()
        .expect("validated oauth config is present");
    let http_client = build_http_client(http)
        .await
        .map_err(|err| OAuthError::Http(err.to_string()))?;
    let store = match token_store {
        Some(store) => store,
        None => default_token_store()?,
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
        .await?;
    } else {
        _ = run_interactive_auth(&http.url, oauth_config, &http_client, &store, cancel).await?;
    }
    Ok(())
}
