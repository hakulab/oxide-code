//! Streamable HTTP MCP transport setup, headers, TLS/proxy config, and auth helpers.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use rmcp::ServiceExt as _;
use rmcp::service::ClientInitializeError;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::reconnect::{
    ReconnectPolicy, RetryFailure, classify_mcp_error, http_diagnostic_hint, retry_with_backoff,
};
use super::{McpClient, McpError, OxMcpClientHandler, auth_required_message, with_timeout};
use crate::auth::oauth::OAuthTokenProvider;
use crate::auth::token_store::TokenStore;
use crate::auth::{AuthCommandCache, AuthenticatingHttpClient, BearerAuthProvider};
use crate::config::HttpServerConfig;

impl McpClient {
    pub(super) async fn connect_http_with_policy(
        server_name: &str,
        config: &HttpServerConfig,
        startup_timeout: Option<Duration>,
        policy: ReconnectPolicy,
        token_store: Option<TokenStore>,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }

        let startup_timeout = startup_timeout.unwrap_or_else(|| config.startup_timeout());
        let deadline = Instant::now() + startup_timeout;
        let custom_headers = resolve_http_headers(config).await?;
        let http_client = build_http_client(config).await?;
        let auth_timeout = deadline.saturating_duration_since(Instant::now());
        let auth_provider = build_http_auth_provider(
            server_name,
            config,
            &custom_headers,
            &http_client,
            auth_timeout,
            token_store,
            cancel,
        )
        .await?;
        let is_oauth = matches!(auth_provider, Some(BearerAuthProvider::OAuth(_)));
        let auth_client = AuthenticatingHttpClient::new(
            http_client,
            auth_provider,
            cancel.clone(),
            server_name.to_owned(),
        );
        let has_extra_ca_certs = !config.extra_ca_certs.is_empty();
        let sse_retry_policy = policy.sse_retry_policy();

        let service = match retry_with_backoff(
            policy,
            Some(deadline),
            cancel,
            |_attempt| {
                let url = config.url.clone();
                let headers = custom_headers.clone();
                let client = auth_client.clone();
                let retry_policy = Arc::clone(&sse_retry_policy);
                async move {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(McpError::Timeout {
                            method: "initialize".to_owned(),
                            timeout_ms: u64::try_from(startup_timeout.as_millis())
                                .unwrap_or(u64::MAX),
                            stderr_tail: None,
                        });
                    }
                    let mut transport_config =
                        StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers);
                    transport_config.retry_config = retry_policy;
                    let transport =
                        StreamableHttpClientTransport::with_client(client, transport_config);

                    with_timeout(remaining, "initialize", OxMcpClientHandler.serve(transport))
                        .await?
                        .map_err(|err| {
                            if is_oauth && is_initialize_auth_required(&err) {
                                McpError::AuthRequired {
                                    server: server_name.to_owned(),
                                    message: auth_required_message(server_name),
                                }
                            } else {
                                McpError::Initialize {
                                    source: Box::new(err),
                                    stderr_tail: None,
                                    hint: None,
                                }
                            }
                        })
                }
            },
            classify_mcp_error,
        )
        .await
        {
            Ok(service) => service,
            Err(RetryFailure::Cancelled) => return Err(McpError::Cancelled),
            Err(RetryFailure::Exhausted(mut error)) => {
                let hint = http_diagnostic_hint(&error, server_name, has_extra_ca_certs);
                if let McpError::Initialize { hint: slot, .. } = &mut error {
                    *slot = hint;
                }
                return Err(error);
            }
        };

        Ok(Self {
            service,
            server_name: server_name.to_owned(),
            timeout: config.timeout(),
            max_list_pages: config.max_list_pages(),
            is_http: true,
            has_extra_ca_certs,
            stderr_tail: None,
            _stderr_task: None,
        })
    }
}

pub(super) async fn resolve_http_headers(
    config: &HttpServerConfig,
) -> Result<HashMap<HeaderName, HeaderValue>, McpError> {
    let mut custom_headers = HashMap::with_capacity(
        config.headers.len()
            + config.header_files.len()
            + usize::from(config.bearer_token_file.is_some()),
    );

    for (name, value) in &config.headers {
        let header_name = parse_header_name(name)?;
        let header_value = parse_sensitive_header_value(name, value)?;
        custom_headers.insert(header_name, header_value);
    }

    for (name, path) in &config.header_files {
        let header_name = parse_header_name(name)?;
        if custom_headers.contains_key(&header_name) {
            continue;
        }
        let value = read_secret_file(name, path).await?;
        let header_value = parse_sensitive_header_value(name, &value)?;
        custom_headers.insert(header_name, header_value);
    }

    if let Entry::Vacant(entry) = custom_headers.entry(AUTHORIZATION)
        && let Some(path) = &config.bearer_token_file
    {
        let token = read_secret_file("bearer_token_file", path).await?;
        let header_value =
            parse_sensitive_header_value("Authorization", &format!("Bearer {token}"))?;
        entry.insert(header_value);
    }

    Ok(custom_headers)
}

