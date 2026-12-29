use std::collections::BTreeMap;
use std::io::Write as _;

use indoc::indoc;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use serde_json::json;
use tempfile::{NamedTempFile, TempDir};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::*;
use super::test_http_config;
use crate::auth::token_store::{StoredToken, TokenStore, token_store_key};
use crate::config::{HttpServerConfig, OAuthConfig};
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

    let client = McpClient::connect("remote", &config, None, &CancellationToken::new())
        .await
        .expect("connect http");
    let tools = client
        .list_tools(true, false, None)
        .await
        .expect("list tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "remote__ping");
    assert!(tools[0].deferred);

    let eager_tools = client
        .list_tools(false, false, None)
        .await
        .expect("list eager tools");
    assert_eq!(eager_tools.len(), 1);
    assert!(!eager_tools[0].deferred);

    let result = client
        .call_tool("ping", json!({}), &CancellationToken::new())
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
    let client = McpClient::connect("svc", &config, None, &CancellationToken::new())
        .await
        .expect("connect http");
    let tools = client
        .list_tools(false, false, None)
        .await
        .expect("list tools");

    let by_name: BTreeMap<&str, (bool, bool)> = tools
        .iter()
        .map(|tool| (tool.name.as_str(), (tool.read_only, tool.parallel_safe)))
        .collect();
    assert_eq!(
        by_name,
        BTreeMap::from([
            ("svc__mutate", (false, false)),
            ("svc__query", (true, true)),
            ("svc__unannotated", (false, false)),
        ])
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool.parallel_safe == tool.read_only)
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

    let client = McpClient::connect("http-test", &config, None, &CancellationToken::new())
        .await
        .expect("connect http");
    let result = client
        .call_tool("ping", json!({}), &CancellationToken::new())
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
        let client = McpClient::connect("http-test", &config, None, &CancellationToken::new())
            .await
            .unwrap_or_else(|err| panic!("same-origin {status} should succeed: {err:?}"));
        let reply = client
            .call_tool("ping", json!({}), &CancellationToken::new())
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
    let stopped_302 =
        McpClient::connect("http-test", &config_302, None, &CancellationToken::new()).await;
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

    let result =
        McpClient::connect("http-test", &config_cross, None, &CancellationToken::new()).await;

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

    let err = McpClient::connect("http-test", &config, None, &CancellationToken::new())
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
    let cancel = CancellationToken::new();
    let cmd_headers = resolve_http_headers(&cmd_cfg)
        .await
        .expect("resolve static headers");
    assert!(
        !cmd_headers.contains_key(&AUTHORIZATION),
        "auth_command is attached dynamically by AuthenticatingHttpClient"
    );
    let token = crate::mcp::run_auth_command(&auth_cmd, cmd_cfg.startup_timeout(), &cancel)
        .await
        .expect("run auth_command");
    assert_eq!(token, "token-from-cmd");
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
    let cancel = CancellationToken::new();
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

    let failing_cmd = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        "printf 'SYNTHETIC_STDOUT_TOKEN_12345'; printf 'SYNTHETIC_STDERR_TOKEN_12345' >&2; exit 2"
            .to_owned(),
    ];
    let err = crate::mcp::run_auth_command(&failing_cmd, Duration::from_secs(5), &cancel)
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

    let empty_cmd = vec!["echo".to_owned(), "   ".to_owned()];
    assert!(matches!(
        crate::mcp::run_auth_command(&empty_cmd, Duration::from_secs(5), &cancel).await,
        Err(McpError::AuthCommand { .. })
    ));

    let timeout_cmd = vec!["sleep".to_owned(), "5".to_owned()];
    assert!(matches!(
        crate::mcp::run_auth_command(&timeout_cmd, Duration::from_millis(100), &cancel).await,
        Err(McpError::Timeout { ref method, .. }) if method == "auth_command"
    ));

    let cancelled = CancellationToken::new();
    let cancel_trigger = cancelled.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_trigger.cancel();
    });
    assert!(matches!(
        crate::mcp::run_auth_command(&timeout_cmd, Duration::from_secs(5), &cancelled).await,
        Err(McpError::Cancelled)
    ));
}

