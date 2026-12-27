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
const SLOW_DOWN_INCREMENT: Duration = Duration::from_secs(5);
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

    let user_code = &init.user_code;
    emitter.emit(&AuthChallengeParams {
        message: format!(
            "Open {verification_url} and enter code {user_code} to sign in with OpenAI."
        ),
        verification_url: Some(verification_url),
        user_code: Some(init.user_code.clone()),
        expires_in_secs: Some(effective_timeout.as_secs()),
    });

    let grant = poll_device_token(
        http_client,
        issuer_base,
        &init,
        effective_timeout,
        SLOW_DOWN_INCREMENT,
        cancel,
    )
    .await?;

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
    slow_down_increment: Duration,
    cancel: &CancellationToken,
) -> Result<DeviceTokenPollResponse, OAuthError> {
    let poll_url = validate_endpoint_url(
        &format!("{issuer_base}/api/accounts/deviceauth/token"),
        "deviceauth_token",
    )?;
    let mut poll_interval = match init.interval.unwrap_or(DEFAULT_POLL_INTERVAL_SECS) {
        0 => MIN_ZERO_INTERVAL_SLEEP,
        secs => Duration::from_secs(secs),
    };
    let deadline = tokio::time::Instant::now() + effective_timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: effective_timeout.as_secs(),
            });
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            () = tokio::time::sleep(poll_interval.min(remaining)) => {}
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
                    poll_interval = poll_interval.saturating_add(slow_down_increment);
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use ox_jsonrpc::{ConcurrentAction, Response, serve_ndjson_concurrent};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, Request as WireRequest, Respond, ResponseTemplate};

    use super::{DeviceUserCodeResponse, poll_device_token, run_device_login};
    use crate::config::{PluginConfig, build_http_client};
    use crate::oauth::{ChallengeEmitter, OAuthError};

    async fn dummy_emitter() -> ChallengeEmitter {
        let (tx_ready, rx_ready) = tokio::sync::oneshot::channel();
        let (client_io, server_io) = tokio::io::duplex(1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let mut tx_slot = Some(tx_ready);
        _ = tokio::spawn(serve_ndjson_concurrent(
            server_read,
            server_write,
            Duration::from_millis(50),
            move |req, _cancel, notifications| {
                if let Some(tx) = tx_slot.take() {
                    _ = tx.send(ChallengeEmitter::new(notifications.clone(), true));
                }
                let id = req.id.expect("id");
                ConcurrentAction::Reply(Response::ok(id, json!({})))
            },
        ));
        let (_client_read, mut client_write) = tokio::io::split(client_io);
        ox_jsonrpc::write_message(
            &mut client_write,
            &ox_jsonrpc::Request::new(1, "ping", json!({})),
        )
        .await
        .expect("send ping");
        rx_ready.await.expect("receive emitter")
    }

    #[test]
    fn deserializes_string_encoded_interval_and_expires_in() {
        let parsed: DeviceUserCodeResponse = serde_json::from_value(json!({
            "device_auth_id": "dev_str",
            "user_code": "STR-0001",
            "interval": "3",
            "expires_in": "600"
        }))
        .expect("string numbers should parse");
        assert_eq!(parsed.interval, Some(3));
        assert_eq!(parsed.expires_in, Some(600));
    }

    struct NotFoundThenSlowDownThenOk {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for NotFoundThenSlowDownThenOk {
        fn respond(&self, _request: &WireRequest) -> ResponseTemplate {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(404),
                1 => ResponseTemplate::new(400).set_body_json(json!({ "error": "slow_down" })),
                _ => ResponseTemplate::new(200).set_body_json(json!({
                    "authorization_code": "code-after-backoff",
                    "code_verifier": "verifier-after-backoff"
                })),
            }
        }
    }

    #[tokio::test]
    async fn device_login_handles_404_pending_and_slow_down_backoff() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .and(body_json(json!({
                "device_auth_id": "dev_backoff",
                "user_code": "BACK-OFF"
            })))
            .respond_with(NotFoundThenSlowDownThenOk {
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let init = DeviceUserCodeResponse {
            device_auth_id: "dev_backoff".to_owned(),
            user_code: "BACK-OFF".to_owned(),
            interval: Some(0),
            expires_in: Some(30),
        };
        let http = build_http_client().expect("http client");
        let cancel = CancellationToken::new();

        let started = tokio::time::Instant::now();
        let grant = poll_device_token(
            &http,
            &server.uri(),
            &init,
            Duration::from_secs(5),
            Duration::from_millis(25),
            &cancel,
        )
        .await
        .expect("poll after 404 and slow_down");
        assert_eq!(grant.authorization_code, "code-after-backoff");
        assert_eq!(grant.code_verifier, "verifier-after-backoff");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= Duration::from_millis(25),
            "slow_down should increase poll interval"
        );
    }

    #[tokio::test]
    async fn device_login_returns_denied_and_timeout_errors() {
        let denied_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": "dev_denied",
                "user_code": "DENY-0001",
                "interval": 0
            })))
            .mount(&denied_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "access_denied",
                "error_description": "user rejected"
            })))
            .mount(&denied_server)
            .await;

        let http = build_http_client().expect("http client");
        let emitter = dummy_emitter().await;
        let cancel = CancellationToken::new();

        let denied_cfg = PluginConfig {
            issuer: denied_server.uri(),
            client_id: "app_test".to_owned(),
            ..PluginConfig::default()
        };
        let err = run_device_login(
            &denied_cfg,
            &http,
            Duration::from_secs(5),
            &emitter,
            &cancel,
        )
        .await
        .expect_err("access_denied must fail");
        assert!(
            matches!(err, OAuthError::AuthorizationDenied(ref msg) if msg.contains("access_denied"))
        );

        let timeout_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": "dev_timeout",
                "user_code": "TIME-OUT1",
                "interval": 1,
                "expires_in": 1
            })))
            .mount(&timeout_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&timeout_server)
            .await;

        let timeout_cfg = PluginConfig {
            issuer: timeout_server.uri(),
            client_id: "app_test".to_owned(),
            ..PluginConfig::default()
        };
        let err = run_device_login(
            &timeout_cfg,
            &http,
            Duration::from_millis(50),
            &emitter,
            &cancel,
        )
        .await
        .expect_err("expired device flow must time out");
        assert!(matches!(err, OAuthError::Timeout { .. }));
    }
}
