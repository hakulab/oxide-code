use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use indoc::indoc;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use sse_stream::Error as SseError;
use tempfile::tempdir;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, Request as WiremockRequest, Respond, ResponseTemplate};

use super::auth::{read_counter, resolve_with_env_fallback};
use super::{
    ClientError, MAX_RETRY_DELAY, MAX_SSE_LINE_BYTES, ReasoningEffort, Request, ResponseEvent,
    SseParser, StopReason, build_http_client, build_wire, collect_sse_chunks, map_sse_error,
    normalize_media_type, parse_retry_after, retry_delay, send_with_retry,
    sse_event_stream_from_bytes,
};
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::Message;
use crate::test_support::{TEST_MODEL, fixture_script, test_provider_config};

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
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        self.payloads.push(payload.to_owned());
        pending.push_back(Ok(ResponseEvent::TextDelta(payload.to_owned())));
    }

    fn on_event(
        &mut self,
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
fn reasoning_effort_parses_and_formats() {
    let cases = [
        ("off", ReasoningEffort::Off),
        ("low", ReasoningEffort::Low),
        ("medium", ReasoningEffort::Medium),
        ("high", ReasoningEffort::High),
        ("xhigh", ReasoningEffort::Xhigh),
        ("max", ReasoningEffort::Max),
    ];

    for (label, expected) in cases {
        assert_eq!(label.parse::<ReasoningEffort>().unwrap(), expected);
        assert_eq!(expected.to_string(), label);
    }

    assert_eq!(
        "  XHIGH \n".parse::<ReasoningEffort>().unwrap(),
        ReasoningEffort::Xhigh
    );
    assert!("invalid".parse::<ReasoningEffort>().is_err());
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

    let cases = [
        ("valid pem", valid_file.path().to_path_buf(), true),
        (
            "missing file",
            PathBuf::from("/nonexistent/path/to/ca.pem"),
            false,
        ),
        ("invalid pem", invalid_file.path().to_path_buf(), false),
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
async fn resolve_with_env_fallback_uses_config_and_returns_none_when_unset() {
    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.api_key = Some("config-secret".into());
    let (resolved, from_auth_command) =
        resolve_with_env_fallback(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
            .await
            .unwrap()
            .expect("config api_key should resolve");
    assert_eq!(resolved.token.as_deref(), Some("config-secret"));
    assert!(!from_auth_command);

    cfg.api_key = None;
    let missing = resolve_with_env_fallback(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
        .await
        .unwrap();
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

    assert_eq!(retry_delay(100, 0, None), Duration::from_millis(100));
    assert_eq!(retry_delay(100, 1, None), Duration::from_millis(200));
    assert_eq!(retry_delay(100, 2, None), Duration::from_millis(400));
    assert_eq!(
        retry_delay(100, 0, Some(Duration::from_secs(2))),
        Duration::from_secs(2)
    );
    assert_eq!(
        retry_delay(100, 0, Some(Duration::from_secs(120))),
        MAX_RETRY_DELAY
    );
}

#[tokio::test]
async fn send_with_retry_retries_transient_429_and_503_until_success() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .respond_with(SequenceResponder {
            responses: vec![
                ResponseTemplate::new(429).insert_header("retry-after", "0"),
                ResponseTemplate::new(503),
                ResponseTemplate::new(200).set_body_string("ok"),
            ],
            calls: Arc::clone(&calls),
        })
        .mount(&server)
        .await;

    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.max_retries = Some(3);
    cfg.retry_base_delay_ms = Some(1);
    let http = build_http_client(&cfg).unwrap();

    let response = send_with_retry(&cfg, || http.post(server.uri()))
        .await
        .expect("transient 429 and 503 should succeed on retry");
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn send_with_retry_does_not_retry_non_retryable_status() {
    for status in [400u16, 401] {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .respond_with(SequenceResponder {
                responses: vec![ResponseTemplate::new(status).set_body_string("bad")],
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;

        let mut cfg = test_provider_config(ProviderWire::Google);
        cfg.max_retries = Some(3);
        cfg.retry_base_delay_ms = Some(1);
        let http = build_http_client(&cfg).unwrap();

        let err = send_with_retry(&cfg, || http.post(server.uri()))
            .await
            .expect_err("non-retryable status must fail immediately");
        assert!(matches!(
            err,
            ClientError::HttpStatus { status: code, .. } if code == status
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn send_with_retry_returns_error_when_retries_exhausted() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .respond_with(SequenceResponder {
            responses: vec![ResponseTemplate::new(503).set_body_string("unavailable")],
            calls: Arc::clone(&calls),
        })
        .mount(&server)
        .await;

    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.max_retries = Some(2);
    cfg.retry_base_delay_ms = Some(1);
    let http = build_http_client(&cfg).unwrap();

    let err = send_with_retry(&cfg, || http.post(server.uri()))
        .await
        .expect_err("exhausted retries must return error");
    assert!(matches!(
        err,
        ClientError::HttpStatus { status: 503, ref body } if body == "unavailable"
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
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
    assert!(matches!(err, ClientError::Http(ref e) if e.is_timeout()));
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
        max_output_tokens: None,
        reasoning_effort: None,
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
