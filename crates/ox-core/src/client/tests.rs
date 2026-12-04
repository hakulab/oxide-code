use std::collections::VecDeque;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use indoc::indoc;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as WiremockRequest, Respond, ResponseTemplate};

use crate::config::ProviderWire;
use crate::test_support::test_provider_config;

use super::{
    ClientError, MAX_RETRY_DELAY, MAX_SSE_LINE_BYTES, ReasoningEffort, ResponseEvent, SseParser,
    StopReason, build_http_client, collect_sse_chunks, normalize_media_type, parse_retry_after,
    resolve_credential, retry_delay, send_with_retry, sse_event_stream_from_bytes,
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

#[test]
fn reasoning_effort_parses_and_formats() {
    let cases = [
        ("off", ReasoningEffort::Off),
        ("minimal", ReasoningEffort::Minimal),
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
        "none".parse::<ReasoningEffort>().unwrap(),
        ReasoningEffort::Off
    );
    assert_eq!(
        "  XHIGH \n".parse::<ReasoningEffort>().unwrap(),
        ReasoningEffort::Xhigh
    );
    assert!("invalid".parse::<ReasoningEffort>().is_err());
}

#[test]
fn build_http_client_loads_extra_ca_certs() {
    let mut file = tempfile::NamedTempFile::new().expect("create temp pem");
    file.write_all(TEST_CA_PEM.as_bytes()).expect("write pem");

    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.extra_ca_certs.push(file.path().to_path_buf());
    cfg.no_proxy = true;

    build_http_client(&cfg).expect("client should build with extra_ca_certs");
}

#[test]
fn build_http_client_errors_on_missing_ca_cert() {
    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.extra_ca_certs
        .push(PathBuf::from("/nonexistent/path/to/ca.pem"));

    let err = build_http_client(&cfg).expect_err("missing cert must fail");
    assert!(matches!(err, ClientError::CaCert { .. }));
}

#[test]
fn build_http_client_errors_on_invalid_ca_cert_pem() {
    let mut file = tempfile::NamedTempFile::new().expect("create temp pem");
    file.write_all(
        indoc! {"
            -----BEGIN CERTIFICATE-----
            !!!not-base64!!!
            -----END CERTIFICATE-----
        "}
        .as_bytes(),
    )
    .expect("write invalid pem");

    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.extra_ca_certs.push(file.path().to_path_buf());

    let err = build_http_client(&cfg).expect_err("invalid pem must fail");
    assert!(matches!(err, ClientError::CaCert { .. }));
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

struct RecordingParser {
    payloads: Vec<String>,
    eof_called: bool,
}

impl SseParser for RecordingParser {
    fn on_data(
        &mut self,
        payload: &str,
        pending: &mut VecDeque<Result<ResponseEvent, ClientError>>,
    ) {
        self.payloads.push(payload.to_owned());
        pending.push_back(Ok(ResponseEvent::TextDelta(payload.to_owned())));
    }

    fn on_eof(&mut self, pending: &mut VecDeque<Result<ResponseEvent, ClientError>>) {
        self.eof_called = true;
        pending.push_back(Ok(ResponseEvent::Done(StopReason::EndTurn)));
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
    let mut events = sse_event_stream_from_bytes(
        bytes,
        RecordingParser {
            payloads: Vec::new(),
            eof_called: false,
        },
    );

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

    let events: Vec<ResponseEvent> = collect_sse_chunks(
        chunks,
        RecordingParser {
            payloads: Vec::new(),
            eof_called: false,
        },
    )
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
    let invalid_utf8 = stream::iter([Ok::<_, ClientError>(vec![0xff, 0xfe, b'\n'])]);
    let mut utf8_stream = sse_event_stream_from_bytes(
        invalid_utf8,
        RecordingParser {
            payloads: Vec::new(),
            eof_called: false,
        },
    );
    assert!(matches!(
        utf8_stream.next().await,
        Some(Err(ClientError::StreamParse(msg))) if msg.contains("invalid UTF-8")
    ));

    // Complete line exceeding MAX_SSE_LINE_BYTES.
    let mut complete_buf = vec![b'a'; MAX_SSE_LINE_BYTES + 1];
    complete_buf.push(b'\n');
    let mut complete_stream = sse_event_stream_from_bytes(
        stream::iter([Ok::<_, ClientError>(complete_buf)]),
        RecordingParser {
            payloads: Vec::new(),
            eof_called: false,
        },
    );
    assert!(matches!(
        complete_stream.next().await,
        Some(Err(ClientError::StreamParse(msg))) if msg.contains("byte limit")
    ));
    assert!(complete_stream.next().await.is_none());

    // Unterminated buffer exceeding MAX_SSE_LINE_BYTES.
    let partial_buf = vec![b'b'; MAX_SSE_LINE_BYTES + 1];
    let mut partial_stream = sse_event_stream_from_bytes(
        stream::iter([Ok::<_, ClientError>(partial_buf)]),
        RecordingParser {
            payloads: Vec::new(),
            eof_called: false,
        },
    );
    assert!(matches!(
        partial_stream.next().await,
        Some(Err(ClientError::StreamParse(msg))) if msg.contains("byte limit")
    ));
    assert!(partial_stream.next().await.is_none());
}

#[tokio::test]
async fn resolve_credential_uses_config_and_returns_none_when_unset() {
    let mut cfg = test_provider_config(ProviderWire::Google);
    cfg.api_key = Some("config-secret".into());
    let resolved = resolve_credential(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("config-secret"));

    cfg.api_key = None;
    let missing = resolve_credential(&cfg, "OX_NONEXISTENT_TEST_CREDENTIAL_VAR")
        .await
        .unwrap();
    assert_eq!(missing, None);
}

#[test]
fn normalize_media_type_handles_case_parameters_and_invalid_inputs() {
    assert_eq!(
        normalize_media_type("Image/PNG").as_deref(),
        Some("image/png")
    );
    assert_eq!(
        normalize_media_type(" application/pdf ; name=spec.pdf ").as_deref(),
        Some("application/pdf")
    );
    assert_eq!(normalize_media_type("image/"), None);
    assert_eq!(normalize_media_type("audio/"), None);
    assert_eq!(normalize_media_type("video/"), None);
    assert_eq!(normalize_media_type("/png"), None);
    assert_eq!(normalize_media_type("image"), None);
    assert_eq!(normalize_media_type("image/png/extra"), None);
    assert_eq!(normalize_media_type(""), None);
}
