use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use indoc::indoc;
use serde_json::json;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt as _;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::{CommandSpec, HttpServerConfig, StdioServerConfig};
use crate::test_support::MockMcpServerBuilder;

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

#[tokio::test]
async fn http_client_completes_handshake_list_and_call() {
    let server = MockServer::start().await;

    MockMcpServerBuilder::new()
        .require_header("x-api-key", "secret")
        .session_id("session-123")
        .tool("ping", "Ping the server")
        .call_text_reply("pong")
        .mount(&server)
        .await;

    let mut headers = BTreeMap::new();
    headers.insert("x-api-key".to_owned(), "secret".to_owned());
    let config = McpServerConfig::Http(HttpServerConfig {
        headers,
        ..test_http_config(server.uri())
    });

    let client = McpClient::connect("http-test", &config, None)
        .await
        .expect("connect http");
    let tools = client
        .list_tools("remote", true, None)
        .await
        .expect("list tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "remote__ping");
    assert!(tools[0].deferred);

    let eager_tools = client
        .list_tools("remote", false, None)
        .await
        .expect("list eager tools");
    assert_eq!(eager_tools.len(), 1);
    assert!(!eager_tools[0].deferred);

    let result = client
        .call_tool("ping", json!({}))
        .await
        .expect("call tool");
    assert_eq!(result.content, "pong");
    assert!(!result.is_error);
    client.shutdown().await;
}

#[tokio::test]
async fn list_tools_maps_mcp_read_only_hint_and_defaults_fail_closed() {
    let server = MockServer::start().await;

    MockMcpServerBuilder::new()
        .tool_with_annotations("query", "Read-only query", json!({ "readOnlyHint": true }))
        .tool_with_annotations(
            "mutate",
            "Mutating action",
            json!({ "readOnlyHint": false }),
        )
        .tool("unannotated", "No annotations")
        .mount(&server)
        .await;

    let config = McpServerConfig::Http(test_http_config(server.uri()));
    let client = McpClient::connect("http-test", &config, None)
        .await
        .expect("connect http");
    let tools = client
        .list_tools("svc", false, None)
        .await
        .expect("list tools");

    let by_name: BTreeMap<&str, bool> = tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool.read_only))
        .collect();
    assert_eq!(
        by_name,
        BTreeMap::from([
            ("svc__mutate", false),
            ("svc__query", true),
            ("svc__unannotated", false),
        ])
    );
    client.shutdown().await;
}

#[tokio::test]
async fn http_client_sends_resolved_bearer_and_header_files_with_no_proxy() {
    let server = MockServer::start().await;

    MockMcpServerBuilder::new()
        .require_header("authorization", "Bearer file-bearer-token")
        .require_header("x-api-key", "file-api-key")
        .tool("ping", "Ping the server")
        .call_text_reply("pong")
        .mount(&server)
        .await;

    let mut bearer_file = NamedTempFile::new().expect("temp bearer file");
    writeln!(bearer_file, "  file-bearer-token  ").expect("write bearer");
    let mut key_file = NamedTempFile::new().expect("temp key file");
    writeln!(key_file, "file-api-key").expect("write key");

    let config = McpServerConfig::Http(HttpServerConfig {
        bearer_token_file: Some(bearer_file.path().to_path_buf()),
        header_files: BTreeMap::from([("X-Api-Key".to_owned(), key_file.path().to_path_buf())]),
        no_proxy: true,
        ..test_http_config(server.uri())
    });

    let client = McpClient::connect("http-test", &config, None)
        .await
        .expect("connect http");
    let result = client
        .call_tool("ping", json!({}))
        .await
        .expect("call tool");
    assert_eq!(result.content, "pong");
    client.shutdown().await;
}

