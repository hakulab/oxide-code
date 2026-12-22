use std::any::TypeId;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rmcp::model::{ErrorCode, ErrorData};
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::{AuthRequiredError, InsufficientScopeError};
use tokio::net::TcpListener;

use super::*;

#[test]
fn reconnect_policy_doubles_backoff_and_clamps_retry_after() {
    let policy = ReconnectPolicy {
        max_attempts: 4,
        initial_backoff: Duration::from_millis(250),
        max_backoff: Duration::from_secs(2),
    };

    assert_eq!(policy.delay_for_retry(0, None), Duration::from_millis(250));
    assert_eq!(policy.delay_for_retry(1, None), Duration::from_millis(500));
    assert_eq!(policy.delay_for_retry(2, None), Duration::from_secs(1));
    assert_eq!(policy.delay_for_retry(3, None), Duration::from_secs(2));
    assert_eq!(policy.delay_for_retry(10, None), Duration::from_secs(2));

    assert_eq!(
        policy.delay_for_retry(0, Some(1)),
        Duration::from_secs(1),
        "Retry-After larger than computed backoff takes effect"
    );
    assert_eq!(
        policy.delay_for_retry(0, Some(30)),
        Duration::from_secs(2),
        "Retry-After is clamped to max_backoff"
    );
    assert_eq!(
        policy.delay_for_retry(1, Some(0)),
        Duration::from_millis(500),
        "computed backoff is preserved when Retry-After is smaller"
    );
}

#[tokio::test]
async fn retry_with_backoff_recovers_after_transient_failures_with_paused_time() {
    tokio::time::pause();
    let policy = ReconnectPolicy {
        max_attempts: 3,
        initial_backoff: Duration::from_millis(250),
        max_backoff: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();

    let attempts_ref = Arc::clone(&attempts);
    let value = retry_with_backoff(
        policy,
        None,
        &cancel,
        move |_idx| {
            let count = attempts_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                if count < 2 {
                    Err("transient")
                } else {
                    Ok("connected")
                }
            }
        },
        |_| RetryDecision::Retry {
            retry_after_secs: None,
        },
    )
    .await
    .expect("third attempt should succeed");

    assert_eq!(value, "connected");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(750) && elapsed <= Duration::from_millis(760),
        "expected ~750ms of backoff (250ms + 500ms), got {elapsed:?}"
    );
}

#[tokio::test]
async fn retry_with_backoff_short_circuits_when_backoff_would_exceed_deadline() {
    tokio::time::pause();
    let policy = ReconnectPolicy {
        max_attempts: 4,
        initial_backoff: Duration::from_millis(500),
        max_backoff: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_millis(400);
    let attempts = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();

    let attempts_ref = Arc::clone(&attempts);
    let outcome = retry_with_backoff(
        policy,
        Some(deadline),
        &cancel,
        move |_idx| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>("transient") }
        },
        |_| RetryDecision::Retry {
            retry_after_secs: None,
        },
    )
    .await;

    assert!(matches!(outcome, Err(RetryFailure::Exhausted("transient"))));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn retry_with_backoff_cancels_during_backoff_sleep() {
    tokio::time::pause();
    let policy = ReconnectPolicy {
        max_attempts: 3,
        initial_backoff: Duration::from_secs(5),
        max_backoff: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_clone.cancel();
    });

    let started = Instant::now();
    let outcome = retry_with_backoff(
        policy,
        None,
        &cancel,
        |_idx| async { Err::<(), _>("transient") },
        |_| RetryDecision::Retry {
            retry_after_secs: None,
        },
    )
    .await;
    canceller.await.expect("canceller task");

    assert!(matches!(outcome, Err(RetryFailure::Cancelled)));
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed <= Duration::from_millis(110),
        "expected cancellation after ~100ms, got {elapsed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn retry_with_backoff_handles_pre_cancelled_token_and_attempt_exhaustion() {
    let policy = ReconnectPolicy {
        max_attempts: 2,
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_secs(1),
    };

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let pre_cancel_attempts = Arc::new(AtomicUsize::new(0));
    let pre_cancel_attempts_ref = Arc::clone(&pre_cancel_attempts);
    let pre_cancel_res: Result<(), RetryFailure<&str>> = retry_with_backoff(
        policy,
        None,
        &cancelled,
        |_| {
            pre_cancel_attempts_ref.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        },
        |_| RetryDecision::FailFast,
    )
    .await;
    assert!(matches!(pre_cancel_res, Err(RetryFailure::Cancelled)));
    assert_eq!(pre_cancel_attempts.load(Ordering::SeqCst), 0);

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let exhausted_res: Result<(), RetryFailure<usize>> = retry_with_backoff(
        policy,
        None,
        &CancellationToken::new(),
        |idx| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            async move { Err(idx) }
        },
        |_| RetryDecision::Retry {
            retry_after_secs: None,
        },
    )
    .await;
    assert!(matches!(exhausted_res, Err(RetryFailure::Exhausted(1))));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn classify_mcp_error_distinguishes_transient_and_fail_fast_errors() {
    assert_eq!(
        classify_mcp_error(&McpError::Timeout {
            method: "initialize".to_owned(),
            timeout_ms: 1000,
            stderr_tail: None,
        }),
        RetryDecision::Retry {
            retry_after_secs: None
        }
    );

    let status_429 = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
        HttpStatusError::new(429, Some("2".to_owned())),
    ));
    assert_eq!(
        classify_mcp_error(&status_429),
        RetryDecision::Retry {
            retry_after_secs: Some(2)
        }
    );

    for status in [502, 503, 504] {
        let err = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
            HttpStatusError::new(status, None),
        ));
        assert_eq!(
            classify_mcp_error(&err),
            RetryDecision::Retry {
                retry_after_secs: None
            },
            "HTTP {status} should be retryable"
        );
    }

    let transient_cases = [
        init_transport_error(StreamableHttpError::<reqwest::Error>::UnexpectedEndOfStream),
        init_transport_error(StreamableHttpError::<reqwest::Error>::TransportChannelClosed),
        init_transport_error(StreamableHttpError::<reqwest::Error>::SessionExpired),
        init_transport_error(StreamableHttpError::<reqwest::Error>::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset by peer",
        ))),
        McpError::Initialize {
            source: Box::new(ClientInitializeError::ConnectionClosed("closed".to_owned())),
            stderr_tail: None,
            hint: None,
        },
        McpError::Service {
            source: Box::new(ServiceError::TransportClosed),
            hint: None,
        },
    ];
    for err in transient_cases {
        assert!(
            is_transient_mcp_error(&err),
            "expected transient classification for `{err}`"
        );
    }
}

