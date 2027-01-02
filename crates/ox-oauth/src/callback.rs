//! Loopback HTTP callback listener for interactive OAuth 2.0 / 2.1 authorization flows.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::endpoint::is_loopback_host;
use crate::pkce::constant_time_eq;

/// Errors returned while binding or serving a loopback OAuth callback listener.
#[derive(Debug, Error)]
pub enum CallbackError {
    /// Configured loopback callback address is already bound by another process.
    #[error("OAuth callback address `{addr}` is already in use")]
    AddrInUse {
        /// Socket address that failed to bind.
        addr: String,
    },
    /// Loopback callback server failed to bind, accept, or receive a valid authorization code.
    #[error("OAuth loopback callback error: {0}")]
    Server(String),
    /// Authorization server returned an error in the callback query string.
    #[error("OAuth authorization denied: {0}")]
    AuthorizationDenied(String),
    /// Loopback callback timed out before receiving a valid authorization response.
    #[error("OAuth authorization timed out after {timeout_secs}s")]
    Timeout {
        /// Timeout in seconds.
        timeout_secs: u64,
    },
    /// Waiting for the callback was cancelled.
    #[error("OAuth authorization cancelled")]
    Cancelled,
}

/// Bound loopback HTTP listener waiting for a single OAuth authorization callback.
pub struct LoopbackCallbackListener {
    server: tiny_http::Server,
    port: u16,
    callback_path: String,
}

impl LoopbackCallbackListener {
    /// Binds a loopback TCP listener on `host:port` and prepares to serve callbacks at
    /// `callback_path`.
    pub fn bind(
        host: &str,
        port: u16,
        callback_path: impl Into<String>,
    ) -> Result<Self, CallbackError> {
        if !is_loopback_host(host) {
            return Err(CallbackError::Server(format!(
                "callback host `{host}` must be a loopback address"
            )));
        }
        let callback_path = callback_path.into();
        if !callback_path.starts_with('/') {
            return Err(CallbackError::Server(format!(
                "callback path `{callback_path}` must start with `/`"
            )));
        }

        let bind_addr = format_host_port(host, port);
        let listener = TcpListener::bind(bind_addr.as_str()).map_err(|err| {
            if err.kind() == ErrorKind::AddrInUse {
                CallbackError::AddrInUse {
                    addr: bind_addr.clone(),
                }
            } else {
                CallbackError::Server(format!(
                    "failed to bind loopback listener `{bind_addr}`: {err}"
                ))
            }
        })?;
        let local_port = listener
            .local_addr()
            .map_err(|err| {
                CallbackError::Server(format!("failed to read loopback address: {err}"))
            })?
            .port();
        let server = tiny_http::Server::from_listener(listener, None).map_err(|err| {
            CallbackError::Server(format!("failed to start loopback server: {err}"))
        })?;
        Ok(Self {
            server,
            port: local_port,
            callback_path,
        })
    }

    /// Returns the local TCP port bound by this listener.
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns the HTTP path accepted for OAuth callback requests.
    pub fn callback_path(&self) -> &str {
        &self.callback_path
    }

    /// Waits for a valid `GET` callback matching `expected_state` until `timeout` or `cancel`.
    ///
    /// Non-GET probes, unknown paths, and requests with a missing or mismatched `state` receive
    /// an HTTP error response and are ignored so local probes or browser reloads cannot abort an
    /// in-flight login attempt. Dropping the returned future unblocks the background listener
    /// thread immediately.
    pub async fn wait_for_code(
        self,
        expected_state: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<String, CallbackError> {
        if cancel.is_cancelled() {
            return Err(CallbackError::Cancelled);
        }

        let local_cancel = cancel.child_token();
        let server = Arc::new(self.server);
        let cancel_server = Arc::clone(&server);
        let cancel_watch = local_cancel.clone();
        let watcher = tokio::spawn(async move {
            cancel_watch.cancelled().await;
            cancel_server.unblock();
        });
        let _drop_guard = CallbackDropGuard {
            cancel: local_cancel.clone(),
            server: Arc::clone(&server),
            watcher,
        };

        let callback_path = self.callback_path;
        let expected_state = expected_state.to_owned();
        let cancel_blocking = local_cancel;
        tokio::task::spawn_blocking(move || {
            wait_for_callback_blocking(
                &server,
                &callback_path,
                &expected_state,
                timeout,
                &cancel_blocking,
            )
        })
        .await
        .map_err(|err| CallbackError::Server(format!("callback server task failed: {err}")))?
    }
}

/// Formats `host` and `port` as a socket address, bracketing bare IPv6 literals.
pub fn format_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

struct CallbackDropGuard {
    cancel: CancellationToken,
    server: Arc<tiny_http::Server>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Drop for CallbackDropGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.server.unblock();
        self.watcher.abort();
    }
}

