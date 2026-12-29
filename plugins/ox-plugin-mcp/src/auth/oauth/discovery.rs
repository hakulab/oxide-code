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
pub(super) struct AuthorizationServerMetadata {
    pub(super) issuer: Option<String>,
    pub(super) authorization_endpoint: String,
    pub(super) token_endpoint: String,
    pub(super) registration_endpoint: Option<String>,
    pub(super) code_challenge_methods_supported: Option<Vec<String>>,
    pub(super) scopes_supported: Option<Vec<String>>,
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

/// Discovered authorization server metadata paired with the resolved loopback-HTTP policy.
pub(super) struct DiscoveredEndpoints {
    pub(super) metadata: AuthorizationServerMetadata,
    pub(super) allow_loopback_http: bool,
}

/// Validates that `raw` is a syntactically valid `https://` URL, or a loopback `http://` URL
/// (`localhost`, `127.0.0.1`, `[::1]`) when `allow_loopback_http` is `true`.
pub(super) fn validate_oauth_endpoint_url(
    raw: &str,
    label: &'static str,
    allow_loopback_http: bool,
) -> Result<reqwest::Url, OAuthError> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|err| OAuthError::InvalidUrl {
        label,
        reason: err.to_string(),
    })?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if allow_loopback_http && is_loopback_url(&url) => Ok(url),
        "http" if is_loopback_url(&url) => Err(OAuthError::InvalidUrl {
            label,
            reason:
                "loopback http:// OAuth endpoints are only permitted for loopback http:// servers"
                    .to_owned(),
        }),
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

/// Returns whether loopback `http://` OAuth endpoints are permitted for the configured server and
/// optional explicit authorization server override.
///
/// Always validates `server_url`. When `oauth_config.authorization_server` is configured, it is
/// validated and solely determines whether loopback `http://` endpoints are allowed.
pub(super) fn allows_loopback_http(
    server_url: &str,
    oauth_config: &OAuthConfig,
) -> Result<bool, OAuthError> {
    let server = validate_oauth_endpoint_url(server_url, "server", true)?;
    if let Some(explicit) = &oauth_config.authorization_server {
        let auth_server = validate_oauth_endpoint_url(explicit, "authorization_server", true)?;
        return Ok(is_loopback_http_url(&auth_server));
    }
    Ok(is_loopback_http_url(&server))
}

fn is_loopback_http_url(url: &reqwest::Url) -> bool {
    url.scheme() == "http" && is_loopback_url(url)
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
) -> Result<DiscoveredEndpoints, OAuthError> {
    let parsed_server = validate_oauth_endpoint_url(server_url, "server", true)?;
    let server_is_loopback_http = is_loopback_http_url(&parsed_server);
    let mut prm_scopes = None;

    let issuer_url = if let Some(explicit) = &oauth_config.authorization_server {
        validate_oauth_endpoint_url(explicit, "authorization_server", true)?
    } else if let Some(prm) =
        discover_protected_resource(http_client, &parsed_server, cancel).await?
    {
        prm_scopes = prm.scopes_supported;
        resolve_protected_resource_issuer(
            &parsed_server,
            prm.authorization_servers,
            server_is_loopback_http,
        )?
    } else {
        origin_url(&parsed_server)?
    };

    let allow_loopback_http = is_loopback_http_url(&issuer_url);
    let mut metadata =
        discover_authorization_server(http_client, &issuer_url, allow_loopback_http, cancel)
            .await?;
    if metadata.scopes_supported.is_none() {
        metadata.scopes_supported = prm_scopes;
    }
    Ok(DiscoveredEndpoints {
        metadata,
        allow_loopback_http,
    })
}