async fn build_http_auth_provider(
    server_name: &str,
    config: &HttpServerConfig,
    custom_headers: &HashMap<HeaderName, HeaderValue>,
    http_client: &reqwest::Client,
    auth_timeout: Duration,
    token_store: Option<TokenStore>,
    cancel: &CancellationToken,
) -> Result<Option<BearerAuthProvider>, McpError> {
    if custom_headers.contains_key(&AUTHORIZATION) {
        return Ok(None);
    }
    if let Some(cmd) = &config.auth_command {
        let cache = Arc::new(AuthCommandCache::new(
            cmd.clone(),
            config.auth_command_ttl_secs.map(Duration::from_secs),
            config.timeout(),
        ));
        _ = with_timeout(auth_timeout, "auth_command", cache.get_token(cancel)).await??;
        return Ok(Some(BearerAuthProvider::AuthCommand(cache)));
    }
    if let Some(oauth) = &config.oauth {
        let store = match token_store {
            Some(store) => store,
            None => TokenStore::default_store().map_err(|err| McpError::AuthCommand {
                reason: err.to_string(),
            })?,
        };
        let provider = Arc::new(OAuthTokenProvider::new(
            server_name,
            &config.url,
            oauth.clone(),
            http_client.clone(),
            store,
        ));
        provider
            .ensure_authenticated_non_interactive(cancel)
            .await?;
        return Ok(Some(BearerAuthProvider::OAuth(provider)));
    }
    Ok(None)
}

fn is_initialize_auth_required(err: &ClientInitializeError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(StreamableHttpError::AuthRequired(_)) =
            node.downcast_ref::<StreamableHttpError<reqwest::Error>>()
        {
            return true;
        }
        current = node.source();
    }
    false
}

pub(crate) async fn build_http_client(
    config: &HttpServerConfig,
) -> Result<reqwest::Client, McpError> {
    // Only set connect_timeout so long-lived Streamable HTTP SSE streams are not aborted.
    let mut builder = reqwest::Client::builder()
        .connect_timeout(config.startup_timeout())
        .redirect(same_origin_redirect_policy());

    let mut extra_certs = Vec::new();
    for cert_path in &config.extra_ca_certs {
        let pem = tokio::fs::read(cert_path)
            .await
            .map_err(|err| McpError::CaCert {
                path: cert_path.clone(),
                reason: err.to_string(),
            })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| McpError::CaCert {
                path: cert_path.clone(),
                reason: err.to_string(),
            })?;
        if certs.is_empty() {
            return Err(McpError::CaCert {
                path: cert_path.clone(),
                reason: "PEM bundle contained no certificates".to_owned(),
            });
        }
        extra_certs.extend(certs);
    }
    if !extra_certs.is_empty() {
        // Use `tls_certs_only` so rustls / webpki verifies directly against these roots.
        // In reqwest 0.13, `tls_certs_merge` routes through rustls-platform-verifier / macOS
        // `SecTrustEvaluateWithError`, which rejects private-CA leaf certs >398 days (-67901).
        builder = builder.tls_certs_only(extra_certs);
    }

    if config.no_proxy {
        builder = builder.no_proxy();
    }

    Ok(builder.build()?)
}

// A custom client bypasses rmcp's redirect policy. Only 307 and 308 preserve the JSON-RPC POST.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.origin() == attempt.url().origin());
        if same_origin && matches!(attempt.status().as_u16(), 307 | 308) {
            reqwest::redirect::Policy::default().redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

pub(crate) async fn read_secret_file(key: &str, path: &Path) -> Result<String, McpError> {
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|err| McpError::SecretFile {
            key: key.to_owned(),
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpError::SecretFile {
            key: key.to_owned(),
            path: path.to_path_buf(),
            reason: "secret file is empty".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

pub(crate) async fn run_auth_command(
    command: &[String],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, McpError> {
    if cancel.is_cancelled() {
        return Err(McpError::Cancelled);
    }

    let Some((program, args)) = command.split_first() else {
        return Err(McpError::AuthCommand {
            reason: "command must not be empty".to_owned(),
        });
    };

    let mut process = Command::new(program);
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child =
        ProcessGroupChild::spawn(&mut process).map_err(|err| McpError::AuthCommand {
            reason: format!("failed to spawn `{program}`: {err}"),
        })?;

    let output = match child
        .wait_with_output(None, Some(timeout), Some(cancel))
        .await
        .map_err(|err| McpError::AuthCommand {
            reason: format!("failed to wait for `{program}`: {err}"),
        })? {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut => {
            return Err(McpError::Timeout {
                method: "auth_command".to_owned(),
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                stderr_tail: None,
            });
        }
        ProcessOutput::Cancelled => return Err(McpError::Cancelled),
    };

    if !output.status.success() {
        let status = output.status;
        return Err(McpError::AuthCommand {
            reason: format!("`{program}` exited with {status}"),
        });
    }

    let stdout = String::from_utf8(output.stdout).map_err(|_| McpError::AuthCommand {
        reason: format!("`{program}` produced non-UTF-8 output"),
    })?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(McpError::AuthCommand {
            reason: format!("`{program}` produced empty output"),
        });
    }
    Ok(trimmed.to_owned())
}

fn parse_header_name(name: &str) -> Result<HeaderName, McpError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|err| McpError::InvalidHeader {
        name: name.to_owned(),
        reason: err.to_string(),
    })
}

fn parse_sensitive_header_value(name: &str, value: &str) -> Result<HeaderValue, McpError> {
    let mut header_value = HeaderValue::from_str(value).map_err(|err| McpError::InvalidHeader {
        name: name.to_owned(),
        reason: err.to_string(),
    })?;
    header_value.set_sensitive(true);
    Ok(header_value)
}