#[tokio::test]
async fn http_client_follows_same_origin_307_and_308_and_stops_on_302_and_cross_origin() {
    let same_origin = MockServer::start().await;
    for status in [307u16, 308] {
        Mock::given(method("POST"))
            .and(path(format!("/start-{status}")))
            .and(header("x-api-key", "test-key"))
            .respond_with(ResponseTemplate::new(status).insert_header("location", "/end"))
            .mount(&same_origin)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/start-302"))
        .and(header("x-api-key", "test-key"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/blocked"))
        .expect(1)
        .mount(&same_origin)
        .await;
    Mock::given(path("/blocked"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&same_origin)
        .await;
    MockMcpServerBuilder::new()
        .path("/end")
        .require_header("x-api-key", "test-key")
        .tool("ping", "Ping the server")
        .call_text_reply("pong")
        .mount(&same_origin)
        .await;

    for status in [307u16, 308] {
        let config = McpServerConfig::Http(HttpServerConfig {
            headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
            no_proxy: true,
            ..test_http_config(format!("{}/start-{status}", same_origin.uri()))
        });
        let client = McpClient::connect("http-test", &config, None)
            .await
            .unwrap_or_else(|err| panic!("same-origin {status} should succeed: {err:?}"));
        let reply = client
            .call_tool("ping", json!({}))
            .await
            .unwrap_or_else(|err| panic!("call tool after {status} redirect: {err:?}"));
        assert_eq!(reply.content, "pong");
        client.shutdown().await;
    }

    let config_302 = McpServerConfig::Http(HttpServerConfig {
        headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
        no_proxy: true,
        ..test_http_config(format!("{}/start-302", same_origin.uri()))
    });
    let stopped_302 = McpClient::connect("http-test", &config_302, None).await;
    assert!(matches!(stopped_302, Err(McpError::Initialize { .. })));

    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("x-api-key", "test-key"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", target.uri()))
        .expect(1)
        .mount(&origin)
        .await;
    let config_cross = McpServerConfig::Http(HttpServerConfig {
        headers: BTreeMap::from([("x-api-key".to_owned(), "test-key".to_owned())]),
        no_proxy: true,
        ..test_http_config(origin.uri())
    });

    let result = McpClient::connect("http-test", &config_cross, None).await;

    assert!(matches!(result, Err(McpError::Initialize { .. })));
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn http_client_rejects_invalid_headers() {
    let mut headers = BTreeMap::new();
    headers.insert("bad header".to_owned(), "value".to_owned());
    let config = McpServerConfig::Http(HttpServerConfig {
        headers,
        timeout_ms: Some(1_000),
        ..test_http_config("http://127.0.0.1:1")
    });

    let err = McpClient::connect("http-test", &config, None)
        .await
        .err()
        .expect("invalid header should fail");
    assert!(matches!(err, McpError::InvalidHeader { ref name, .. } if name == "bad header"));
}

#[tokio::test]
async fn build_http_client_validates_extra_ca_certs_and_no_proxy() {
    let mut valid_file = NamedTempFile::new().expect("temp valid pem");
    valid_file
        .write_all(TEST_CA_PEM.as_bytes())
        .expect("write valid pem");

    let mut invalid_file = NamedTempFile::new().expect("temp invalid pem");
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

    let empty_file = NamedTempFile::new().expect("temp empty pem");

    let cases = [
        ("valid pem", valid_file.path().to_path_buf(), true),
        (
            "missing file",
            PathBuf::from("/nonexistent/ox-plugin-mcp-ca.pem"),
            false,
        ),
        ("invalid pem", invalid_file.path().to_path_buf(), false),
        ("empty pem", empty_file.path().to_path_buf(), false),
    ];

    for (label, cert_path, expect_ok) in cases {
        let cfg = HttpServerConfig {
            extra_ca_certs: vec![cert_path],
            no_proxy: true,
            ..test_http_config("https://mcp.example.com/rpc")
        };
        let result = build_http_client(&cfg).await;
        if expect_ok {
            result.unwrap_or_else(|err| panic!("case `{label}` expected Ok, got {err:?}"));
        } else {
            assert!(
                matches!(result, Err(McpError::CaCert { .. })),
                "case `{label}` expected CaCert error"
            );
        }
    }
}

#[tokio::test]
async fn resolve_http_headers_applies_precedence_and_marks_sensitive() {
    let mut bearer_file = NamedTempFile::new().expect("temp bearer file");
    writeln!(bearer_file, "  bearer-from-file  ").expect("write bearer");

    let mut key_file = NamedTempFile::new().expect("temp key file");
    writeln!(key_file, "  key-from-file  ").expect("write key");

    let mut auth_header_file = NamedTempFile::new().expect("temp auth header file");
    writeln!(auth_header_file, "Bearer from-header-file").expect("write auth header");

    let auth_cmd = vec!["echo".to_owned(), " token-from-cmd ".to_owned()];

    let cmd_cfg = HttpServerConfig {
        header_files: BTreeMap::from([("X-Api-Key".to_owned(), key_file.path().to_path_buf())]),
        auth_command: Some(auth_cmd.clone()),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    let cmd_headers = resolve_http_headers(&cmd_cfg)
        .await
        .expect("resolve auth_command headers");
    let auth_val = cmd_headers
        .get(&AUTHORIZATION)
        .expect("Authorization header");
    assert_eq!(auth_val.to_str().expect("utf8"), "Bearer token-from-cmd");
    assert!(auth_val.is_sensitive());
    let key_val = cmd_headers
        .get(&HeaderName::from_static("x-api-key"))
        .expect("X-Api-Key header");
    assert_eq!(key_val.to_str().expect("utf8"), "key-from-file");
    assert!(key_val.is_sensitive());

    let bearer_cfg = HttpServerConfig {
        bearer_token_file: Some(bearer_file.path().to_path_buf()),
        auth_command: Some(vec!["false".to_owned()]),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    let bearer_headers = resolve_http_headers(&bearer_cfg)
        .await
        .expect("bearer_token_file suppresses auth_command");
    assert_eq!(
        bearer_headers
            .get(&AUTHORIZATION)
            .expect("Authorization")
            .to_str()
            .expect("utf8"),
        "Bearer bearer-from-file"
    );

    let precedence_cfg = HttpServerConfig {
        headers: BTreeMap::from([("x-api-key".to_owned(), "inline-key".to_owned())]),
        header_files: BTreeMap::from([
            (
                "X-Api-Key".to_owned(),
                PathBuf::from("/nonexistent/ignored"),
            ),
            (
                "Authorization".to_owned(),
                auth_header_file.path().to_path_buf(),
            ),
        ]),
        bearer_token_file: Some(PathBuf::from("/nonexistent/ignored-bearer")),
        auth_command: Some(auth_cmd),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    let precedence_headers = resolve_http_headers(&precedence_cfg)
        .await
        .expect("resolve with precedence");
    assert_eq!(
        precedence_headers
            .get(&HeaderName::from_static("x-api-key"))
            .expect("X-Api-Key")
            .to_str()
            .expect("utf8"),
        "inline-key"
    );
    assert_eq!(
        precedence_headers
            .get(&AUTHORIZATION)
            .expect("Authorization")
            .to_str()
            .expect("utf8"),
        "Bearer from-header-file"
    );
    assert!(precedence_headers.values().all(HeaderValue::is_sensitive));
}

#[tokio::test]
async fn resolve_http_headers_reports_secret_file_and_auth_command_errors() {
    let mut blank_file = NamedTempFile::new().expect("temp blank file");
    writeln!(blank_file, "   \t ").expect("write blank");

    let missing_cfg = HttpServerConfig {
        bearer_token_file: Some(PathBuf::from("/nonexistent/ox-plugin-mcp-secret")),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    assert!(matches!(
        resolve_http_headers(&missing_cfg).await,
        Err(McpError::SecretFile { ref key, .. }) if key == "bearer_token_file"
    ));

    let blank_cfg = HttpServerConfig {
        header_files: BTreeMap::from([("X-Api-Key".to_owned(), blank_file.path().to_path_buf())]),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    assert!(matches!(
        resolve_http_headers(&blank_cfg).await,
        Err(McpError::SecretFile { ref key, .. }) if key == "X-Api-Key"
    ));

    let failing_cmd_cfg = HttpServerConfig {
        auth_command: Some(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "printf 'SYNTHETIC_STDOUT_TOKEN_12345'; printf 'SYNTHETIC_STDERR_TOKEN_12345' >&2; exit 2"
                .to_owned(),
        ]),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    let err = resolve_http_headers(&failing_cmd_cfg)
        .await
        .expect_err("non-zero auth_command should fail");
    let rendered = format!("{err} / {err:?}");
    match err {
        McpError::AuthCommand { ref reason } => {
            assert!(reason.contains("exited with"), "got `{reason}`");
            assert!(
                !rendered.contains("SYNTHETIC_STDOUT_TOKEN_12345"),
                "stdout leaked into error: `{rendered}`"
            );
            assert!(
                !rendered.contains("SYNTHETIC_STDERR_TOKEN_12345"),
                "stderr leaked into error: `{rendered}`"
            );
        }
        other => panic!("expected AuthCommand error, got {other:?}"),
    }

    let empty_cmd_cfg = HttpServerConfig {
        auth_command: Some(vec!["echo".to_owned(), "   ".to_owned()]),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    assert!(matches!(
        resolve_http_headers(&empty_cmd_cfg).await,
        Err(McpError::AuthCommand { .. })
    ));

    let timeout_cmd_cfg = HttpServerConfig {
        auth_command: Some(vec!["sleep".to_owned(), "5".to_owned()]),
        timeout_ms: Some(100),
        ..test_http_config("https://mcp.example.com/rpc")
    };
    assert!(matches!(
        resolve_http_headers(&timeout_cmd_cfg).await,
        Err(McpError::Timeout { ref method, .. }) if method == "auth_command"
    ));
}

#[tokio::test]
async fn resolve_stdio_env_and_clear_proxy_apply_precedence() {
    let mut token_file = NamedTempFile::new().expect("temp token file");
    writeln!(token_file, "  secret-from-file  ").expect("write token");

    let cfg = StdioServerConfig {
        env: BTreeMap::from([
            ("OVERRIDE_KEY".to_owned(), "from-env".to_owned()),
            (
                "HTTP_PROXY".to_owned(),
                "http://explicit-proxy:8080".to_owned(),
            ),
        ]),
        env_files: BTreeMap::from([
            ("FILE_KEY".to_owned(), token_file.path().to_path_buf()),
            (
                "OVERRIDE_KEY".to_owned(),
                PathBuf::from("/nonexistent/ignored"),
            ),
        ]),
        clear_proxy: true,
        ..test_stdio_config(CommandSpec::Single("echo".to_owned()))
    };

    let resolved = resolve_stdio_env(&cfg).await.expect("resolve stdio env");
    assert_eq!(
        resolved.get("FILE_KEY").map(String::as_str),
        Some("secret-from-file")
    );
    assert_eq!(
        resolved.get("OVERRIDE_KEY").map(String::as_str),
        Some("from-env")
    );

    let cmd = build_stdio_command("echo", &[], &cfg, resolved);
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.as_std().get_envs().collect();
    for var in PROXY_ENV_VARS {
        if var == "HTTP_PROXY" {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&Some(OsStr::new("http://explicit-proxy:8080")))
            );
        } else {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&None),
                "expected `{var}` to be removed"
            );
        }
    }
    assert_eq!(
        envs.get(OsStr::new("FILE_KEY")),
        Some(&Some(OsStr::new("secret-from-file")))
    );
}

#[tokio::test]
async fn stdio_client_ignores_notifications_and_blank_lines() {
    let mock_mcp = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mock_mcp.sh")
        .to_string_lossy()
        .into_owned();
    let noisy_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec![
        "sh".into(),
        mock_mcp,
        "noisy".into(),
    ])));

    let client = McpClient::connect("noisy", &noisy_cfg, None)
        .await
        .expect("noisy server handshake should succeed");
    client.shutdown().await;
}

#[tokio::test]
async fn stdio_client_fails_on_premature_eof() {
    let eof_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec!["true".into()])));

    let err = McpClient::connect("eof", &eof_cfg, None)
        .await
        .err()
        .expect("eof should fail");
    assert!(matches!(err, McpError::Initialize { .. }));
}

#[tokio::test]
async fn stdio_client_times_out_on_stalled_server() {
    let timeout_cfg = McpServerConfig::Stdio(StdioServerConfig {
        timeout_ms: Some(50),
        ..test_stdio_config(CommandSpec::List(vec!["sleep".into(), "5".into()]))
    });

    let err = McpClient::connect("timeout", &timeout_cfg, None)
        .await
        .err()
        .expect("stalled server should time out");
    assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));
}