enum CallbackOutcome {
    Ignore,
    Code(String),
}

fn wait_for_callback_blocking(
    server: &tiny_http::Server,
    callback_path: &str,
    expected_state: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, CallbackError> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err(CallbackError::Cancelled);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CallbackError::Timeout {
                timeout_secs: timeout.as_secs(),
            });
        }

        let request = match server.recv_timeout(remaining) {
            Ok(Some(req)) => req,
            Ok(None) => continue,
            Err(err) => {
                return Err(CallbackError::Server(format!(
                    "failed to accept callback request: {err}"
                )));
            }
        };

        match handle_callback_request(request, callback_path, expected_state)? {
            CallbackOutcome::Ignore => {}
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

fn handle_callback_request(
    request: tiny_http::Request,
    callback_path: &str,
    expected_state: &str,
) -> Result<CallbackOutcome, CallbackError> {
    if request.method() != &tiny_http::Method::Get {
        respond_html(request, 405, "Method not allowed.");
        return Ok(CallbackOutcome::Ignore);
    }

    let target = request.url();
    let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        respond_html(request, 400, "Invalid callback URL.");
        return Ok(CallbackOutcome::Ignore);
    };

    if parsed.path() != callback_path {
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
        // Ignore missing or mismatched state requests so local probes or browser reloads cannot
        // abort an in-flight login attempt.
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
        return Err(CallbackError::AuthorizationDenied(detail));
    }

    let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
        respond_html(request, 400, "Missing authorization code.");
        return Err(CallbackError::Server(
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;
    use tokio_util::sync::CancellationToken;

    use super::{CallbackError, LoopbackCallbackListener, format_host_port};

    #[tokio::test]
    async fn bind_reports_addr_in_use_when_port_is_occupied() {
        let first = LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback")
            .expect("bind first listener");
        let port = first.port();
        assert_eq!(first.callback_path(), "/callback");

        let err = LoopbackCallbackListener::bind("127.0.0.1", port, "/callback")
            .err()
            .expect("duplicate bind must fail");
        assert!(matches!(err, CallbackError::AddrInUse { .. }));
    }

    #[tokio::test]
    async fn bind_rejects_non_loopback_host_and_non_absolute_path() {
        for host in ["0.0.0.0", "example.com", ""] {
            let err = LoopbackCallbackListener::bind(host, 0, "/callback")
                .err()
                .expect("non-loopback host must be rejected");
            assert!(
                matches!(err, CallbackError::Server(_)),
                "host `{host}`: {err}"
            );
        }

        for path in ["callback", "", "auth/callback"] {
            let err = LoopbackCallbackListener::bind("127.0.0.1", 0, path)
                .err()
                .expect("path without leading slash must be rejected");
            assert!(
                matches!(err, CallbackError::Server(_)),
                "path `{path}`: {err}"
            );
        }
    }

    #[tokio::test]
    async fn wait_for_code_ignores_probes_and_invalid_state_before_valid_code() {
        let listener = LoopbackCallbackListener::bind("127.0.0.1", 0, "/auth/callback")
            .expect("bind listener");
        let port = listener.port();

        let client_task = tokio::spawn(async move {
            assert_eq!(send_http_request(port, "GET", "/favicon.ico").await, 404);
            assert_eq!(send_http_request(port, "POST", "/auth/callback").await, 405);
            assert_eq!(
                send_http_request(port, "GET", "/auth/callback?code=no-state").await,
                400
            );
            assert_eq!(
                send_http_request(port, "GET", "/auth/callback?code=bad&state=wrong").await,
                400
            );
            assert_eq!(
                send_http_request(
                    port,
                    "GET",
                    "/auth/callback?error=access_denied&state=wrong"
                )
                .await,
                400
            );
            assert_eq!(
                send_http_request(
                    port,
                    "GET",
                    "/auth/callback?code=good-code&state=expected-state"
                )
                .await,
                200
            );
        });

        let code = listener
            .wait_for_code(
                "expected-state",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .expect("valid callback after probes must succeed");
        assert_eq!(code, "good-code");
        client_task.await.expect("client task");
    }

    #[tokio::test]
    async fn wait_for_code_returns_authorization_denied_and_missing_code_errors() {
        let listener =
            LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let port = listener.port();
        let denied_task = tokio::spawn(async move {
            send_http_request(
                port,
                "GET",
                "/callback?error=access_denied&error_description=user+cancelled&state=expected",
            )
            .await
        });
        let err = listener
            .wait_for_code(
                "expected",
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await
            .expect_err("denied callback must fail");
        assert!(matches!(
            err,
            CallbackError::AuthorizationDenied(ref msg) if msg == "access_denied: user cancelled"
        ));
        assert_eq!(denied_task.await.expect("denied task"), 400);

        let listener =
            LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let port = listener.port();
        let missing_code_task =
            tokio::spawn(async move { send_http_request(port, "GET", "/callback?state=ok").await });
        let err = listener
            .wait_for_code("ok", Duration::from_secs(5), &CancellationToken::new())
            .await
            .expect_err("missing code must fail");
        assert!(matches!(err, CallbackError::Server(_)));
        assert_eq!(missing_code_task.await.expect("missing code task"), 400);
    }

    #[tokio::test]
    async fn wait_for_code_handles_timeout_and_cancellation() {
        let listener =
            LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let err = listener
            .wait_for_code(
                "expected",
                Duration::from_millis(80),
                &CancellationToken::new(),
            )
            .await
            .expect_err("timeout expected");
        assert!(matches!(err, CallbackError::Timeout { .. }));

        let listener =
            LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = listener
            .wait_for_code("expected", Duration::from_secs(5), &pre_cancelled)
            .await
            .expect_err("pre-cancelled token must fail immediately");
        assert!(matches!(err, CallbackError::Cancelled));

        let listener =
            LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            trigger.cancel();
        });
        let err = listener
            .wait_for_code("expected", Duration::from_secs(5), &cancel)
            .await
            .expect_err("cancel expected");
        assert!(matches!(err, CallbackError::Cancelled));
    }

    #[test]
    fn dropping_wait_for_code_future_unblocks_listener_promptly() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        let cancel = CancellationToken::new();

        rt.block_on(async {
            let listener =
                LoopbackCallbackListener::bind("127.0.0.1", 0, "/callback").expect("bind listener");
            let wait_fut = listener.wait_for_code("expected", Duration::from_secs(30), &cancel);
            tokio::pin!(wait_fut);

            tokio::select! {
                biased;
                res = &mut wait_fut => panic!("wait_for_code should not complete: {res:?}"),
                () = tokio::time::sleep(Duration::from_millis(40)) => {}
            }
        });

        assert!(
            !cancel.is_cancelled(),
            "dropping wait_for_code must not cancel parent token"
        );
        let started = std::time::Instant::now();
        rt.shutdown_timeout(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "blocking callback thread should unblock promptly on future drop"
        );
    }

    #[test]
    fn format_host_port_brackets_bare_ipv6_addresses() {
        assert_eq!(format_host_port("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(format_host_port("localhost", 1455), "localhost:1455");
        assert_eq!(format_host_port("::1", 8080), "[::1]:8080");
        assert_eq!(format_host_port("[::1]", 8080), "[::1]:8080");
    }

    async fn send_http_request(port: u16, method: &str, target: &str) -> u16 {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect to loopback listener");
        let raw = format!(
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(raw.as_bytes())
            .await
            .expect("write HTTP request");

        let mut response = Vec::new();
        _ = stream
            .read_to_end(&mut response)
            .await
            .expect("read HTTP response");
        let text = String::from_utf8_lossy(&response);
        let status_line = text.lines().next().expect("HTTP status line");
        status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse::<u16>()
            .expect("numeric status code")
    }
}
