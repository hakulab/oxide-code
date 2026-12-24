//! OAuth 2.1 endpoint URL validation, RFC 9728 / RFC 8414 metadata discovery, and RFC 7591 DCR.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{OAUTH_HTTP_TIMEOUT, OAuthError, send_with_cancel};
use crate::config::OAuthConfig;

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
}

/// Discovered RFC 8414 / OIDC authorization server metadata.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuthorizationServerMetadata {
    #[expect(dead_code, reason = "deserialized for RFC 8414 completeness")]
    pub(crate) issuer: Option<String>,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    pub(crate) registration_endpoint: Option<String>,
    pub(crate) code_challenge_methods_supported: Option<Vec<String>>,
    pub(crate) scopes_supported: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct DynamicClientRegistrationRequest<'a> {
    client_name: &'a str,
    redirect_uris: [&'a str; 1],
    grant_types: [&'a str; 2],
    response_types: [&'a str; 1],
    token_endpoint_auth_method: &'a str,
}

#[derive(Deserialize)]
pub(super) struct DynamicClientRegistrationResponse {
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
}

/// Validates that `raw` is a syntactically valid `https://` URL or a loopback `http://` URL
/// (`localhost`, `127.0.0.1`, `[::1]`).
pub(crate) fn validate_oauth_endpoint_url(
    raw: &str,
    label: &'static str,
) -> Result<reqwest::Url, OAuthError> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|err| OAuthError::InvalidUrl {
        label,
        reason: err.to_string(),
    })?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_url(&url) => Ok(url),
        "http" => Err(OAuthError::InvalidUrl {
            label,
            reason: "plain HTTP is only permitted for loopback hosts (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        }),
        other => Err(OAuthError::InvalidUrl {
            label,
            reason: format!("unsupported URL scheme `{other}`"),
        }),
    }
}

fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

pub(super) async fn discover_endpoints(
    http_client: &reqwest::Client,
    server_url: &str,
    oauth_config: &OAuthConfig,
    cancel: &CancellationToken,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let mut prm_scopes = None;
    let issuer = if let Some(explicit) = &oauth_config.authorization_server {
        validate_oauth_endpoint_url(explicit, "authorization_server")?;
        explicit.clone()
    } else if let Some(prm) = discover_protected_resource(http_client, server_url, cancel).await? {
        prm_scopes = prm.scopes_supported;
        if let Some(first_as) = prm.authorization_servers.into_iter().next() {
            validate_oauth_endpoint_url(&first_as, "authorization_server")?;
            first_as
        } else {
            origin_string(server_url)?
        }
    } else {
        origin_string(server_url)?
    };

    let mut metadata = discover_authorization_server(http_client, &issuer, cancel).await?;
    if metadata.scopes_supported.is_none() {
        metadata.scopes_supported = prm_scopes;
    }
    Ok(metadata)
}

async fn discover_protected_resource(
    http_client: &reqwest::Client,
    server_url: &str,
    cancel: &CancellationToken,
) -> Result<Option<ProtectedResourceMetadata>, OAuthError> {
    let mut candidates = Vec::new();
    let parsed = validate_oauth_endpoint_url(server_url, "server")?;
    let origin = parsed.origin().ascii_serialization();
    let trimmed_path = parsed.path().trim_end_matches('/');
    if !trimmed_path.is_empty() && trimmed_path != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{trimmed_path}"
        ));
    }
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));

    for url in candidates {
        if let Some(meta) =
            fetch_json_optional::<ProtectedResourceMetadata>(http_client, &url, cancel).await?
        {
            return Ok(Some(meta));
        }
    }
    Ok(None)
}

async fn discover_authorization_server(
    http_client: &reqwest::Client,
    issuer: &str,
    cancel: &CancellationToken,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let parsed = validate_oauth_endpoint_url(issuer, "authorization_server")?;
    let origin = parsed.origin().ascii_serialization();
    let trimmed_path = parsed.path().trim_end_matches('/');

    let mut candidates = Vec::new();
    if !trimmed_path.is_empty() && trimmed_path != "/" {
        candidates.push(format!(
            "{origin}/.well-known/oauth-authorization-server{trimmed_path}"
        ));
        candidates.push(format!(
            "{origin}/.well-known/openid-configuration{trimmed_path}"
        ));
        candidates.push(format!(
            "{origin}{trimmed_path}/.well-known/openid-configuration"
        ));
    } else {
        candidates.push(format!("{origin}/.well-known/oauth-authorization-server"));
        candidates.push(format!("{origin}/.well-known/openid-configuration"));
    }

    for url in &candidates {
        if let Some(meta) =
            fetch_json_optional::<AuthorizationServerMetadata>(http_client, url, cancel).await?
        {
            validate_oauth_endpoint_url(&meta.authorization_endpoint, "authorization_endpoint")?;
            validate_oauth_endpoint_url(&meta.token_endpoint, "token_endpoint")?;
            if let Some(reg) = &meta.registration_endpoint {
                validate_oauth_endpoint_url(reg, "registration_endpoint")?;
            }
            return Ok(meta);
        }
    }

    Err(OAuthError::Discovery(format!(
        "no authorization server metadata found for issuer `{issuer}`"
    )))
}

async fn fetch_json_optional<T: for<'de> Deserialize<'de>>(
    http_client: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<Option<T>, OAuthError> {
    let response =
        send_with_cancel(http_client.get(url).timeout(OAUTH_HTTP_TIMEOUT), cancel).await?;

    if !response.status().is_success() {
        return Ok(None);
    }

    let parsed = response.json::<T>().await.map_err(|err| {
        OAuthError::Discovery(format!("invalid metadata JSON from `{url}`: {err}"))
    })?;
    Ok(Some(parsed))
}

pub(super) async fn register_client(
    http_client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
    cancel: &CancellationToken,
) -> Result<DynamicClientRegistrationResponse, OAuthError> {
    validate_oauth_endpoint_url(registration_endpoint, "registration_endpoint")?;
    let payload = DynamicClientRegistrationRequest {
        client_name: "oxide-code",
        redirect_uris: [redirect_uri],
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
        token_endpoint_auth_method: "none",
    };

    let response = send_with_cancel(
        http_client
            .post(registration_endpoint)
            .timeout(OAUTH_HTTP_TIMEOUT)
            .json(&payload),
        cancel,
    )
    .await?;

    let status = response.status();
    if !status.is_success() {
        return Err(OAuthError::Registration(format!(
            "registration endpoint returned HTTP {}",
            status.as_u16()
        )));
    }

    let reg: DynamicClientRegistrationResponse = response
        .json()
        .await
        .map_err(|err| OAuthError::Registration(format!("invalid registration JSON: {err}")))?;
    if reg.client_id.trim().is_empty() {
        return Err(OAuthError::Registration(
            "registration response contained an empty client_id".to_owned(),
        ));
    }
    Ok(reg)
}

fn origin_string(raw: &str) -> Result<String, OAuthError> {
    let parsed = validate_oauth_endpoint_url(raw, "server")?;
    Ok(parsed.origin().ascii_serialization())
}