#[tokio::test]
async fn drain_child_stderr_skips_blank_bounds_tail_and_caps_oversized_lines() {
    let mut input = String::from("\n   \t  \n");
    for idx in 1..=(MAX_STDERR_TAIL_LINES + 2) {
        _ = writeln!(input, "line {idx}");
    }
    let oversized = format!(
        "{}{}\nafter-oversized\n",
        "x".repeat(MAX_STDERR_LINE_BYTES),
        "y".repeat(64)
    );
    input.push_str(&oversized);

    let (mut writer, reader) = tokio::io::duplex(MAX_STDERR_LINE_BYTES * 2);
    let write_task = tokio::spawn(async move {
        writer
            .write_all(input.as_bytes())
            .await
            .expect("write mock child stderr");
    });

    let tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
        MAX_STDERR_TAIL_LINES,
    )));
    drain_child_stderr(reader, "demo".to_owned(), Arc::clone(&tail)).await;
    write_task.await.expect("writer task");

    let captured: Vec<String> = tail.lock().expect("lock tail").iter().cloned().collect();
    assert_eq!(captured.len(), MAX_STDERR_TAIL_LINES);
    assert_eq!(captured[0], "line 5");
    assert_eq!(captured[MAX_STDERR_TAIL_LINES - 3], "line 12");
    assert_eq!(
        captured[MAX_STDERR_TAIL_LINES - 2].len(),
        MAX_STDERR_LINE_BYTES
    );
    assert!(
        captured[MAX_STDERR_TAIL_LINES - 2]
            .bytes()
            .all(|b| b == b'x')
    );
    assert_eq!(captured[MAX_STDERR_TAIL_LINES - 1], "after-oversized");
}