async fn discover_protected_resource(
    http_client: &reqwest::Client,
    parsed: &reqwest::Url,
    cancel: &CancellationToken,
) -> Result<Option<ProtectedResourceMetadata>, OAuthError> {
    let mut candidates = Vec::new();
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

pub(super) fn resolve_protected_resource_issuer(
    parsed_server: &reqwest::Url,
    authorization_servers: Vec<String>,
    allow_loopback_http: bool,
) -> Result<reqwest::Url, OAuthError> {
    if let Some(first_as) = authorization_servers.into_iter().next() {
        validate_oauth_endpoint_url(&first_as, "authorization_server", allow_loopback_http)
    } else {
        origin_url(parsed_server)
    }
}

fn origin_url(parsed_server: &reqwest::Url) -> Result<reqwest::Url, OAuthError> {
    let origin = parsed_server.origin().ascii_serialization();
    reqwest::Url::parse(&origin).map_err(|err| OAuthError::InvalidUrl {
        label: "server",
        reason: err.to_string(),
    })
}

async fn discover_authorization_server(
    http_client: &reqwest::Client,
    issuer: &reqwest::Url,
    allow_loopback_http: bool,
    cancel: &CancellationToken,
) -> Result<AuthorizationServerMetadata, OAuthError> {
    let origin = issuer.origin().ascii_serialization();
    let trimmed_path = issuer.path().trim_end_matches('/');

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
            validate_authorization_server_metadata(&meta, issuer, allow_loopback_http)?;
            return Ok(meta);
        }
    }

    Err(OAuthError::Discovery(format!(
        "no authorization server metadata found for issuer `{issuer}`"
    )))
}

/// Validates discovered RFC 8414 metadata against the queried issuer URL and loopback policy.
pub(super) fn validate_authorization_server_metadata(
    meta: &AuthorizationServerMetadata,
    expected_issuer: &reqwest::Url,
    allow_loopback_http: bool,
) -> Result<(), OAuthError> {
    let returned = meta
        .issuer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            OAuthError::Discovery(
                "authorization server metadata missing required `issuer` field".to_owned(),
            )
        })?;
    let returned_url = reqwest::Url::parse(returned).map_err(|err| {
        OAuthError::Discovery(format!(
            "invalid authorization server metadata issuer `{returned}`: {err}"
        ))
    })?;
    let actual = normalize_issuer_url(&returned_url);
    let expected = normalize_issuer_url(expected_issuer);
    if actual != expected {
        return Err(OAuthError::Discovery(format!(
            "authorization server metadata issuer `{returned}` does not match expected issuer `{expected}`"
        )));
    }

    validate_oauth_endpoint_url(
        &meta.authorization_endpoint,
        "authorization_endpoint",
        allow_loopback_http,
    )?;
    validate_oauth_endpoint_url(&meta.token_endpoint, "token_endpoint", allow_loopback_http)?;
    if let Some(reg) = &meta.registration_endpoint {
        validate_oauth_endpoint_url(reg, "registration_endpoint", allow_loopback_http)?;
    }
    Ok(())
}

fn normalize_issuer_url(url: &reqwest::Url) -> &str {
    url.as_str().trim_end_matches('/')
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

    let parsed = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(OAuthError::Cancelled),
        res = response.json::<T>() => res,
    }
    .map_err(|err| OAuthError::Discovery(format!("invalid metadata JSON from `{url}`: {err}")))?;
    Ok(Some(parsed))
}

pub(super) async fn register_client(
    http_client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
    allow_loopback_http: bool,
    cancel: &CancellationToken,
) -> Result<DynamicClientRegistrationResponse, OAuthError> {
    validate_oauth_endpoint_url(
        registration_endpoint,
        "registration_endpoint",
        allow_loopback_http,
    )?;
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

    let reg: DynamicClientRegistrationResponse = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(OAuthError::Cancelled),
        res = response.json() => res,
    }
    .map_err(|err| OAuthError::Registration(format!("invalid registration JSON: {err}")))?;
    if reg.client_id.trim().is_empty() {
        return Err(OAuthError::Registration(
            "registration response contained an empty client_id".to_owned(),
        ));
    }
    Ok(reg)
}