#[tokio::test]
async fn http_client_refreshes_auth_command_once_on_401_and_does_not_loop() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let counter_path = dir.path().join("calls.txt");
    let script_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_counter.sh");

    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|req: &wiremock::Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let method_name = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();

            if method_name == "tools/list" && auth == "Bearer tok-1" {
                return ResponseTemplate::new(401)
                    .insert_header("www-authenticate", r#"Bearer error="invalid_token""#);
            }
            if method_name == "tools/call" {
                // Always return 401 to verify we retry at most once and never loop.
                return ResponseTemplate::new(401)
                    .insert_header("www-authenticate", r#"Bearer error="invalid_token""#);
            }

            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method_name {
                "initialize" => super::init_ok_response(&id),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "ping",
                            "description": "Ping",
                            "inputSchema": { "type": "object" }
                        }]
                    }
                })),
                _ => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                })),
            }
        })
        .mount(&server)
        .await;

    let cfg = McpServerConfig::Http(HttpServerConfig {
        auth_command: Some(vec![
            script_path.to_string_lossy().into_owned(),
            counter_path.to_string_lossy().into_owned(),
        ]),
        auth_command_ttl_secs: Some(300),
        ..test_http_config(format!("{}/mcp", server.uri()))
    });

    let client = McpClient::connect("remote", &cfg, None, &CancellationToken::new())
        .await
        .expect("connect with initial tok-1");
    assert_eq!(
        std::fs::read_to_string(&counter_path)
            .expect("count")
            .trim(),
        "1"
    );

    // tools/list gets 401 on tok-1, refreshes to tok-2, and succeeds on retry.
    let tools = client
        .list_tools(false, false, None)
        .await
        .expect("list_tools recovers after 401 refresh");
    assert_eq!(tools.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&counter_path)
            .expect("count")
            .trim(),
        "2"
    );

    // tools/call always returns 401: refreshes once to tok-3 and stops without looping.
    let err = client
        .call_tool("ping", json!({}), &CancellationToken::new())
        .await
        .expect_err("persistent 401 must fail after single retry");
    assert!(
        matches!(err, McpError::Service { .. }),
        "expected McpError::Service for persistent 401, got: {err:?}"
    );
    let rendered = err.to_string();
    assert!(
        rendered.contains("401") || rendered.contains("Auth") || rendered.contains("auth"),
        "expected 401/auth detail in error, got: {rendered}"
    );
    assert_eq!(
        std::fs::read_to_string(&counter_path)
            .expect("count")
            .trim(),
        "3"
    );

    client.shutdown().await;
}

#[tokio::test]
async fn http_connect_enforces_startup_timeout_on_oauth_refresh() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({
                    "access_token": "slow-token",
                    "expires_in": 3600
                })),
        )
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let base_uri = server.uri();
    let mcp_url = format!("{base_uri}/mcp");
    let key = token_store_key(&mcp_url, Some("cid"));
    store
        .save(
            &key,
            StoredToken {
                access_token: "expired-tok".to_owned(),
                refresh_token: Some("rt-1".to_owned()),
                expires_at: Some(1),
                ttl_secs: Some(3600),
                client_id: Some("cid".to_owned()),
                client_secret: None,
                token_endpoint: Some(format!("{base_uri}/token")),
                scopes: None,
            },
        )
        .await
        .expect("seed expired oauth token");

    let cfg = HttpServerConfig {
        oauth: Some(OAuthConfig {
            client_id: Some("cid".to_owned()),
            ..OAuthConfig::default()
        }),
        ..test_http_config(mcp_url)
    };
    let err = McpClient::connect_http_with_policy(
        "oauth-slow",
        &cfg,
        Some(Duration::from_millis(80)),
        ReconnectPolicy {
            max_attempts: 1,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(10),
        },
        Some(store),
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("slow oauth refresh must time out within startup_timeout");

    assert!(
        matches!(err, McpError::Timeout { ref method, .. } if method == "oauth_refresh"),
        "expected oauth_refresh timeout error, got: {err:?}"
    );
}