#[test]
fn classify_mcp_error_marks_permanent_and_auth_failures_fail_fast() {
    for status in [400, 401, 403, 404, 500] {
        let err = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
            HttpStatusError::new(status, None),
        ));
        assert_eq!(
            classify_mcp_error(&err),
            RetryDecision::FailFast,
            "HTTP {status} should fail fast"
        );
    }

    let fail_fast_cases = [
        init_transport_error(StreamableHttpError::<reqwest::Error>::AuthRequired(
            AuthRequiredError::new("Bearer realm=\"mcp\"".to_owned()),
        )),
        init_transport_error(StreamableHttpError::<reqwest::Error>::InsufficientScope(
            InsufficientScopeError::new("Bearer scope=\"read\"".to_owned(), None),
        )),
        init_transport_error(
            StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(Cow::Borrowed(
                "HTTP 404 Not Found: missing",
            )),
        ),
        init_transport_error(StreamableHttpError::<reqwest::Error>::Io(io::Error::other(
            "invalid peer certificate: UnknownIssuer",
        ))),
        McpError::Initialize {
            source: Box::new(ClientInitializeError::JsonRpcError(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "bad params",
                None,
            ))),
            stderr_tail: None,
            hint: None,
        },
        McpError::PaginationLimitExceeded {
            server: "docs".to_owned(),
            method: "tools/list",
            max_pages: 64,
        },
        McpError::PaginationCycle {
            server: "docs".to_owned(),
            method: "tools/list",
            cursor: "c1".to_owned(),
            page: 2,
        },
        McpError::Cancelled,
    ];
    for err in fail_fast_cases {
        assert!(
            !is_transient_mcp_error(&err),
            "expected fail-fast classification for `{err}`"
        );
    }
}

#[tokio::test]
async fn reqwest_url_substrings_do_not_trigger_false_tls_or_proxy_classification() {
    // Bind and immediately drop a local listener so a request to a URL containing `tls`,
    // `proxy`, and `407` fails with connection refused.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);

    let url = format!("http://127.0.0.1:{port}/tls-proxy-407/mcp");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build client");
    let reqwest_err = client
        .post(&url)
        .send()
        .await
        .expect_err("closed port should fail");

    let mcp_err = init_transport_error(StreamableHttpError::Client(reqwest_err));
    assert!(
        is_transient_mcp_error(&mcp_err),
        "connection refused to URL containing tls/proxy/407 must remain transient"
    );
    let hint = http_diagnostic_hint(&mcp_err, "edge", false).expect("transient hint");
    assert!(
        hint.contains("/mcp reconnect edge"),
        "expected reconnect hint instead of TLS/proxy hint: {hint}"
    );
    assert!(!hint.contains("extra_ca_certs"));
    assert!(!hint.contains("no_proxy"));
}

