//! Loopback HTTP callback server for interactive OAuth 2.1 authorization.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::{OAuthError, constant_time_eq};

enum CallbackOutcome {
    Ignore,
    Code(String),
}

pub(super) async fn wait_for_callback(
    server: tiny_http::Server,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    if cancel.is_cancelled() {
        return Err(OAuthError::Cancelled);
    }

    let server = Arc::new(server);
    let cancel_server = Arc::clone(&server);
    let cancel_watch = cancel.clone();
    let cancel_guard = tokio::spawn(async move {
        cancel_watch.cancelled().await;
        cancel_server.unblock();
    });

    let expected_state = expected_state.to_owned();
    let cancel_blocking = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        wait_for_callback_blocking(&server, &expected_state, timeout, &cancel_blocking)
    })
    .await
    .map_err(|err| OAuthError::Callback(format!("callback server task failed: {err}")))?;

    cancel_guard.abort();
    result
}

fn wait_for_callback_blocking(
    server: &tiny_http::Server,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err(OAuthError::Cancelled);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }

        let request = match server.recv_timeout(remaining) {
            Ok(Some(req)) => req,
            Ok(None) => continue,
            Err(err) => {
                return Err(OAuthError::Callback(format!(
                    "failed to accept callback request: {err}"
                )));
            }
        };

        match handle_callback_request(request, expected_state)? {
            CallbackOutcome::Ignore => {}
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

fn handle_callback_request(
    request: tiny_http::Request,
    expected_state: &str,
) -> Result<CallbackOutcome, OAuthError> {
    if request.method() != &tiny_http::Method::Get {
        respond_html(request, 405, "Method not allowed.");
        return Ok(CallbackOutcome::Ignore);
    }

    let Ok(parsed) = reqwest::Url::parse(&format!("http://127.0.0.1{}", request.url())) else {
        respond_html(request, 400, "Invalid callback URL.");
        return Ok(CallbackOutcome::Ignore);
    };

    if parsed.path() != "/callback" {
        respond_html(request, 404, "Not found.");
        return Ok(CallbackOutcome::Ignore);
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            _ => {}
        }
    }

    let state_valid = state
        .as_deref()
        .is_some_and(|received| constant_time_eq(received.as_bytes(), expected_state.as_bytes()));
    if !state_valid {
        respond_html(request, 400, "Invalid state parameter.");
        // Ignore missing or mismatched state requests so local probes or browser reloads
        // cannot abort an in-flight login attempt.
        return Ok(CallbackOutcome::Ignore);
    }

    if let Some(err_code) = error {
        let detail = match error_description {
            Some(desc) if !desc.trim().is_empty() => format!("{err_code}: {desc}"),
            _ => err_code,
        };
        respond_html(
            request,
            400,
            "Authorization failed. You can close this window.",
        );
        return Err(OAuthError::AuthorizationDenied(detail));
    }

    let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
        respond_html(request, 400, "Missing authorization code.");
        return Err(OAuthError::Callback(
            "callback did not include an authorization code".to_owned(),
        ));
    };

    respond_html(
        request,
        200,
        "Authentication complete. You can close this window.",
    );
    Ok(CallbackOutcome::Code(auth_code))
}

fn respond_html(request: tiny_http::Request, status_code: u16, body_text: &str) {
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>oxide-code</title></head><body><p>{body_text}</p></body></html>"#
    );
    let mut response = tiny_http::Response::from_string(html).with_status_code(status_code);
    for (name, value) in [
        ("Content-Type", "text/html; charset=utf-8"),
        ("Connection", "close"),
    ] {
        if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    _ = request.respond(response);
}
