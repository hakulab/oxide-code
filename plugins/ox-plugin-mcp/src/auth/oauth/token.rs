//! OAuth 2.1 token endpoint code exchange and refresh token requests.

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::discovery::validate_oauth_endpoint_url;
use super::{OAUTH_HTTP_TIMEOUT, OAuthError, send_with_cancel, unix_now_secs};

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

pub(super) struct ParsedTokenResponse {
    pub(super) access_token: String,
    pub(super) refresh_token: Option<String>,
    pub(super) expires_at: Option<i64>,
    pub(super) ttl_secs: Option<u64>,
    pub(super) scopes: Option<Vec<String>>,
}

/// Parameters for exchanging an OAuth 2.1 authorization code for access and refresh tokens.
pub(super) struct AuthCodeExchange<'a> {
    pub(super) token_endpoint: &'a str,
    pub(super) code: &'a str,
    pub(super) redirect_uri: &'a str,
    pub(super) client_id: &'a str,
    pub(super) client_secret: Option<&'a str>,
    pub(super) code_verifier: &'a str,
    pub(super) allow_loopback_http: bool,
}

pub(super) async fn exchange_authorization_code(
    http_client: &reqwest::Client,
    exchange: &AuthCodeExchange<'_>,
    cancel: &CancellationToken,
) -> Result<ParsedTokenResponse, OAuthError> {
    validate_oauth_endpoint_url(
        exchange.token_endpoint,
        "token_endpoint",
        exchange.allow_loopback_http,
    )?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", exchange.code),
        ("redirect_uri", exchange.redirect_uri),
        ("client_id", exchange.client_id),
        ("code_verifier", exchange.code_verifier),
    ];
    if let Some(secret) = exchange.client_secret {
        form.push(("client_secret", secret));
    }
    post_token_endpoint(http_client, exchange.token_endpoint, &form, cancel).await
}

pub(super) async fn refresh_access_token(
    http_client: &reqwest::Client,
    token_endpoint: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: Option<&str>,
    allow_loopback_http: bool,
    cancel: &CancellationToken,
) -> Result<ParsedTokenResponse, OAuthError> {
    validate_oauth_endpoint_url(token_endpoint, "token_endpoint", allow_loopback_http)?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    post_token_endpoint(http_client, token_endpoint, &form, cancel).await
}

async fn post_token_endpoint(
    http_client: &reqwest::Client,
    token_endpoint: &str,
    form: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<ParsedTokenResponse, OAuthError> {
    let encoded_body = encode_form_urlencoded(form);
    let response = send_with_cancel(
        http_client
            .post(token_endpoint)
            .timeout(OAUTH_HTTP_TIMEOUT)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encoded_body),
        cancel,
    )
    .await?;

    let status = response.status();
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(OAuthError::Cancelled),
        res = response.bytes() => res,
    }
    .map_err(|err| OAuthError::TokenExchange(err.to_string()))?;

    if !status.is_success() {
        if let Ok(err_resp) = serde_json::from_slice::<TokenEndpointErrorResponse>(&body) {
            if err_resp.error.as_deref() == Some("invalid_grant") {
                return Err(OAuthError::InvalidGrant);
            }
            if let Some(code) = err_resp.error {
                let detail = match err_resp.error_description {
                    Some(desc) if !desc.trim().is_empty() => format!("{code}: {desc}"),
                    _ => code,
                };
                return Err(OAuthError::TokenExchange(detail));
            }
        }
        return Err(OAuthError::TokenExchange(format!(
            "token endpoint returned HTTP {}",
            status.as_u16()
        )));
    }

    let raw: TokenEndpointResponse = serde_json::from_slice(&body)
        .map_err(|err| OAuthError::TokenExchange(format!("invalid token response JSON: {err}")))?;
    if raw.access_token.trim().is_empty() {
        return Err(OAuthError::TokenExchange(
            "token endpoint returned an empty access_token".to_owned(),
        ));
    }

    let now = unix_now_secs();
    let ttl_secs = raw.expires_in.filter(|&secs| secs > 0);
    let expires_at = raw
        .expires_in
        .map(|secs| now.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX)));
    let scopes = raw.scope.map(|s| {
        s.split_whitespace()
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });

    Ok(ParsedTokenResponse {
        access_token: raw.access_token,
        refresh_token: raw.refresh_token.filter(|t| !t.trim().is_empty()),
        expires_at,
        ttl_secs,
        scopes,
    })
}

fn encode_form_urlencoded(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://localhost").expect("static URL is valid");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or_default().to_owned()
}