#[test]
fn http_diagnostic_hint_produces_actionable_guidance_without_semicolons() {
    let tls_err = init_transport_error(StreamableHttpError::<reqwest::Error>::Io(
        io::Error::other("invalid peer certificate: UnknownIssuer"),
    ));
    let tls_without_ca =
        http_diagnostic_hint(&tls_err, "corp", false).expect("tls hint without ca");
    assert!(tls_without_ca.contains("extra_ca_certs"));
    assert!(tls_without_ca.contains("Configure"));
    let tls_with_ca = http_diagnostic_hint(&tls_err, "corp", true).expect("tls hint with ca");
    assert!(tls_with_ca.contains("extra_ca_certs"));
    assert!(tls_with_ca.contains("Verify"));
    assert_ne!(tls_without_ca, tls_with_ca);

    let proxy_err = init_transport_error(StreamableHttpError::<reqwest::Error>::Io(
        io::Error::other("proxy connect failed"),
    ));
    let proxy_hint = http_diagnostic_hint(&proxy_err, "corp", false).expect("proxy hint");
    assert!(proxy_hint.contains("no_proxy = true"));
    assert!(proxy_hint.contains("HTTP_PROXY"));
    assert!(proxy_hint.contains("HTTPS_PROXY"));

    let auth_err = init_transport_error(StreamableHttpError::<reqwest::Error>::AuthRequired(
        AuthRequiredError::new("Bearer".to_owned()),
    ));
    let auth_hint = http_diagnostic_hint(&auth_err, "corp", false).expect("auth hint");
    assert!(auth_hint.contains("headers"));
    assert!(auth_hint.contains("header_files"));
    assert!(auth_hint.contains("bearer_token_file"));
    assert!(auth_hint.contains("auth_command"));

    let not_found_err = init_transport_error(
        StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(Cow::Borrowed(
            "HTTP 404 Not Found: missing",
        )),
    );
    let not_found_hint = http_diagnostic_hint(&not_found_err, "corp", false).expect("404 hint");
    assert!(not_found_hint.contains("url"));

    let transient_err = init_transport_error(StreamableHttpError::<reqwest::Error>::HttpStatus(
        HttpStatusError::new(503, None),
    ));
    let transient_hint =
        http_diagnostic_hint(&transient_err, "corp", false).expect("transient hint");
    assert!(transient_hint.contains("/mcp reconnect corp"));

    for hint in [
        tls_without_ca,
        tls_with_ca,
        proxy_hint,
        auth_hint,
        not_found_hint,
        transient_hint,
    ] {
        assert!(!hint.contains(';'), "hint must not contain `;`: {hint}");
        assert!(!hint.contains('—'), "hint must not contain `—`: {hint}");
        assert!(!hint.contains("--"), "hint must not contain `--`: {hint}");
    }
}

#[test]
fn classify_and_inspect_worker_quit_errors() {
    assert_error_classification_cases(vec![
        (
            "worker_fatal_503",
            init_dyn_error(WorkerQuitReason::Fatal {
                error: StreamableHttpError::<reqwest::Error>::HttpStatus(HttpStatusError::new(
                    503, None,
                )),
                context: Cow::Borrowed("worker"),
            }),
            RetryDecision::Retry {
                retry_after_secs: None,
            },
            Some("/mcp reconnect edge"),
        ),
        (
            "worker_fatal_401",
            init_dyn_error(WorkerQuitReason::Fatal {
                error: StreamableHttpError::<reqwest::Error>::AuthRequired(AuthRequiredError::new(
                    "Bearer".to_owned(),
                )),
                context: Cow::Borrowed("worker"),
            }),
            RetryDecision::FailFast,
            Some("Authentication failed"),
        ),
        (
            "worker_transport_closed",
            init_dyn_error(
                WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::TransportClosed,
            ),
            RetryDecision::Retry {
                retry_after_secs: None,
            },
            Some("/mcp reconnect edge"),
        ),
        (
            "worker_idle_timeout",
            init_dyn_error(
                WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::IdleTimeout(
                    Duration::from_secs(30),
                ),
            ),
            RetryDecision::Retry {
                retry_after_secs: None,
            },
            Some("/mcp reconnect edge"),
        ),
        (
            "worker_cancelled",
            init_dyn_error(WorkerQuitReason::<StreamableHttpError<reqwest::Error>>::Cancelled),
            RetryDecision::FailFast,
            None,
        ),
    ]);
}

