//! Headless OpenAI device-code authorization flow.

use std::time::Duration;

use ox_protocol::plugin::AuthChallengeParams;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::config::{PluginConfig, validate_endpoint_url};
use crate::oauth::{
    ChallengeEmitter, OAuthError, TokenResponse, exchange_authorization_code,
    read_text_with_cancel, send_with_cancel,
};

/// Default timeout for device-code authorization polling (15 minutes).
pub(crate) const DEFAULT_DEVICE_TIMEOUT: Duration = Duration::from_mins(15);

const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
const SLOW_DOWN_INCREMENT_SECS: u64 = 5;
const MIN_ZERO_INTERVAL_SLEEP: Duration = Duration::from_millis(10);

#[derive(Serialize)]
struct DeviceUserCodeRequest<'a> {
    client_id: &'a str,
}

#[derive(Deserialize)]
struct DeviceUserCodeResponse {
    device_auth_id: String,
    user_code: String,
    #[serde(default, deserialize_with = "deserialize_optional_u64_lenient")]
    interval: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_optional_u64_lenient")]
    expires_in: Option<u64>,
}

#[derive(Serialize)]
struct DeviceTokenPollRequest<'a> {
    device_auth_id: &'a str,
    user_code: &'a str,
}

#[derive(Deserialize)]
struct DeviceTokenPollResponse {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Deserialize)]
struct DevicePollErrorBody {
    error: Option<String>,
    error_description: Option<String>,
}

/// Runs the OpenAI device-code flow and exchanges the resulting authorization code for tokens.
pub(crate) async fn run_device_login(
    config: &PluginConfig,
    http_client: &reqwest::Client,
    timeout: Duration,
    emitter: &ChallengeEmitter,
    cancel: &CancellationToken,
) -> Result<TokenResponse, OAuthError> {
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let issuer_base = config.issuer_base();
    let init =
        request_device_user_code(http_client, issuer_base, &config.client_id, cancel).await?;
    let verification_url = format!("{issuer_base}/codex/device");
    let effective_timeout = init
        .expires_in
        .map(Duration::from_secs)
        .map_or(timeout, |server_exp| timeout.min(server_exp));

    emitter.emit(&AuthChallengeParams {
        message: format!(
            "Open {verification_url} and enter code {} to sign in with OpenAI.",
            init.user_code
        ),
        verification_url: Some(verification_url),
        user_code: Some(init.user_code.clone()),
        expires_in_secs: Some(effective_timeout.as_secs()),
    });

    let grant =
        poll_device_token(http_client, issuer_base, &init, effective_timeout, cancel).await?;

    let redirect_uri = format!("{issuer_base}/deviceauth/callback");
    exchange_authorization_code(
        http_client,
        issuer_base,
        &config.client_id,
        &grant.authorization_code,
        &redirect_uri,
        &grant.code_verifier,
        cancel,
    )
    .await
}

async fn request_device_user_code(
    http_client: &reqwest::Client,
    issuer_base: &str,
    client_id: &str,
    cancel: &CancellationToken,
) -> Result<DeviceUserCodeResponse, OAuthError> {
    let usercode_url = validate_endpoint_url(
        &format!("{issuer_base}/api/accounts/deviceauth/usercode"),
        "deviceauth_usercode",
    )?;
    let resp = send_with_cancel(
        http_client
            .post(usercode_url)
            .json(&DeviceUserCodeRequest { client_id }),
        cancel,
    )
    .await?;
    let status = resp.status();
    let body = read_text_with_cancel(resp, cancel).await?;
    if !status.is_success() {
        return Err(OAuthError::TokenExchange(format!(
            "device authorization init returned HTTP {status}"
        )));
    }

    let init: DeviceUserCodeResponse = serde_json::from_str(&body).map_err(|err| {
        OAuthError::TokenExchange(format!("invalid deviceauth usercode JSON: {err}"))
    })?;
    if init.device_auth_id.trim().is_empty() || init.user_code.trim().is_empty() {
        return Err(OAuthError::TokenExchange(
            "deviceauth usercode response missing `device_auth_id` or `user_code`".to_owned(),
        ));
    }
    Ok(init)
}

async fn poll_device_token(
    http_client: &reqwest::Client,
    issuer_base: &str,
    init: &DeviceUserCodeResponse,
    effective_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<DeviceTokenPollResponse, OAuthError> {
    let poll_url = validate_endpoint_url(
        &format!("{issuer_base}/api/accounts/deviceauth/token"),
        "deviceauth_token",
    )?;
    let mut interval_secs = init.interval.unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    let deadline = tokio::time::Instant::now() + effective_timeout;

    loop {
        let sleep_dur = if interval_secs == 0 {
            MIN_ZERO_INTERVAL_SLEEP
        } else {
            Duration::from_secs(interval_secs)
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: effective_timeout.as_secs(),
            });
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            () = tokio::time::sleep(sleep_dur.min(remaining)) => {}
        }

        let poll_resp = send_with_cancel(
            http_client
                .post(poll_url.clone())
                .json(&DeviceTokenPollRequest {
                    device_auth_id: &init.device_auth_id,
                    user_code: &init.user_code,
                }),
            cancel,
        )
        .await?;
        let poll_status = poll_resp.status();
        let poll_body = read_text_with_cancel(poll_resp, cancel).await?;

        if poll_status.is_success() {
            let parsed: DeviceTokenPollResponse =
                serde_json::from_str(&poll_body).map_err(|err| {
                    OAuthError::TokenExchange(format!("invalid deviceauth token JSON: {err}"))
                })?;
            if parsed.authorization_code.trim().is_empty() || parsed.code_verifier.trim().is_empty()
            {
                return Err(OAuthError::TokenExchange(
                    "deviceauth token response missing `authorization_code` or `code_verifier`"
                        .to_owned(),
                ));
            }
            return Ok(parsed);
        }

        // OpenAI's deviceauth endpoint returns 403/404 while authorization is pending.
        if poll_status == reqwest::StatusCode::FORBIDDEN
            || poll_status == reqwest::StatusCode::NOT_FOUND
        {
            continue;
        }

        if let Ok(err_body) = serde_json::from_str::<DevicePollErrorBody>(&poll_body) {
            match err_body.error.as_deref() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval_secs = interval_secs.saturating_add(SLOW_DOWN_INCREMENT_SECS);
                    continue;
                }
                Some(code) => {
                    let detail = err_body
                        .error_description
                        .filter(|s| !s.trim().is_empty())
                        .map_or_else(|| code.to_owned(), |desc| format!("{code}: {desc}"));
                    return Err(OAuthError::AuthorizationDenied(detail));
                }
                None => {}
            }
        }

        return Err(OAuthError::TokenExchange(format!(
            "device authorization poll returned HTTP {poll_status}"
        )));
    }
}

fn deserialize_optional_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntOrStr {
        Int(u64),
        Str(String),
    }

    match Option::<IntOrStr>::deserialize(deserializer)? {
        None => Ok(None),
        Some(IntOrStr::Int(n)) => Ok(Some(n)),
        Some(IntOrStr::Str(s)) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}
