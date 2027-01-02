use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use indoc::indoc;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::json;
use sse_stream::Error as SseError;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, Request as WiremockRequest, Respond, ResponseTemplate};

use super::auth::{read_counter, resolve_with_env_fallback};
use super::{
    AuthPluginRegistry, ClientError, MAX_ERROR_BODY_BYTES, MAX_RETRY_AFTER_DELAY, MAX_RETRY_DELAY,
    MAX_SSE_EVENT_BYTES, MAX_SSE_LINE_BYTES, Request, ResponseEvent, SseParser, StopReason, Usage,
    build_http_client, build_wire, build_wire_with_auth, collect_sse_chunks, format_http_error,
    map_sse_error, normalize_media_type, parse_retry_after, retry_backoff_policy, retry_delay,
    send_with_retry, sse_event_stream_from_bytes,
};
use crate::catalog::ModelCatalog;
use crate::config::{ConfigError, ModelConfig, ProviderConfig, ProviderWire, ProviderWireHints};
use crate::message::Message;
use crate::plugin::{
    AUTH_REQUIRED_ERROR_CODE, AuthResolveParams, AuthResolveResult, METHOD_AUTH_RESOLVE,
    PluginCapabilities, PluginManifest, RpcError,
};
use crate::subagent::{
    ConfigModelResolver, ModelResolution, ModelResolver as _, ResolvedModelTarget,
};
use crate::test_support::{
    ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, fixture_script, test_provider_config,
};

const TEST_CA_PEM: &str = indoc! {"
    -----BEGIN CERTIFICATE-----
    MIICETCCAbgCCQDJdUS14m8bWjAKBggqhkjOPQQDAjAXMRUwEwYDVQQDDAx0ZXN0
    LmludmFsaWQwHhcNMjYxMTMwMDk1MjAwWhcNMjYxMjAxMDk1MjAwWjAXMRUwEwYD
    VQQDDAx0ZXN0LmludmFsaWQwggFLMIIBAwYHKoZIzj0CATCB9wIBATAsBgcqhkjO
    PQEBAiEA/////wAAAAEAAAAAAAAAAAAAAAD///////////////8wWwQg/////wAA
    AAEAAAAAAAAAAAAAAAD///////////////wEIFrGNdiqOpPns+u9VXaYhrxlHQaw
    zFOw9jvOPD4n0mBLAxUAxJ02CIbnBJNqZnjhE50mt4GffpAEQQRrF9Hy4SxCR/i8
    5uVjpEDydwN9gS3rM6D0oTlF2JjClk/jQuL+Gn+bjufrSnwPnhYrzjNXazFezsu2
    QGg3v1H1AiEA/////wAAAAD//////////7zm+q2nF56E87nKwvxjJVECAQEDQgAE
    OvYM8OnZvwd3wGiHPbeXH1jGSl0BT/el4chhb37QqULW6cRcFXLu39F7Oi7nKatr
    po6nxG+RLOo2OTfMojPjvzAKBggqhkjOPQQDAgNHADBEAiAZv9lEi8cEU7HwyPKU
    dKd6+x5RFdCAUF0uIIyrVQxyxQIgKORyLumyytOzXJGaeF1A36OjB5pON7CIWxdm
    Gbktu40=
    -----END CERTIFICATE-----
"};

struct SequenceResponder {
    responses: Vec<ResponseTemplate>,
    calls: Arc<AtomicUsize>,
}

impl Respond for SequenceResponder {
    fn respond(&self, _request: &WiremockRequest) -> ResponseTemplate {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses
            .get(idx)
            .or_else(|| self.responses.last())
            .cloned()
            .unwrap_or_else(|| ResponseTemplate::new(500))
    }
}

#[derive(Default)]
struct RecordingParser {
    payloads: Vec<String>,
    eof_called: bool,
}

impl SseParser for RecordingParser {
    const PROVIDER: &'static str = "test";
    type Event = ();

    fn on_data(
        &mut self,
        _event_name: Option<&str>,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        self.payloads.push(payload.to_owned());
        pending.push_back(Ok(ResponseEvent::TextDelta(payload.to_owned())));
    }

    fn on_event(
        &mut self,
        _event_name: Option<&str>,
        _event: Self::Event,
        _pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        self.eof_called = true;
        pending.push_back(Ok(ResponseEvent::Done(StopReason::EndTurn)));
    }
}

#[test]
fn usage_add_assign_saturates_on_overflow() {
    let mut usage = Usage {
        input_tokens: u64::MAX - 5,
        output_tokens: u64::MAX - 1,
        cache_read_tokens: u64::MAX - 2,
        cache_write_tokens: u64::MAX - 3,
        reasoning_tokens: u64::MAX - 4,
    };
    usage += Usage {
        input_tokens: 100,
        output_tokens: 100,
        cache_read_tokens: 100,
        cache_write_tokens: 100,
        reasoning_tokens: 100,
    };
    assert_eq!(usage.input_tokens, u64::MAX);
    assert_eq!(usage.output_tokens, u64::MAX);
    assert_eq!(usage.cache_read_tokens, u64::MAX);
    assert_eq!(usage.cache_write_tokens, u64::MAX);
    assert_eq!(usage.reasoning_tokens, u64::MAX);
}

#[test]
fn build_http_client_validates_extra_ca_certs() {
    let mut valid_file = tempfile::NamedTempFile::new().expect("create temp pem");
    valid_file
        .write_all(TEST_CA_PEM.as_bytes())
        .expect("write pem");

    let mut invalid_file = tempfile::NamedTempFile::new().expect("create temp pem");
    invalid_file
        .write_all(
            indoc! {"
                -----BEGIN CERTIFICATE-----
                !!!not-base64!!!
                -----END CERTIFICATE-----
            "}
            .as_bytes(),
        )
        .expect("write invalid pem");

    let empty_file = tempfile::NamedTempFile::new().expect("create temp pem");

    let cases = [
        ("valid pem", valid_file.path().to_path_buf(), true),
        (
            "missing file",
            PathBuf::from("/nonexistent/path/to/ca.pem"),
            false,
        ),
        ("invalid pem", invalid_file.path().to_path_buf(), false),
        ("empty pem", empty_file.path().to_path_buf(), false),
    ];

    for (label, cert_path, expect_ok) in cases {
        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.extra_ca_certs.push(cert_path);
        cfg.no_proxy = true;

        let result = build_http_client(&cfg);
        if expect_ok {
            result.unwrap_or_else(|e| panic!("case `{label}` expected Ok, got {e:?}"));
        } else {
            assert!(
                matches!(result, Err(ClientError::CaCert { .. })),
                "case `{label}` expected CaCert error"
            );
        }
    }
}

#[test]
fn build_http_client_errors_on_invalid_extra_headers() {
    let mut bad_name = test_provider_config(ProviderWire::Google);
    bad_name
        .extra_headers
        .insert("Invalid Header Name".into(), "ok".into());
    let err = build_http_client(&bad_name).expect_err("invalid header name must fail");
    assert!(matches!(err, ClientError::InvalidHeader { .. }));

    let mut bad_value = test_provider_config(ProviderWire::Google);
    bad_value
        .extra_headers
        .insert("X-Test".into(), "line1\r\nline2".into());
    let err = build_http_client(&bad_value).expect_err("invalid header value must fail");
    assert!(matches!(err, ClientError::InvalidHeader { .. }));
}

#[tokio::test]
async fn build_http_client_follows_same_origin_307_and_308_and_stops_on_302() {
    let server = MockServer::start().await;
    let payload = json!({ "ping": true });
    for status in [307u16, 308] {
        Mock::given(path(format!("/start-{status}")))
            .respond_with(ResponseTemplate::new(status).insert_header("location", "/end"))
            .mount(&server)
            .await;
    }
    Mock::given(path("/start-302"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/end"))
        .mount(&server)
        .await;
    Mock::given(path("/end"))
        .and(method("POST"))
        .and(header("x-api-key", "test-key"))
        .and(body_json(&payload))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    let http = build_http_client(&ProviderConfig {
        no_proxy: true,
        ..test_provider_config(ProviderWire::Anthropic)
    })
    .unwrap();

    for status in [307u16, 308] {
        let followed = http
            .post(format!("{}/start-{status}", server.uri()))
            .header("x-api-key", "test-key")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(followed.status(), 200, "HTTP {status} should be followed");
    }
    let stopped = http
        .post(format!("{}/start-302", server.uri()))
        .header("x-api-key", "test-key")
        .json(&payload)
        .send()
        .await
        .unwrap();

    assert_eq!(stopped.status(), 302);
}

#[tokio::test]
async fn build_http_client_routes_requests_through_proxy_url_and_proxy_url_file() {
    for via_file in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let n = socket.read(&mut req_buf).await.unwrap();
            let request_head = String::from_utf8_lossy(&req_buf[..n]).into_owned();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied",
                )
                .await
                .unwrap();
            _ = socket.shutdown().await;
            request_head
        });

        let proxy_url = format!("http://{proxy_addr}");
        let mut temp_file = None;
        let cfg = if via_file {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), format!("  {proxy_url}\n")).unwrap();
            let path = file.path().to_path_buf();
            temp_file = Some(file);
            ProviderConfig {
                proxy_url_file: Some(path),
                ..test_provider_config(ProviderWire::OpenAi)
            }
        } else {
            ProviderConfig {
                proxy_url: Some(proxy_url),
                ..test_provider_config(ProviderWire::OpenAi)
            }
        };

        let http = build_http_client(&cfg).expect("build proxied HTTP client");
        let response = http
            .get("http://proxied-target.example.invalid/v1/models")
            .send()
            .await
            .expect("send request via local proxy");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "proxied");

        let request_head = proxy_task.await.unwrap();
        assert!(
            request_head.starts_with("GET http://proxied-target.example.invalid/v1/models HTTP/"),
            "expected absolute-URI HTTP proxy request, got: {request_head}"
        );
        drop(temp_file);
    }
}