#[test]
fn classify_and_inspect_dyn_status_io_and_fallback_errors() {
    assert_error_classification_cases(vec![
        (
            "bare_http_status_407_proxy",
            init_dyn_error(HttpStatusError::new(407, None)),
            RetryDecision::FailFast,
            Some("HTTP proxy connection failed"),
        ),
        (
            "bare_http_status_429_retry_after",
            init_dyn_error(HttpStatusError::new(429, Some("3".to_owned()))),
            RetryDecision::Retry {
                retry_after_secs: Some(3),
            },
            Some("/mcp reconnect edge"),
        ),
        (
            "bare_io_permission_denied",
            init_dyn_error(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            RetryDecision::FailFast,
            None,
        ),
        (
            "bare_io_tls_message",
            init_dyn_error(io::Error::other("unknown ca certificate")),
            RetryDecision::FailFast,
            Some("extra_ca_certs"),
        ),
        (
            "legacy_fallback_failed_recurses",
            McpError::Initialize {
                source: Box::new(ClientInitializeError::LegacyFallbackFailed {
                    discover: Box::new(ClientInitializeError::Cancelled),
                    fallback: Box::new(ClientInitializeError::TransportError {
                        error: DynamicTransportError::from_parts(
                            "streamable-http",
                            TypeId::of::<HttpStatusError>(),
                            Box::new(HttpStatusError::new(404, None)),
                        ),
                        context: Cow::Borrowed("fallback"),
                    }),
                }),
                stderr_tail: None,
                hint: None,
            },
            RetryDecision::FailFast,
            Some("Verify the MCP Streamable HTTP `url`"),
        ),
        (
            "service_other_fail_fast_no_hint",
            McpError::Service {
                source: Box::new(ServiceError::McpError(ErrorData::internal_error(
                    "boom", None,
                ))),
                hint: None,
            },
            RetryDecision::FailFast,
            None,
        ),
    ]);
}

#[tokio::test]
async fn classify_and_inspect_direct_http_reqwest_errors() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/transient"))
        .respond_with(wiremock::ResponseTemplate::new(503))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::path("/missing"))
        .respond_with(wiremock::ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build client");

    let err_503 = McpError::Http(
        client
            .get(format!("{}/transient", server.uri()))
            .send()
            .await
            .expect("503 response")
            .error_for_status()
            .expect_err("503 error"),
    );
    assert_eq!(
        classify_mcp_error(&err_503),
        RetryDecision::Retry {
            retry_after_secs: None
        }
    );
    assert!(
        http_diagnostic_hint(&err_503, "edge", false)
            .as_deref()
            .is_some_and(|h| h.contains("/mcp reconnect edge"))
    );

    let err_404 = McpError::Http(
        client
            .get(format!("{}/missing", server.uri()))
            .send()
            .await
            .expect("404 response")
            .error_for_status()
            .expect_err("404 error"),
    );
    assert_eq!(classify_mcp_error(&err_404), RetryDecision::FailFast);
    assert!(
        http_diagnostic_hint(&err_404, "edge", false)
            .as_deref()
            .is_some_and(|h| h.contains("Verify the MCP Streamable HTTP `url`"))
    );
}

fn init_transport_error(err: StreamableHttpError<reqwest::Error>) -> McpError {
    McpError::Initialize {
        source: Box::new(ClientInitializeError::TransportError {
            error: DynamicTransportError::from_parts(
                "streamable-http",
                TypeId::of::<StreamableHttpError<reqwest::Error>>(),
                Box::new(err),
            ),
            context: Cow::Borrowed("send initialize request"),
        }),
        stderr_tail: None,
        hint: None,
    }
}

fn init_dyn_error<E: StdError + Send + Sync + 'static>(err: E) -> McpError {
    McpError::Initialize {
        source: Box::new(ClientInitializeError::TransportError {
            error: DynamicTransportError::from_parts(
                "streamable-http",
                TypeId::of::<E>(),
                Box::new(err),
            ),
            context: Cow::Borrowed("send initialize request"),
        }),
        stderr_tail: None,
        hint: None,
    }
}

fn assert_error_classification_cases(cases: Vec<(&str, McpError, RetryDecision, Option<&str>)>) {
    for (label, err, expected_decision, expected_hint) in cases {
        assert_eq!(classify_mcp_error(&err), expected_decision, "{label}");
        let hint = http_diagnostic_hint(&err, "edge", false);
        match expected_hint {
            Some(needle) => assert!(
                hint.as_deref().is_some_and(|h| h.contains(needle)),
                "{label}: expected hint containing `{needle}`, got {hint:?}"
            ),
            None => assert_eq!(hint, None, "{label}: expected no hint"),
        }
    }
}
