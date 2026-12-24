//! Loopback HTTP callback server for interactive OAuth 2.1 authorization.

use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::{OAuthError, constant_time_eq};

const MAX_CALLBACK_HEADER_BYTES: usize = 8 * 1024;
const MAX_CALLBACK_CONN_READ_TIMEOUT: Duration = Duration::from_secs(5);

enum CallbackOutcome {
    Ignore,
    Code(String),
}

pub(super) async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, OAuthError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(OAuthError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }

        let accept_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            res = tokio::time::timeout(remaining, listener.accept()) => match res {
                Ok(inner) => inner,
                Err(_) => return Err(OAuthError::Timeout {
                    timeout_secs: timeout.as_secs(),
                }),
            },
        };

        let (mut stream, _) =
            accept_res.map_err(|err| OAuthError::Callback(format!("accept failed: {err}")))?;

        let conn_deadline =
            deadline.min(tokio::time::Instant::now() + MAX_CALLBACK_CONN_READ_TIMEOUT);
        match handle_callback_connection(&mut stream, expected_state, conn_deadline, cancel).await?
        {
            CallbackOutcome::Ignore => {}
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

async fn handle_callback_connection(
    stream: &mut TcpStream,
    expected_state: &str,
    conn_deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<CallbackOutcome, OAuthError> {
    let Some(buf) = read_callback_headers(stream, conn_deadline, cancel).await? else {
        return Ok(CallbackOutcome::Ignore);
    };

    let request_str = String::from_utf8_lossy(&buf);
    let Some(first_line) = request_str.lines().next() else {
        write_http_response(stream, "400 Bad Request", "Malformed HTTP request.").await;
        return Ok(CallbackOutcome::Ignore);
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        write_http_response(stream, "405 Method Not Allowed", "Method not allowed.").await;
        return Ok(CallbackOutcome::Ignore);
    }

    let Ok(parsed) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        write_http_response(stream, "400 Bad Request", "Invalid callback URL.").await;
        return Ok(CallbackOutcome::Ignore);
    };

    if parsed.path() != "/callback" {
        write_http_response(stream, "404 Not Found", "Not found.").await;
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
        write_http_response(stream, "400 Bad Request", "Invalid state parameter.").await;
        if error.is_some() {
            return Ok(CallbackOutcome::Ignore);
        }
        return Err(OAuthError::StateMismatch);
    }

    if let Some(err_code) = error {
        let detail = match error_description {
            Some(desc) if !desc.trim().is_empty() => format!("{err_code}: {desc}"),
            _ => err_code,
        };
        write_http_response(
            stream,
            "400 Bad Request",
            "Authorization failed. You can close this window.",
        )
        .await;
        return Err(OAuthError::AuthorizationDenied(detail));
    }

    let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
        write_http_response(stream, "400 Bad Request", "Missing authorization code.").await;
        return Err(OAuthError::Callback(
            "callback did not include an authorization code".to_owned(),
        ));
    };

    write_http_response(
        stream,
        "200 OK",
        "Authentication complete. You can close this window.",
    )
    .await;
    Ok(CallbackOutcome::Code(auth_code))
}

async fn read_callback_headers(
    stream: &mut TcpStream,
    conn_deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, OAuthError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = conn_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }

        let read = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(OAuthError::Cancelled),
            res = tokio::time::timeout(remaining, stream.read(&mut chunk)) => match res {
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => return Ok(None),
            },
        };
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > MAX_CALLBACK_HEADER_BYTES {
            write_http_response(
                stream,
                "431 Request Header Fields Too Large",
                "Headers too large.",
            )
            .await;
            return Err(OAuthError::Callback(
                "callback request headers exceeded 8 KiB limit".to_owned(),
            ));
        }
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    Ok(Some(buf))
}

async fn write_http_response(stream: &mut TcpStream, status: &str, body_text: &str) {
    let html = format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>oxide-code</title></head><body><p>{body_text}</p></body></html>"#
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    _ = stream.write_all(response.as_bytes()).await;
    _ = stream.shutdown().await;
}