#[test]
fn convert_call_tool_result_flattens_content_blocks() {
    let parsed: CallToolResult = serde_json::from_value(json!({
        "content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "mimeType": "image/png", "data": "abc"},
            {"type": "audio", "mimeType": "audio/wav", "data": "xyz"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
            {"type": "resource", "resource": {"uri": "file:///bin.dat", "blob": "AAAA"}},
            {"type": "resource_link", "uri": "file:///link.txt", "name": "link.txt"}
        ],
        "isError": true
    }))
    .expect("parse result");
    let mapped = convert_call_tool_result(parsed);
    let expected = indoc! {"
        hello
        [image: image/png]
        [audio: audio/wav]
        body
        [resource: file:///bin.dat]
        [resource: file:///link.txt]"
    };
    assert_eq!(mapped.content, expected);
    assert!(mapped.is_error);
    assert_eq!(
        mapped.display,
        serde_json::to_value(ToolDisplay {
            summary: None,
            preview: None,
            blocks: vec![DisplayBlock::Text {
                title: None,
                content: expected.into(),
                is_error: true,
                truncated: false,
                omitted_lines: None,
            }],
        })
        .ok()
    );
}

#[test]
fn convert_call_tool_result_uses_structured_content_as_fallback() {
    let detail = json!({"status": "failed", "count": 3});
    let structured_only: CallToolResult = serde_json::from_value(json!({
        "content": [],
        "structuredContent": detail,
        "isError": true
    }))
    .expect("parse structured-only result");
    let with_text: CallToolResult = serde_json::from_value(json!({
        "content": [{"type": "text", "text": "summary"}],
        "structuredContent": {"status": "ok"}
    }))
    .expect("parse result with both content and structuredContent");

    let mapped = convert_call_tool_result(structured_only);
    let mapped_with_text = convert_call_tool_result(with_text);

    assert_eq!(
        serde_json::from_str::<Value>(&mapped.content).unwrap(),
        detail
    );
    assert!(mapped.is_error);
    assert_eq!(mapped_with_text.content, "summary");
}

#[test]
fn build_mcp_display_selects_code_text_or_none() {
    let cases = [
        (
            "valid_json",
            r#"{"a":1,"b":[2,3]}"#,
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("7 lines".into()),
                blocks: vec![DisplayBlock::Code {
                    lang: Some("json".into()),
                    title: None,
                    start_line: None,
                    content: indoc! {r#"
                        {
                          "a": 1,
                          "b": [
                            2,
                            3
                          ]
                        }"#
                    }
                    .into(),
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        (
            "plain_text",
            "pong",
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("1 line".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: "pong".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        (
            "invalid_json_falls_back_to_text",
            "{not valid json",
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("1 line".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: "{not valid json".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        ("empty_returns_none", "", false, None),
    ];

    for (name, content, is_error, expected) in cases {
        assert_eq!(
            build_mcp_display(content, is_error),
            expected,
            "case `{name}`"
        );
    }
}

#[test]
fn build_mcp_display_truncates_over_max_display_lines() {
    let long_text = (0..MAX_DISPLAY_LINES + 15)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let display = build_mcp_display(&long_text, false).expect("truncated display");

    assert_eq!(
        display.preview.as_deref(),
        Some(format!("{} lines", MAX_DISPLAY_LINES + 15).as_str())
    );
    match display.blocks.as_slice() {
        [
            DisplayBlock::Text {
                content,
                is_error,
                truncated,
                omitted_lines,
                ..
            },
        ] => {
            assert_eq!(content.lines().count(), MAX_DISPLAY_LINES);
            assert!(!is_error);
            assert!(*truncated);
            assert_eq!(*omitted_lines, Some(15));
        }
        other => panic!("expected truncated Text block, got {other:?}"),
    }
}

fn test_http_config(url: impl Into<String>) -> HttpServerConfig {
    HttpServerConfig {
        url: url.into(),
        headers: BTreeMap::new(),
        header_files: BTreeMap::new(),
        bearer_token_file: None,
        auth_command: None,
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        defer_tools: None,
    }
}

fn test_stdio_config(command: CommandSpec) -> StdioServerConfig {
    StdioServerConfig {
        command,
        args: Vec::new(),
        env: BTreeMap::new(),
        env_files: BTreeMap::new(),
        clear_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        defer_tools: None,
    }
}
