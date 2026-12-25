use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::*;
use super::{init_ok_response, test_http_config};
use crate::config::HttpServerConfig;

#[tokio::test]
async fn http_connect_retries_transient_503_and_429_and_recovers() {
    for (label, status, retry_after) in [("503", 503u16, None), ("429", 429u16, Some("0"))] {
        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&attempts);
        Mock::given(method("POST"))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).expect("json body");
                let rpc_method = body["method"].as_str().unwrap_or("");
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                match rpc_method {
                    "initialize" => {
                        let attempt = attempts_hook.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            let mut resp = ResponseTemplate::new(status);
                            if let Some(secs) = retry_after {
                                resp = resp.insert_header("retry-after", secs);
                            }
                            resp
                        } else {
                            init_ok_response(&id)
                        }
                    }
                    "notifications/initialized" => ResponseTemplate::new(202),
                    _ => ResponseTemplate::new(400),
                }
            })
            .mount(&server)
            .await;

        let cfg = test_http_config(server.uri());
        let policy = ReconnectPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(20),
        };
        let client = McpClient::connect_http_with_policy(
            label,
            &cfg,
            Some(Duration::from_secs(5)),
            policy,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|err| panic!("case `{label}` should recover: {err}"));

        assert_eq!(attempts.load(Ordering::SeqCst), 3, "case `{label}`");
        client.shutdown().await;
    }
}

#[tokio::test]
async fn http_connect_fails_fast_on_non_retryable_statuses_with_actionable_hints() {
    let cases = [
        (400u16, None, "url"),
        (401, Some("Bearer realm=\"mcp\""), "bearer_token_file"),
        (403, Some("Bearer scope=\"tools\""), "auth_command"),
        (404, None, "url"),
    ];

    for (status, www_auth, expected_hint) in cases {
        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&attempts);
        Mock::given(method("POST"))
            .respond_with(move |_req: &wiremock::Request| {
                attempts_hook.fetch_add(1, Ordering::SeqCst);
                let mut resp = ResponseTemplate::new(status);
                if let Some(challenge) = www_auth {
                    resp = resp.insert_header("www-authenticate", challenge);
                }
                resp
            })
            .mount(&server)
            .await;

        let cfg = test_http_config(server.uri());
        let policy = ReconnectPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(20),
        };
        let err = McpClient::connect_http_with_policy(
            "corp",
            &cfg,
            Some(Duration::from_secs(5)),
            policy,
            None,
            &CancellationToken::new(),
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("HTTP {status} should fail"));

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "HTTP {status} must fail fast on attempt 1"
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains(expected_hint),
            "HTTP {status} error should contain `{expected_hint}`: {rendered}"
        );
    }
}

#[tokio::test]
async fn http_connect_fails_fast_on_tls_error_with_extra_ca_certs_hint() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local listener");
    let addr = listener.local_addr().expect("listener addr");
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_hook = Arc::clone(&accepts);

    let accept_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_hook.fetch_add(1, Ordering::SeqCst);
            // Write plain HTTP bytes to a TLS client to trigger an immediate rustls handshake
            // failure.
            _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            drop(stream);
        }
    });

    let cfg = HttpServerConfig {
        no_proxy: true,
        ..test_http_config(format!("https://{addr}/mcp"))
    };
    let policy = ReconnectPolicy {
        max_attempts: 3,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
    };
    let err = McpClient::connect_http_with_policy(
        "tls-srv",
        &cfg,
        Some(Duration::from_secs(5)),
        policy,
        None,
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("TLS handshake against plain TCP should fail");

    accept_task.abort();
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "TLS failure must fail fast without retrying"
    );
    let rendered = err.to_string();
    assert!(
        rendered.contains("extra_ca_certs"),
        "TLS error should mention `extra_ca_certs`: {rendered}"
    );
}