#[test]
fn build_http_client_rejects_conflicting_or_malformed_proxy_without_leaking_credentials() {
    let conflict = ProviderConfig {
        no_proxy: true,
        proxy_url: Some("http://proxy.example.invalid:8080".into()),
        ..test_provider_config(ProviderWire::OpenAi)
    };
    let conflict_err = build_http_client(&conflict).expect_err("no_proxy + proxy_url must fail");
    assert!(matches!(
        conflict_err,
        ClientError::Config(ConfigError::ProxyConfig(_))
    ));

    let malformed = ProviderConfig {
        proxy_url: Some("http://user:proxy-canary-secret@:invalid-port".into()),
        ..test_provider_config(ProviderWire::OpenAi)
    };
    let malformed_err = build_http_client(&malformed).expect_err("malformed proxy_url must fail");
    let rendered = format!("{malformed_err} / {malformed_err:?}");
    assert!(matches!(
        malformed_err,
        ClientError::Config(ConfigError::ProxyConfig(_))
    ));
    assert!(
        !rendered.contains("proxy-canary-secret"),
        "malformed proxy error leaked credentials: {rendered}"
    );
}

#[tokio::test]
async fn resolve_with_env_fallback_uses_config_and_returns_none_when_unset() {
    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.api_key = Some("config-secret".into());
    let (resolved, from_auth_command) = resolve_with_env_fallback(&cfg, || Some("env-key".into()))
        .await
        .unwrap()
        .expect("config api_key should resolve");
    assert_eq!(resolved.token.as_deref(), Some("config-secret"));
    assert!(!from_auth_command);

    cfg.api_key = None;
    let missing = resolve_with_env_fallback(&cfg, || None).await.unwrap();
    assert_eq!(missing, None);
}

#[test]
fn normalize_media_type_handles_case_parameters_and_invalid_inputs() {
    let cases = [
        ("Image/PNG", Some("image/png")),
        (" application/pdf ; name=spec.pdf ", Some("application/pdf")),
        ("image/", None),
        ("audio/", None),
        ("video/", None),
        ("/png", None),
        ("image", None),
        ("image/png/extra", None),
        ("", None),
    ];

    for (raw, expected) in cases {
        assert_eq!(
            normalize_media_type(raw).as_deref(),
            expected,
            "input: {raw:?}"
        );
    }
}

#[tokio::test]
async fn sse_event_stream_handles_crlf_empty_done_and_eof() {
    let raw = indoc! {"

        : comment
        data:

        data: [DONE]

        data: first

        data: second

    "}
    .replace('\n', "\r\n");
    let bytes = stream::iter([Ok::<_, ClientError>(raw.into_bytes())]);
    let mut events = sse_event_stream_from_bytes(bytes, RecordingParser::default());

    let mut collected = Vec::new();
    while let Some(item) = events.next().await {
        collected.push(item.expect("valid SSE event"));
    }

    assert_eq!(
        collected,
        vec![
            ResponseEvent::TextDelta("first".into()),
            ResponseEvent::TextDelta("second".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn sse_event_stream_handles_split_utf8_across_chunks() {
    let payload = indoc! {"
        data: 你好

    "};
    let bytes = payload.as_bytes();
    // Split right in the middle of the multi-byte UTF-8 character '你'.
    let split_at = payload.find('你').unwrap() + 1;
    let chunks = vec![bytes[..split_at].to_vec(), bytes[split_at..].to_vec()];

    let events: Vec<ResponseEvent> = collect_sse_chunks(chunks, RecordingParser::default())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("你好".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn sse_event_stream_reports_invalid_utf8_and_line_overflow() {
    let mut complete_buf = vec![b'a'; MAX_SSE_LINE_BYTES + 1];
    complete_buf.push(b'\n');

    let cases = [
        (
            "invalid utf-8",
            b"data: \xff\xfe\n".to_vec(),
            "invalid UTF-8",
            true,
        ),
        ("complete line overflow", complete_buf, "byte limit", true),
        (
            "unterminated buffer overflow",
            vec![b'b'; MAX_SSE_LINE_BYTES + 1],
            "byte limit",
            true,
        ),
    ];

    for (name, buf, expected_msg, expect_eof_after) in cases {
        let mut s = sse_event_stream_from_bytes(
            stream::iter([Ok::<_, ClientError>(buf)]),
            RecordingParser::default(),
        );
        assert!(
            matches!(
                s.next().await,
                Some(Err(ClientError::StreamParse(msg))) if msg.contains(expected_msg)
            ),
            "{name}: expected StreamParse containing {expected_msg:?}"
        );
        if expect_eof_after {
            assert!(s.next().await.is_none(), "{name}: expected stream to end");
        }
    }
}

#[tokio::test]
async fn sse_event_stream_resets_the_byte_limit_between_events() {
    let payload = "a".repeat(MAX_SSE_EVENT_BYTES / 4 + 1);
    let event = format!("data: {payload}\r\ndata: {payload}\r\n\r\n").into_bytes();

    let events = collect_sse_chunks(vec![event.clone(), event], RecordingParser::default()).await;

    let expected = format!("{payload}\n{payload}");
    assert!(matches!(
        events.as_slice(),
        [
            Ok(ResponseEvent::TextDelta(first)),
            Ok(ResponseEvent::TextDelta(second)),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ] if first == &expected && second == &expected
    ));
}

#[tokio::test]
async fn sse_event_stream_limits_multiline_events_across_chunks() {
    let payload = "a".repeat(MAX_SSE_EVENT_BYTES / 3 + 1);
    for end in ["", "\r"] {
        let line = format!("data: {payload}{end}").into_bytes();
        let chunks = [
            line.clone(),
            b"\n".to_vec(),
            line.clone(),
            b"\n".to_vec(),
            line,
        ];

        let events = collect_sse_chunks(chunks.into(), RecordingParser::default()).await;

        assert!(
            matches!(
                events.as_slice(),
                [Err(ClientError::StreamParse(msg))] if msg.contains("SSE event exceeded")
            ),
            "expected event overflow with {end:?} before LF"
        );
    }
}

#[test]
fn map_sse_error_maps_body_utf8_and_parse_errors() {
    let client_err = map_sse_error(SseError::Body(Box::new(ClientError::StreamParse(
        "line limit".into(),
    ))));
    assert!(matches!(
        client_err,
        ClientError::StreamParse(msg) if msg == "line limit"
    ));

    let body_err = map_sse_error(SseError::Body(Box::new(io::Error::other("broken pipe"))));
    assert!(matches!(
        body_err,
        ClientError::StreamParse(msg) if msg.contains("SSE body error: broken pipe")
    ));

    let invalid_utf8 = vec![0xff];
    let utf8_err = map_sse_error(SseError::Utf8Parse(
        std::str::from_utf8(&invalid_utf8).unwrap_err(),
    ));
    assert!(matches!(
        utf8_err,
        ClientError::StreamParse(msg) if msg.contains("invalid UTF-8 in SSE stream:")
    ));

    let parse_err = map_sse_error(SseError::UnknownField);
    assert!(matches!(
        parse_err,
        ClientError::StreamParse(msg) if msg.contains("SSE parse error:")
    ));
}

#[test]
fn parse_retry_after_and_retry_delay_compute_backoff() {
    let mut headers = HeaderMap::new();
    assert_eq!(parse_retry_after(&headers), None);

    headers.insert(RETRY_AFTER, HeaderValue::from_static(" 2 "));
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(2)));

    headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-number"));
    assert_eq!(parse_retry_after(&headers), None);

    let policy = retry_backoff_policy(1_000);
    assert_eq!(policy.base, Duration::from_secs(1));
    assert_eq!(policy.max, MAX_RETRY_DELAY);
    assert_eq!(policy.max_retry_after, Some(MAX_RETRY_AFTER_DELAY));
    assert!(policy.jitter);

    let jittered = retry_delay(1_000, 1, None);
    assert!(
        (Duration::from_millis(1_500)..=Duration::from_millis(2_500)).contains(&jittered),
        "jittered delay {jittered:?} out of expected ±25% range"
    );
}

#[tokio::test]
async fn send_with_retry_status_matrix() {
    let cases = [
        (
            "retries transient 429, 503, and 529 until success",
            4,
            vec![
                ResponseTemplate::new(429).insert_header("retry-after", "0"),
                ResponseTemplate::new(503),
                ResponseTemplate::new(529),
                ResponseTemplate::new(200).set_body_string("ok"),
            ],
            Ok((200, "ok")),
            4,
        ),
        (
            "does not retry non-retryable 400",
            3,
            vec![ResponseTemplate::new(400).set_body_string("bad")],
            Err((400, "bad")),
            1,
        ),
        (
            "does not retry non-retryable 401",
            3,
            vec![ResponseTemplate::new(401).set_body_string("bad")],
            Err((401, "bad")),
            1,
        ),
        (
            "returns error when retries exhausted",
            2,
            vec![ResponseTemplate::new(503).set_body_string("unavailable")],
            Err((503, "unavailable")),
            3,
        ),
    ];

    for (label, max_retries, responses, expected, expected_calls) in cases {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses,
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.max_retries = Some(max_retries);
        cfg.retry_base_delay_ms = Some(1);
        let http = build_http_client(&cfg).unwrap();

        let result = send_with_retry(&cfg, || http.post(server.uri())).await;
        match expected {
            Ok((status, body)) => {
                let response = result.unwrap_or_else(|e| panic!("case `{label}`: {e:?}"));
                assert_eq!(response.status(), status, "case `{label}`");
                assert_eq!(response.text().await.unwrap(), body, "case `{label}`");
            }
            Err((status, body)) => {
                let err = result.expect_err(&format!("case `{label}` should fail"));
                assert!(
                    matches!(
                        err,
                        ClientError::HttpStatus { status: code, body: ref text }
                            if code == status && text == body
                    ),
                    "case `{label}`: got {err:?}"
                );
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            expected_calls,
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn send_with_retry_truncates_oversized_http_error_body() {
    let server = MockServer::start().await;
    let prefix = "x".repeat(MAX_ERROR_BODY_BYTES);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string(format!("{prefix}overflow")))
        .mount(&server)
        .await;
    let cfg = ProviderConfig {
        no_proxy: true,
        ..test_provider_config(ProviderWire::Google)
    };
    let http = build_http_client(&cfg).unwrap();

    let result = send_with_retry(&cfg, || http.post(server.uri())).await;

    assert!(matches!(
        result,
        Err(ClientError::HttpStatus { status: 400, body })
            if body == format!("{prefix}\n[truncated]")
    ));
}

#[tokio::test]
async fn send_with_retry_handles_chunked_error_body_boundary() {
    let prefix = "x".repeat(MAX_ERROR_BODY_BYTES);
    let cases = [
        ("exact limit chunked", vec![prefix.clone()], prefix.clone()),
        (
            "overflow after exact limit chunk",
            vec![prefix.clone(), "overflow".into()],
            format!("{prefix}\n[truncated]"),
        ),
    ];

    for (label, chunks, expected_body) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            _ = socket.read(&mut req_buf).await;
            let mut raw = String::from(
                "HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for chunk in chunks {
                _ = write!(raw, "{:x}\r\n{chunk}\r\n", chunk.len());
            }
            raw.push_str("0\r\n\r\n");
            socket.write_all(raw.as_bytes()).await.unwrap();
            _ = socket.shutdown().await;
        });

        let cfg = ProviderConfig {
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::Google)
        };
        let http = build_http_client(&cfg).unwrap();

        let result = send_with_retry(&cfg, || http.post(format!("http://{addr}/"))).await;
        server_task.await.unwrap();

        assert!(
            matches!(
                result,
                Err(ClientError::HttpStatus { status: 400, body }) if body == expected_body
            ),
            "case `{label}` failed"
        );
    }
}

#[tokio::test]
async fn send_with_retry_triggers_timeout_cleanly() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .respond_with(SequenceResponder {
            responses: vec![ResponseTemplate::new(200).set_delay(Duration::from_millis(500))],
            calls: Arc::clone(&calls),
        })
        .mount(&server)
        .await;

    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.timeout_ms = Some(100);
    cfg.max_retries = Some(1);
    cfg.retry_base_delay_ms = Some(1);
    let http = build_http_client(&cfg).unwrap();

    let err = send_with_retry(&cfg, || http.post(server.uri()))
        .await
        .expect_err("request exceeding timeout_ms must time out");
    assert!(matches!(err, ClientError::Http { ref source, .. } if source.is_timeout()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[derive(Clone, Copy)]
struct WireFixture {
    wire: ProviderWire,
    cmd_auth_header: &'static str,
    cmd_bearer: bool,
    key_auth_header: &'static str,
    key_bearer: bool,
    sse_ok: &'static str,
}

impl WireFixture {
    fn base_url(self, server_uri: &str) -> String {
        match self.wire {
            ProviderWire::OpenAi => format!("{server_uri}/v1"),
            ProviderWire::Anthropic => server_uri.to_owned(),
            ProviderWire::Google => format!("{server_uri}/v1beta"),
        }
    }

    fn format_token(token: &str, bearer: bool) -> String {
        if bearer {
            format!("Bearer {token}")
        } else {
            token.to_owned()
        }
    }
}

const WIRE_FIXTURES: [WireFixture; 3] = [
    WireFixture {
        wire: ProviderWire::OpenAi,
        cmd_auth_header: "authorization",
        cmd_bearer: true,
        key_auth_header: "authorization",
        key_bearer: true,
        sse_ok: indoc! {r#"
            event: response.output_text.delta
            data: {"type":"response.output_text.delta","delta":"ok"}

            event: response.completed
            data: {"type":"response.completed","response":{}}

        "#},
    },
    WireFixture {
        wire: ProviderWire::Anthropic,
        cmd_auth_header: "x-api-key",
        cmd_bearer: false,
        key_auth_header: "x-api-key",
        key_bearer: false,
        sse_ok: indoc! {r#"
            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}

            event: message_stop
            data: {"type":"message_stop"}

        "#},
    },
    WireFixture {
        wire: ProviderWire::Google,
        cmd_auth_header: "authorization",
        cmd_bearer: true,
        key_auth_header: "x-goog-api-key",
        key_bearer: false,
        sse_ok: indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

        "#},
    },
];

fn sample_request() -> Request {
    Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    }
}

fn auth_counter_config(
    fixture: WireFixture,
    server_uri: &str,
    counter_file: &Path,
    extra_headers: BTreeMap<String, String>,
) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(fixture.base_url(server_uri)),
        auth_command: Some(vec![
            "sh".into(),
            fixture_script("auth_counter.sh")
                .to_string_lossy()
                .into_owned(),
            counter_file.to_string_lossy().into_owned(),
        ]),
        extra_headers,
        no_proxy: true,
        max_retries: Some(0),
        ..test_provider_config(fixture.wire)
    }
}

#[tokio::test]
async fn cross_origin_redirects_stop_before_forwarding_authenticated_requests() {
    for fixture in WIRE_FIXTURES {
        for status in [307u16, 308] {
            let origin = MockServer::start().await;
            let target = MockServer::start().await;
            let key = WireFixture::format_token("test-key", fixture.key_bearer);
            Mock::given(method("POST"))
                .and(header(fixture.key_auth_header, key))
                .respond_with(ResponseTemplate::new(status).insert_header("location", target.uri()))
                .expect(1)
                .mount(&origin)
                .await;
            let wire = build_wire(ProviderConfig {
                base_url: Some(fixture.base_url(&origin.uri())),
                api_key: Some("test-key".into()),
                no_proxy: true,
                ..test_provider_config(fixture.wire)
            })
            .unwrap();

            let result = wire.stream(sample_request()).await;

            assert!(
                target.received_requests().await.unwrap().is_empty(),
                "{:?} forwarded a request after HTTP {status}",
                fixture.wire
            );
            assert!(
                matches!(
                    result,
                    Err(ClientError::HttpStatus { status: code, .. }) if code == status
                ),
                "{:?} should report HTTP {status}",
                fixture.wire
            );
        }
    }
}

#[tokio::test]
async fn json_auth_command_injects_headers_and_caches_across_streams() {
    for fixture in WIRE_FIXTURES {
        let wire_kind = fixture.wire;
        let server = MockServer::start().await;
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");

        let mut mock = Mock::given(method("POST"))
            .and(header(
                fixture.cmd_auth_header,
                WireFixture::format_token("tok-1", fixture.cmd_bearer),
            ))
            .and(header("x-tenant", "tenant-1"))
            .and(header("x-override", "from-cred"))
            .and(header("x-static", "from-extra"))
            .and(header("x-attempt", "1"));
        if wire_kind == ProviderWire::Anthropic {
            mock = mock.and(header("anthropic-version", "2099-01-01"));
        }
        mock.respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(fixture.sse_ok),
        )
        .expect(2)
        .mount(&server)
        .await;

        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("X-Override".into(), "from-extra".into());
        extra_headers.insert("X-Static".into(), "from-extra".into());
        extra_headers.insert(
            fixture.cmd_auth_header.to_ascii_uppercase(),
            WireFixture::format_token("stale-extra", fixture.cmd_bearer),
        );
        if wire_kind == ProviderWire::Anthropic {
            extra_headers.insert("Anthropic-Version".into(), "2099-01-01".into());
        }
        let wire = build_wire(auth_counter_config(
            fixture,
            &server.uri(),
            &counter,
            extra_headers,
        ))
        .unwrap();

        for _ in 0..2 {
            let events: Vec<ResponseEvent> = wire
                .stream(sample_request())
                .await
                .unwrap_or_else(|err| panic!("wire {wire_kind:?} stream failed: {err:?}"))
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
            assert!(
                events.contains(&ResponseEvent::TextDelta("ok".into())),
                "wire {wire_kind:?} missing expected text delta: {events:?}"
            );
        }

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        for req in &received {
            assert_eq!(
                req.headers.get_all("x-override").iter().count(),
                1,
                "wire {wire_kind:?} should replace static x-override without duplicating"
            );
            assert_eq!(
                req.headers.get_all(fixture.cmd_auth_header).iter().count(),
                1,
                "wire {wire_kind:?} should replace static auth header without duplicating"
            );
        }

        assert_eq!(
            read_counter(&counter),
            1,
            "wire {wire_kind:?} should reuse cached auth_command credential"
        );
    }
}

#[tokio::test]
async fn google_wire_auth_command_suppresses_static_api_key_extra_header() {
    let fixture = WIRE_FIXTURES
        .iter()
        .copied()
        .find(|f| f.wire == ProviderWire::Google)
        .expect("google wire fixture");
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    let counter = dir.path().join("count");

    Mock::given(method("POST"))
        .and(header("authorization", "Bearer tok-1"))
        .and(header("x-static", "from-extra"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(fixture.sse_ok),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut extra_headers = BTreeMap::new();
    extra_headers.insert("X-Goog-Api-Key".into(), "stale-static-key".into());
    extra_headers.insert("X-Static".into(), "from-extra".into());
    let wire = build_wire(auth_counter_config(
        fixture,
        &server.uri(),
        &counter,
        extra_headers,
    ))
    .unwrap();

    let events: Vec<ResponseEvent> = wire
        .stream(sample_request())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

    assert!(events.contains(&ResponseEvent::TextDelta("ok".into())));
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    assert!(
        !received[0].headers.contains_key("x-goog-api-key"),
        "Google wire should suppress static x-goog-api-key when auth_command supplies bearer auth"
    );
}

#[tokio::test]
async fn auth_command_refreshes_on_401_and_succeeds_across_all_wires() {
    for fixture in WIRE_FIXTURES {
        let wire_kind = fixture.wire;
        let server = MockServer::start().await;
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");

        Mock::given(method("POST"))
            .and(header(
                fixture.cmd_auth_header,
                WireFixture::format_token("tok-1", fixture.cmd_bearer),
            ))
            .and(header("x-attempt", "1"))
            .respond_with(ResponseTemplate::new(401).set_body_string("expired"))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(header(
                fixture.cmd_auth_header,
                WireFixture::format_token("tok-2", fixture.cmd_bearer),
            ))
            .and(header("x-attempt", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(fixture.sse_ok),
            )
            .expect(1)
            .mount(&server)
            .await;

        let wire = build_wire(auth_counter_config(
            fixture,
            &server.uri(),
            &counter,
            BTreeMap::new(),
        ))
        .unwrap();

        let events: Vec<ResponseEvent> = wire
            .stream(sample_request())
            .await
            .unwrap_or_else(|err| panic!("wire {wire_kind:?} 401 refresh failed: {err:?}"))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();

        assert!(
            events.contains(&ResponseEvent::TextDelta("ok".into())),
            "wire {wire_kind:?} missing text delta after refresh: {events:?}"
        );
        assert_eq!(
            read_counter(&counter),
            2,
            "wire {wire_kind:?} should run auth_command twice on 401 refresh"
        );
    }
}

#[tokio::test]
async fn auth_command_401_retry_is_capped_at_one_refresh() {
    for fixture in WIRE_FIXTURES {
        let wire_kind = fixture.wire;
        let server = MockServer::start().await;
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let calls = Arc::new(AtomicUsize::new(0));

        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses: vec![ResponseTemplate::new(401).set_body_string("unauthorized")],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let wire = build_wire(auth_counter_config(
            fixture,
            &server.uri(),
            &counter,
            BTreeMap::new(),
        ))
        .unwrap();

        let Err(err) = wire.stream(sample_request()).await else {
            panic!("wire {wire_kind:?} repeated 401 must fail");
        };
        assert!(
            matches!(err, ClientError::HttpStatus { status: 401, .. }),
            "wire {wire_kind:?} expected 401 HttpStatus, got {err:?}"
        );
        assert_eq!(
            read_counter(&counter),
            2,
            "wire {wire_kind:?} should run auth_command exactly twice"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "wire {wire_kind:?} server should receive exactly 2 requests"
        );
    }
}

#[tokio::test]
async fn static_api_key_does_not_retry_on_401() {
    for fixture in WIRE_FIXTURES {
        let wire_kind = fixture.wire;
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));

        Mock::given(method("POST"))
            .and(header(
                fixture.key_auth_header,
                WireFixture::format_token("static-key", fixture.key_bearer),
            ))
            .respond_with(SequenceResponder {
                responses: vec![ResponseTemplate::new(401).set_body_string("invalid key")],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let wire = build_wire(ProviderConfig {
            base_url: Some(fixture.base_url(&server.uri())),
            api_key: Some("static-key".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(wire_kind)
        })
        .unwrap();

        let Err(err) = wire.stream(sample_request()).await else {
            panic!("wire {wire_kind:?} static api_key 401 must fail");
        };
        assert!(
            matches!(err, ClientError::HttpStatus { status: 401, .. }),
            "wire {wire_kind:?} expected 401 HttpStatus, got {err:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "wire {wire_kind:?} static api_key must not retry on 401"
        );
    }
}

#[tokio::test]
async fn auth_plugin_applies_dynamic_base_url_headers_and_wire_hints() {
    let server = MockServer::start().await;
    let dynamic_base = format!("{}/dynamic", server.uri());
    let dynamic_base_for_plugin = dynamic_base.clone();

    let registry = connect_auth_plugin("test-auth", move |params| {
        assert_eq!(params.provider, "custom-openai");
        assert_eq!(params.wire, "openai");
        assert!(!params.force_refresh);
        assert_eq!(params.account.as_deref(), Some("work"));

        let mut headers = BTreeMap::new();
        headers.insert("X-Account-Id".into(), "acct-1".into());
        ScriptedReply::Result(
            serde_json::to_value(AuthResolveResult {
                token: Some("plugin-tok-1".into()),
                headers,
                base_url: Some(dynamic_base_for_plugin.clone()),
                expires_at: Some(4_102_444_800),
                wire_hints: Some(ProviderWireHints {
                    omit_max_output_tokens: false,
                    require_instructions: true,
                }),
            })
            .expect("serialize AuthResolveResult"),
        )
    })
    .await;
    assert_eq!(registry.names(), vec!["test-auth"]);

    Mock::given(method("POST"))
        .and(path("/dynamic/responses"))
        .and(header("authorization", "Bearer plugin-tok-1"))
        .and(header("x-account-id", "acct-1"))
        .respond_with(wire_ok_sse_response(ProviderWire::OpenAi))
        .mount(&server)
        .await;

    let wire = build_wire_with_auth(
        Some("custom-openai".into()),
        ProviderConfig {
            auth_plugin: Some("test-auth".into()),
            auth_account: Some("work".into()),
            // Static omit_max_output_tokens merges with dynamic require_instructions via OR.
            wire_hints: ProviderWireHints {
                omit_max_output_tokens: true,
                require_instructions: false,
            },
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::OpenAi)
        },
        Some(registry),
    )
    .unwrap();

    for system in [None, Some(String::new()), Some("custom prompt".into())] {
        let mut req = sample_request();
        req.system = system;
        req.max_output_tokens = Some(1024);

        let events: Vec<ResponseEvent> = wire
            .stream(req)
            .await
            .expect("auth plugin request should succeed")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert!(events.contains(&ResponseEvent::TextDelta("ok".into())));
    }

    let received = server
        .received_requests()
        .await
        .expect("received requests recorded");
    assert_eq!(received.len(), 3);
    for (idx, expected_instructions) in [
        "You are a helpful assistant.",
        "You are a helpful assistant.",
        "custom prompt",
    ]
    .into_iter()
    .enumerate()
    {
        let body: serde_json::Value = received[idx].body_json().expect("valid JSON request body");
        assert!(
            body.get("max_output_tokens").is_none(),
            "request {idx} should omit max_output_tokens: {body}"
        );
        assert_eq!(
            body.get("instructions"),
            Some(&json!(expected_instructions)),
            "request {idx} should set expected instructions: {body}"
        );
    }
}

#[tokio::test]
async fn auth_plugin_401_triggers_single_force_refresh() {
    let server = MockServer::start().await;
    let base_url = server.uri();
    let seen_force_refresh = Arc::new(Mutex::new(Vec::new()));
    let seen_for_plugin = Arc::clone(&seen_force_refresh);

    let registry = connect_auth_plugin("refresh-auth", move |params| {
        seen_for_plugin
            .lock()
            .expect("seen_force_refresh lock")
            .push(params.force_refresh);
        let (token, suffix, hints) = if params.force_refresh {
            (
                "fresh-tok",
                "v2",
                Some(ProviderWireHints {
                    omit_max_output_tokens: true,
                    require_instructions: false,
                }),
            )
        } else {
            ("stale-tok", "v1", None)
        };
        ScriptedReply::Result(
            serde_json::to_value(AuthResolveResult {
                token: Some(token.into()),
                headers: BTreeMap::new(),
                base_url: Some(format!("{base_url}/{suffix}")),
                expires_at: None,
                wire_hints: hints,
            })
            .expect("serialize AuthResolveResult"),
        )
    })
    .await;

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer stale-tok"))
        .respond_with(ResponseTemplate::new(401).set_body_string("expired"))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v2/responses"))
        .and(header("authorization", "Bearer fresh-tok"))
        .respond_with(wire_ok_sse_response(ProviderWire::OpenAi))
        .mount(&server)
        .await;

    let wire = build_wire_with_auth(
        Some("refresh-provider".into()),
        ProviderConfig {
            auth_plugin: Some("refresh-auth".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::OpenAi)
        },
        Some(registry),
    )
    .unwrap();

    let mut req = sample_request();
    req.max_output_tokens = Some(512);

    let events: Vec<ResponseEvent> = wire
        .stream(req)
        .await
        .expect("401 refresh should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

    assert!(events.contains(&ResponseEvent::TextDelta("ok".into())));
    assert_eq!(
        *seen_force_refresh.lock().expect("seen_force_refresh lock"),
        vec![false, true]
    );

    let received = server
        .received_requests()
        .await
        .expect("received requests recorded");
    assert_eq!(received.len(), 2);
    let first_body: serde_json::Value = received[0].body_json().expect("first body JSON");
    let second_body: serde_json::Value = received[1].body_json().expect("second body JSON");
    assert_eq!(first_body.get("max_output_tokens"), Some(&json!(512)));
    assert!(
        second_body.get("max_output_tokens").is_none(),
        "401 refresh should rebuild request body with refreshed wire_hints: {second_body}"
    );
}

#[tokio::test]
async fn explicit_config_base_url_overrides_auth_plugin_base_url() {
    let server = MockServer::start().await;
    let registry = connect_auth_plugin("override-auth", |_| {
        ScriptedReply::Result(
            serde_json::to_value(AuthResolveResult {
                token: Some("plugin-tok".into()),
                headers: BTreeMap::new(),
                base_url: Some("http://127.0.0.1:9/ignored".into()),
                expires_at: None,
                wire_hints: None,
            })
            .expect("serialize AuthResolveResult"),
        )
    })
    .await;

    Mock::given(method("POST"))
        .and(path("/explicit/responses"))
        .and(header("authorization", "Bearer plugin-tok"))
        .respond_with(wire_ok_sse_response(ProviderWire::OpenAi))
        .mount(&server)
        .await;

    let wire = build_wire_with_auth(
        Some("explicit-provider".into()),
        ProviderConfig {
            base_url: Some(format!("{}/explicit", server.uri())),
            auth_plugin: Some("override-auth".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::OpenAi)
        },
        Some(registry),
    )
    .unwrap();

    let events: Vec<ResponseEvent> = wire
        .stream(sample_request())
        .await
        .expect("explicit config.base_url should override plugin base_url")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();

    assert!(events.contains(&ResponseEvent::TextDelta("ok".into())));
}

#[tokio::test]
async fn auth_plugin_dynamic_base_url_works_on_anthropic_wire() {
    let server = MockServer::start().await;
    let base = server.uri();
    let registry = connect_auth_plugin("anthropic-auth", move |_| {
        ScriptedReply::Result(
            serde_json::to_value(AuthResolveResult {
                token: Some("anthropic-tok".into()),
                headers: BTreeMap::new(),
                base_url: Some(format!("{base}/anthropic")),
                expires_at: None,
                wire_hints: None,
            })
            .expect("serialize AuthResolveResult"),
        )
    })
    .await;

    Mock::given(method("POST"))
        .and(path("/anthropic/v1/messages"))
        .and(header("x-api-key", "anthropic-tok"))
        .respond_with(wire_ok_sse_response(ProviderWire::Anthropic))
        .mount(&server)
        .await;

    let wire = build_wire_with_auth(
        Some("anthropic-provider".into()),
        ProviderConfig {
            auth_plugin: Some("anthropic-auth".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::Anthropic)
        },
        Some(registry),
    )
    .unwrap();
    let events: Vec<ResponseEvent> = wire
        .stream(sample_request())
        .await
        .expect("anthropic dynamic base_url should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(events.contains(&ResponseEvent::TextDelta("ok".into())));
}

#[tokio::test]
async fn auth_plugin_google_wire_and_config_model_resolver_apply_base_url_and_hints() {
    let server = MockServer::start().await;
    let base = server.uri();
    let registry = connect_auth_plugin("google-auth", move |_| {
        ScriptedReply::Result(
            serde_json::to_value(AuthResolveResult {
                token: Some("google-tok".into()),
                headers: BTreeMap::new(),
                base_url: Some(format!("{base}/google")),
                expires_at: None,
                wire_hints: Some(ProviderWireHints {
                    omit_max_output_tokens: true,
                    require_instructions: false,
                }),
            })
            .expect("serialize AuthResolveResult"),
        )
    })
    .await;

    Mock::given(method("POST"))
        .and(path(format!(
            "/google/models/{TEST_MODEL}:streamGenerateContent"
        )))
        .and(header("authorization", "Bearer google-tok"))
        .respond_with(wire_ok_sse_response(ProviderWire::Google))
        .mount(&server)
        .await;

    let parent_wire: Arc<dyn crate::client::Wire> = Arc::new(ScriptedWire::empty());
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: TEST_MODEL.into(),
        provider: Some("openai".into()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };
    let providers = BTreeMap::from([(
        "google-provider".into(),
        ProviderConfig {
            auth_plugin: Some("google-auth".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::Google)
        },
    )]);
    let models = BTreeMap::from([(
        "google-fast".into(),
        ModelConfig {
            provider: "google-provider".into(),
            model: TEST_MODEL.into(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        },
    )]);
    let resolver = ConfigModelResolver::new(
        parent_wire,
        Some("parent".into()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        ModelCatalog::default(),
    )
    .with_auth_registry(registry);

    let resolved_target = resolver
        .resolve(None, Some("google-fast"), None)
        .expect("resolve google target with auth registry");
    let mut google_req = sample_request();
    google_req.max_output_tokens = Some(1024);
    let google_events: Vec<ResponseEvent> = resolved_target
        .wire
        .stream(google_req)
        .await
        .expect("google wire via ConfigModelResolver should succeed")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(google_events.contains(&ResponseEvent::TextDelta("ok".into())));

    let received = server
        .received_requests()
        .await
        .expect("received requests recorded");
    assert_eq!(received.len(), 1);
    let google_body: serde_json::Value = received[0].body_json().expect("google body JSON");
    assert!(
        google_body.get("generationConfig").is_none(),
        "GoogleWire should omit maxOutputTokens when omit_max_output_tokens is set: {google_body}"
    );
}

#[tokio::test]
async fn auth_plugin_auth_required_error_is_actionable_without_leaking_secrets() {
    const CANARY: &str = "canary-secret-payload-9876";

    let registry = connect_auth_plugin("login-auth", |_| {
        ScriptedReply::Error(RpcError::new(AUTH_REQUIRED_ERROR_CODE, CANARY))
    })
    .await;

    let wire = build_wire_with_auth(
        Some("login-provider".into()),
        ProviderConfig {
            auth_plugin: Some("login-auth".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::OpenAi)
        },
        Some(registry),
    )
    .unwrap();

    let Err(err) = wire.stream(sample_request()).await else {
        panic!("AUTH_REQUIRED response must fail");
    };
    let rendered = err.to_string();
    assert!(
        matches!(err, ClientError::Auth(_)),
        "expected ClientError::Auth, got {err:?}"
    );
    assert!(
        rendered.contains("ox auth login login-provider") && rendered.contains("/login"),
        "expected actionable login instructions with provider alias, got `{rendered}`"
    );
    assert!(
        !rendered.contains(CANARY) && !format!("{err:?}").contains(CANARY),
        "error must not leak secret payload: {err:?}"
    );
}

async fn connect_auth_plugin<F>(name: &str, on_resolve: F) -> AuthPluginRegistry
where
    F: Fn(AuthResolveParams) -> ScriptedReply + Send + Sync + 'static,
{
    let mut manifest = PluginManifest::new(name, "0.1.0");
    manifest.capabilities = PluginCapabilities {
        provider_auth: true,
        ..PluginCapabilities::default()
    };
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request(METHOD_AUTH_RESOLVE, move |raw| {
                let params: AuthResolveParams =
                    serde_json::from_value(raw).expect("valid AuthResolveParams");
                on_resolve(params)
            })
            .connect()
            .await
            .expect("connect scripted auth plugin"),
    );
    let registry = AuthPluginRegistry::new();
    registry.sync_from_clients(&[client]);
    registry
}

fn wire_ok_sse_response(wire: ProviderWire) -> ResponseTemplate {
    let fixture = WIRE_FIXTURES
        .iter()
        .find(|entry| entry.wire == wire)
        .expect("wire fixture");
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(fixture.sse_ok)
}

#[tokio::test]
async fn http_error_formats_nested_source_cause_chain() {
    #[derive(Debug)]
    struct TestError {
        message: &'static str,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    }

    impl std::fmt::Display for TestError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.message)
        }
    }

    impl std::error::Error for TestError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_deref()
                .map(|err| err as &(dyn std::error::Error + 'static))
        }
    }

    let root = TestError {
        message: "Connection refused (os error 61)",
        source: None,
    };
    let mid = TestError {
        message: "tcp connect error: Connection refused (os error 61)",
        source: Some(Box::new(root)),
    };
    let top = TestError {
        message: "error sending request for url (http://127.0.0.1:9/)",
        source: Some(Box::new(mid)),
    };

    assert_eq!(
        format_http_error(&top),
        "error sending request for url (http://127.0.0.1:9/): tcp connect error: Connection refused (os error 61)"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("read local addr");
    drop(listener);

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build reqwest client");
    let reqwest_err = client
        .get(format!("http://{addr}/"))
        .send()
        .await
        .expect_err("request to closed port must fail");
    let plain = reqwest_err.to_string();
    let wrapped_without_provider = ClientError::from(reqwest_err);
    let rendered_without_provider = wrapped_without_provider.to_string();

    assert!(
        rendered_without_provider.starts_with("HTTP error: "),
        "unexpected formatted error: {rendered_without_provider}"
    );
    assert!(
        rendered_without_provider.len() > "HTTP error: ".len() + plain.len(),
        "expected nested .source() cause beyond `{plain}`, got `{rendered_without_provider}`"
    );

    let rendered_with_provider = wrapped_without_provider
        .with_provider(Some("my-relay"))
        .to_string();
    assert!(
        rendered_with_provider.starts_with("HTTP error (provider `my-relay`): "),
        "unexpected formatted error with provider alias: {rendered_with_provider}"
    );

    let wire = build_wire_with_auth(
        Some("corp-proxy".into()),
        ProviderConfig {
            base_url: Some(format!("http://{addr}")),
            api_key: Some("test-key".into()),
            no_proxy: true,
            max_retries: Some(0),
            ..test_provider_config(ProviderWire::OpenAi)
        },
        None,
    )
    .unwrap();
    let Err(wire_err) = wire.stream(sample_request()).await else {
        panic!("request to closed port must fail");
    };
    assert!(
        wire_err
            .to_string()
            .starts_with("HTTP error (provider `corp-proxy`): "),
        "expected provider alias in wire HTTP error, got `{wire_err}`"
    );
}

#[test]
fn http_status_display_projects_json_error_message() {
    let cases = [
        (
            "nested_error_message",
            400,
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "model not found",
                    "details": "x".repeat(4096),
                }
            })
            .to_string(),
            "provider returned HTTP 400: model not found",
        ),
        (
            "top_level_message",
            429,
            r#"{"message":"rate limit exceeded","retry_after":30}"#.to_owned(),
            "provider returned HTTP 429: rate limit exceeded",
        ),
        (
            "array_wrapped_error_message",
            400,
            r#"[{"error":{"code":400,"message":"API key invalid"}}]"#.to_owned(),
            "provider returned HTTP 400: API key invalid",
        ),
        (
            "plain_text_fallback",
            502,
            "bad gateway".to_owned(),
            "provider returned HTTP 502: bad gateway",
        ),
    ];

    for (label, status, body, expected) in cases {
        let err = ClientError::HttpStatus { status, body };
        assert_eq!(err.to_string(), expected, "case `{label}`");
    }
}
