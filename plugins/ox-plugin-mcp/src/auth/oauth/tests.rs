use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::discovery::{
    AuthorizationServerMetadata, allows_loopback_http, discover_endpoints,
    resolve_protected_resource_issuer, validate_authorization_server_metadata,
    validate_oauth_endpoint_url,
};
use super::provider::needs_refresh;
use super::token::{AuthCodeExchange, exchange_authorization_code};
use super::{
    OAuthError, OAuthTokenProvider, constant_time_eq, generate_pkce_pair,
    run_interactive_auth_with_options, unix_now_secs,
};
use crate::auth::token_store::{StoredToken, TokenStore, token_store_key};
use crate::config::OAuthConfig;
use crate::mcp::McpError;

#[test]
fn validate_oauth_endpoint_url_enforces_https_and_loopback_policy() {
    assert!(
        validate_oauth_endpoint_url("https://auth.example.com/authorize", "auth", false).is_ok()
    );
    assert!(validate_oauth_endpoint_url("http://127.0.0.1:8080/token", "token", true).is_ok());
    assert!(validate_oauth_endpoint_url("http://localhost:3000/token", "token", true).is_ok());
    assert!(validate_oauth_endpoint_url("http://[::1]:3000/token", "token", true).is_ok());

    for loopback in [
        "http://127.0.0.1:8080/token",
        "http://localhost:3000/token",
        "http://[::1]:3000/token",
    ] {
        let err = validate_oauth_endpoint_url(loopback, "token", false)
            .expect_err("remote https server must reject loopback http endpoints");
        assert!(matches!(err, OAuthError::InvalidUrl { .. }), "{loopback}");
    }

    let err = validate_oauth_endpoint_url("http://auth.example.com/token", "token", true)
        .expect_err("non-loopback http must be rejected");
    assert!(matches!(err, OAuthError::InvalidUrl { .. }));

    let err = validate_oauth_endpoint_url("javascript:alert(1)", "auth", true)
        .expect_err("non-http scheme must be rejected");
    assert!(matches!(err, OAuthError::InvalidUrl { .. }));

    assert!(
        !allows_loopback_http("https://mcp.example.com/rpc", &OAuthConfig::default())
            .expect("https server url")
    );
    assert!(
        allows_loopback_http("http://127.0.0.1:8080/rpc", &OAuthConfig::default())
            .expect("loopback http server url")
    );
    assert!(
        allows_loopback_http(
            "https://mcp.example.com/rpc",
            &OAuthConfig {
                authorization_server: Some("http://127.0.0.1:9000".to_owned()),
                ..OAuthConfig::default()
            }
        )
        .expect("explicit loopback authorization_server")
    );
    assert!(
        !allows_loopback_http(
            "http://127.0.0.1:8080/rpc",
            &OAuthConfig {
                authorization_server: Some("https://auth.example.com".to_owned()),
                ..OAuthConfig::default()
            }
        )
        .expect("explicit https authorization_server overrides local server")
    );
    let err = allows_loopback_http(
        "http://127.0.0.1:8080/rpc",
        &OAuthConfig {
            authorization_server: Some("http://auth.example.com".to_owned()),
            ..OAuthConfig::default()
        },
    )
    .expect_err("non-loopback http authorization_server must be rejected");
    assert!(matches!(
        err,
        OAuthError::InvalidUrl {
            label: "authorization_server",
            ..
        }
    ));
}

#[test]
fn remote_https_server_rejects_loopback_oauth_redirects_and_validates_issuer() {
    let remote_server = reqwest::Url::parse("https://mcp.example.com/rpc").expect("remote url");
    let err = resolve_protected_resource_issuer(
        &remote_server,
        vec!["http://127.0.0.1:9000".to_owned()],
        false,
    )
    .expect_err("remote https PRM redirecting authorization_servers to loopback must fail");
    assert!(matches!(
        err,
        OAuthError::InvalidUrl {
            label: "authorization_server",
            ..
        }
    ));

    let expected_issuer = reqwest::Url::parse("https://auth.example.com/tenant/").expect("issuer");
    let valid_https = AuthorizationServerMetadata {
        issuer: Some("https://auth.example.com/tenant".to_owned()),
        authorization_endpoint: "https://auth.example.com/authorize".to_owned(),
        token_endpoint: "https://auth.example.com/token".to_owned(),
        registration_endpoint: Some("https://auth.example.com/register".to_owned()),
        code_challenge_methods_supported: Some(vec!["S256".to_owned()]),
        scopes_supported: None,
    };
    validate_authorization_server_metadata(&valid_https, &expected_issuer, false)
        .expect("matching issuer with trailing slash normalization should pass");

    for (label, meta) in [
        (
            "loopback_authorize",
            AuthorizationServerMetadata {
                authorization_endpoint: "http://127.0.0.1:8080/authorize".to_owned(),
                ..valid_https.clone()
            },
        ),
        (
            "loopback_token",
            AuthorizationServerMetadata {
                token_endpoint: "http://127.0.0.1:8080/token".to_owned(),
                ..valid_https.clone()
            },
        ),
        (
            "loopback_register",
            AuthorizationServerMetadata {
                registration_endpoint: Some("http://127.0.0.1:8080/register".to_owned()),
                ..valid_https.clone()
            },
        ),
    ] {
        let err = validate_authorization_server_metadata(&meta, &expected_issuer, false)
            .expect_err(label);
        assert!(
            matches!(err, OAuthError::InvalidUrl { .. }),
            "case `{label}`"
        );
    }

    let mismatched_issuer = AuthorizationServerMetadata {
        issuer: Some("https://evil.example.com/tenant".to_owned()),
        ..valid_https.clone()
    };
    let err = validate_authorization_server_metadata(&mismatched_issuer, &expected_issuer, false)
        .expect_err("mismatched issuer must fail");
    assert!(
        matches!(err, OAuthError::Discovery(msg) if msg.contains("does not match expected issuer"))
    );

    for (label, issuer) in [("missing_issuer", None), ("blank_issuer", Some("   "))] {
        let missing = AuthorizationServerMetadata {
            issuer: issuer.map(str::to_owned),
            ..valid_https.clone()
        };
        let err = validate_authorization_server_metadata(&missing, &expected_issuer, false)
            .expect_err(label);
        assert!(
            matches!(err, OAuthError::Discovery(msg) if msg.contains("missing required `issuer`")),
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn discovery_rejects_mismatched_or_missing_issuer_and_accepts_loopback_server() {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": "https://other.example.com",
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token")
        })))
        .mount(&server)
        .await;

    let err = discover_endpoints(
        &reqwest::Client::new(),
        &format!("{uri}/mcp"),
        &OAuthConfig::default(),
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("mismatched issuer must fail discovery");
    assert!(
        matches!(err, OAuthError::Discovery(msg) if msg.contains("does not match expected issuer"))
    );

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token")
        })))
        .mount(&server)
        .await;

    let err = discover_endpoints(
        &reqwest::Client::new(),
        &format!("{uri}/mcp"),
        &OAuthConfig::default(),
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("missing issuer must fail discovery");
    assert!(matches!(err, OAuthError::Discovery(msg) if msg.contains("missing required `issuer`")));

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": format!("{uri}/"),
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token")
        })))
        .mount(&server)
        .await;

    let discovered = discover_endpoints(
        &reqwest::Client::new(),
        &format!("{uri}/mcp"),
        &OAuthConfig::default(),
        &CancellationToken::new(),
    )
    .await
    .expect("loopback http server with matching issuer and loopback endpoints succeeds");
    assert!(discovered.allow_loopback_http);
    assert_eq!(discovered.metadata.token_endpoint, format!("{uri}/token"));
}

#[tokio::test]
async fn silent_refresh_rejects_loopback_token_endpoint_for_remote_https_server() {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "should-never-be-called",
            "expires_in": 3600
        })))
        .expect(0)
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let mcp_url = "https://mcp.example.com/mcp";
    let key = token_store_key(mcp_url, Some("cid"));
    store
        .save(
            &key,
            StoredToken {
                access_token: "expired-access".to_owned(),
                refresh_token: Some("refresh-tok".to_owned()),
                expires_at: Some(1),
                ttl_secs: Some(3600),
                client_id: Some("cid".to_owned()),
                client_secret: None,
                token_endpoint: Some(format!("{uri}/token")),
                scopes: None,
            },
        )
        .await
        .expect("seed expired token");

    let provider = OAuthTokenProvider::new(
        "remote",
        mcp_url,
        OAuthConfig {
            client_id: Some("cid".to_owned()),
            ..OAuthConfig::default()
        },
        reqwest::Client::new(),
        store,
    );

    let err = provider
        .get_token(&CancellationToken::new())
        .await
        .expect_err("remote https server must reject loopback http token_endpoint on refresh");
    assert!(
        matches!(err, McpError::AuthCommand { ref reason } if reason.contains("loopback http://")),
        "expected loopback policy AuthCommand error, got: {err:?}"
    );
}

#[tokio::test]
async fn token_exchange_treats_zero_expires_in_as_immediately_expired() {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ephemeral-tok",
            "expires_in": 0
        })))
        .mount(&server)
        .await;

    let before = unix_now_secs();
    let parsed = exchange_authorization_code(
        &reqwest::Client::new(),
        &AuthCodeExchange {
            token_endpoint: &format!("{uri}/token"),
            code: "code-1",
            redirect_uri: "http://127.0.0.1:9999/callback",
            client_id: "cid",
            client_secret: None,
            code_verifier: "verifier",
            allow_loopback_http: true,
        },
        &CancellationToken::new(),
    )
    .await
    .expect("token exchange with expires_in 0 should succeed");
    let after = unix_now_secs();

    assert_eq!(parsed.ttl_secs, None);
    let expires_at = parsed
        .expires_at
        .expect("expires_in: 0 must record immediate expiry");
    assert!(expires_at >= before && expires_at <= after);
    let stored = StoredToken {
        access_token: parsed.access_token,
        refresh_token: None,
        expires_at: parsed.expires_at,
        ttl_secs: parsed.ttl_secs,
        client_id: None,
        client_secret: None,
        token_endpoint: None,
        scopes: None,
    };
    assert!(needs_refresh(&stored, after));
}

#[test]
fn pkce_and_constant_time_eq_work_as_expected() {
    let pair = generate_pkce_pair().expect("pkce");
    assert_eq!(pair.verifier.len(), 43);
    assert_eq!(pair.challenge.len(), 43);
    assert_eq!(
        pair.challenge,
        URL_SAFE_NO_PAD.encode(Sha256::digest(pair.verifier.as_bytes()))
    );

    assert!(constant_time_eq(b"abc123", b"abc123"));
    assert!(!constant_time_eq(b"abc123", b"abc124"));
    assert!(!constant_time_eq(b"abc", b"abcd"));
}

#[test]
fn needs_refresh_respects_non_refreshable_and_short_lived_tokens() {
    let non_refreshable = StoredToken {
        access_token: "tok".to_owned(),
        refresh_token: None,
        expires_at: Some(1_010),
        ttl_secs: Some(60),
        client_id: None,
        client_secret: None,
        token_endpoint: None,
        scopes: None,
    };
    assert!(
        !needs_refresh(&non_refreshable, 1_000),
        "unexpired non-refreshable token must not be proactively purged"
    );
    assert!(needs_refresh(&non_refreshable, 1_010));

    let short_refreshable = StoredToken {
        refresh_token: Some("rt".to_owned()),
        expires_at: Some(1_020),
        ttl_secs: Some(20),
        ..non_refreshable
    };
    assert!(!needs_refresh(&short_refreshable, 1_009));
    assert!(needs_refresh(&short_refreshable, 1_010));
}

#[tokio::test]
async fn interactive_auth_discovers_registers_validates_pkce_and_ignores_favicon() {
    let server = MockServer::start().await;
    let uri = server.uri();
    mount_discovery_and_dcr_mocks(&server, &uri).await;

    let captured_challenge: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
    let challenge_check = Arc::clone(&captured_challenge);

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("client_id=dcr-client-123"))
        .and(body_string_contains("code=auth-code-xyz"))
        .and(body_string_contains("code_verifier="))
        .respond_with(move |req: &wiremock::Request| {
            assert_pkce_token_request(req, &challenge_check);
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access-token",
                "refresh_token": "fresh-refresh-token",
                "expires_in": 3600,
                "token_type": "Bearer"
            }))
        })
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let client = reqwest::Client::new();
    let mcp_url = format!("{uri}/mcp");

    let (auth_url_tx, auth_url_rx) = tokio::sync::oneshot::channel::<String>();
    let callback_client = client.clone();
    let challenge_store = Arc::clone(&captured_challenge);
    let driver = tokio::spawn(async move {
        let auth_url = auth_url_rx.await.expect("receive auth url");
        let parsed = reqwest::Url::parse(&auth_url).expect("parse auth url");
        let mut redirect_uri = None;
        let mut state = None;
        let mut challenge = None;
        let mut challenge_method = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "redirect_uri" => redirect_uri = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                "code_challenge" => challenge = Some(v.into_owned()),
                "code_challenge_method" => challenge_method = Some(v.into_owned()),
                _ => {}
            }
        }
        assert_eq!(challenge_method.as_deref(), Some("S256"));
        *challenge_store.lock().expect("lock challenge") = challenge;
        let redirect_uri = redirect_uri.expect("redirect_uri");
        let state = state.expect("state");

        // Browser favicon probe must be ignored with 404 without aborting the flow.
        let favicon_url = redirect_uri.replace("/callback", "/favicon.ico");
        let fav_resp = callback_client
            .get(&favicon_url)
            .send()
            .await
            .expect("favicon request");
        assert_eq!(fav_resp.status().as_u16(), 404);

        // Real callback with matching state succeeds.
        let cb_resp = callback_client
            .get(format!("{redirect_uri}?code=auth-code-xyz&state={state}"))
            .send()
            .await
            .expect("callback request");
        assert_eq!(cb_resp.status().as_u16(), 200);
    });

    let stored = run_interactive_auth_with_options(
        &mcp_url,
        &OAuthConfig::default(),
        &client,
        &store,
        Duration::from_secs(10),
        &CancellationToken::new(),
        |url| {
            _ = auth_url_tx.send(url.to_owned());
        },
    )
    .await
    .expect("interactive auth succeeds");

    driver.await.expect("driver");
    assert_eq!(stored.access_token, "fresh-access-token");
    assert_eq!(stored.refresh_token.as_deref(), Some("fresh-refresh-token"));
    assert_eq!(stored.client_id.as_deref(), Some("dcr-client-123"));

    let key = token_store_key(&mcp_url, None);
    let reloaded = store
        .load(&key)
        .await
        .expect("reload")
        .expect("token persisted");
    assert_eq!(reloaded.access_token, "fresh-access-token");
}

#[tokio::test]
async fn interactive_auth_rejects_csrf_state_mismatch() {
    let server = MockServer::start().await;
    let uri = server.uri();

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": uri,
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token")
        })))
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let client = reqwest::Client::new();
    let oauth_cfg = OAuthConfig {
        client_id: Some("static-client".to_owned()),
        authorization_server: Some(uri.clone()),
        ..OAuthConfig::default()
    };

    let (auth_url_tx, auth_url_rx) = tokio::sync::oneshot::channel::<String>();
    let callback_client = client.clone();
    let driver = tokio::spawn(async move {
        let auth_url = auth_url_rx.await.expect("auth url");
        let parsed = reqwest::Url::parse(&auth_url).expect("parse");
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .map(|(_, v)| v.into_owned())
            .expect("redirect_uri");
        let resp = callback_client
            .get(format!("{redirect_uri}?code=abc&state=wrong-csrf-state"))
            .send()
            .await
            .expect("send bad state");
        assert_eq!(resp.status().as_u16(), 400);
    });

    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &client,
        &store,
        Duration::from_secs(10),
        &CancellationToken::new(),
        |url| {
            _ = auth_url_tx.send(url.to_owned());
        },
    )
    .await
    .expect_err("mismatched state must fail");
    driver.await.expect("driver");
    assert!(matches!(err, OAuthError::StateMismatch));
}

#[tokio::test]
async fn silent_refresh_serializes_concurrent_refreshers_and_purges_invalid_grant() {
    let server = MockServer::start().await;
    let uri = server.uri();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&refresh_calls);

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "rotated-access-1",
                    "refresh_token": "rotated-refresh-2",
                    "expires_in": 3600
                }))
            } else {
                ResponseTemplate::new(400).set_body_json(json!({
                    "error": "invalid_grant",
                    "error_description": "refresh token already consumed"
                }))
            }
        })
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let mcp_url = format!("{uri}/mcp");
    let key = token_store_key(&mcp_url, Some("cid"));

    // Seed an expired token.
    store
        .save(
            &key,
            StoredToken {
                access_token: "expired-access".to_owned(),
                refresh_token: Some("initial-refresh".to_owned()),
                expires_at: Some(1),
                ttl_secs: Some(3600),
                client_id: Some("cid".to_owned()),
                client_secret: None,
                token_endpoint: Some(format!("{uri}/token")),
                scopes: None,
            },
        )
        .await
        .expect("seed expired token");

    let oauth_cfg = OAuthConfig {
        client_id: Some("cid".to_owned()),
        authorization_server: Some(uri.clone()),
        ..OAuthConfig::default()
    };

    // Two independent providers (simulating two `ox` processes sharing the same token store)
    // race to refresh the same expired token. Only ONE token endpoint call should occur.
    let p1 = Arc::new(OAuthTokenProvider::new(
        "remote",
        &mcp_url,
        oauth_cfg.clone(),
        reqwest::Client::new(),
        store.clone(),
    ));
    let p2 = Arc::new(OAuthTokenProvider::new(
        "remote",
        &mcp_url,
        oauth_cfg.clone(),
        reqwest::Client::new(),
        store.clone(),
    ));

    let cancel = CancellationToken::new();
    let (r1, r2) = tokio::join!(p1.get_token(&cancel), p2.get_token(&cancel));
    assert_eq!(r1.expect("p1").0, "rotated-access-1");
    assert_eq!(r2.expect("p2").0, "rotated-access-1");
    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        1,
        "second provider must adopt disk token instead of double-spending refresh token"
    );

    // Now force a 401 refresh. The second mock call returns invalid_grant, which must purge
    // the stale token from disk and surface McpError::AuthRequired.
    let err = p1
        .refresh_after_401(1, &cancel)
        .await
        .expect_err("invalid_grant must require re-auth");
    assert!(matches!(err, McpError::AuthRequired { .. }));
    assert!(
        store.load(&key).await.expect("load").is_none(),
        "stale token must be purged on invalid_grant"
    );
}

#[tokio::test]
async fn interactive_auth_rejects_non_s256_metadata() {
    let server = MockServer::start().await;
    let uri = server.uri();

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": uri,
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token"),
            "code_challenge_methods_supported": ["plain"]
        })))
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let oauth_cfg = OAuthConfig {
        client_id: Some("cid".to_owned()),
        authorization_server: Some(uri.clone()),
        ..OAuthConfig::default()
    };

    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &reqwest::Client::new(),
        &store,
        Duration::from_secs(5),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect_err("non-S256 server must be rejected");
    assert!(matches!(err, OAuthError::Discovery(_)));
}

#[tokio::test]
async fn callback_validates_state_before_error_and_enforces_header_cap() {
    let (_dir, server, oauth_cfg, store) = setup_static_oauth_mock().await;
    let uri = server.uri();
    let client = reqwest::Client::new();

    // Ignore mismatched-state error probes and deny only when the state matches.
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let cb_client = client.clone();
    let driver = tokio::spawn(async move {
        let parsed = reqwest::Url::parse(&rx.await.expect("url")).expect("parse");
        let redirect_uri = query_param(&parsed, "redirect_uri");
        let state = query_param(&parsed, "state");

        let bogus = cb_client
            .get(format!("{redirect_uri}?error=access_denied&state=wrong"))
            .send()
            .await
            .expect("bogus error probe");
        assert_eq!(bogus.status().as_u16(), 400);

        let real = cb_client
            .get(format!(
                "{redirect_uri}?error=access_denied&error_description=denied&state={state}"
            ))
            .send()
            .await
            .expect("real error callback");
        assert_eq!(real.status().as_u16(), 400);
    });
    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &client,
        &store,
        Duration::from_secs(5),
        &CancellationToken::new(),
        |u| {
            _ = tx.send(u.to_owned());
        },
    )
    .await
    .expect_err("real error must return AuthorizationDenied");
    driver.await.expect("driver");
    assert!(matches!(err, OAuthError::AuthorizationDenied(msg) if msg.contains("access_denied")));

    // Oversized >8 KiB headers return 431 and abort callback.
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let driver = tokio::spawn(async move {
        let parsed = reqwest::Url::parse(&rx.await.expect("url")).expect("parse");
        let cb_url = reqwest::Url::parse(&query_param(&parsed, "redirect_uri")).expect("cb");
        let mut stream =
            tokio::net::TcpStream::connect(("127.0.0.1", cb_url.port().expect("port")))
                .await
                .expect("connect");
        let big = format!(
            "GET /callback HTTP/1.1\r\nX-Big: {}\r\n\r\n",
            "a".repeat(9000)
        );
        stream.write_all(big.as_bytes()).await.expect("write big");
        let mut resp = Vec::new();
        _ = stream.read_to_end(&mut resp).await;
        assert!(
            String::from_utf8_lossy(&resp).contains("431"),
            "expected 431 response"
        );
    });
    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &client,
        &store,
        Duration::from_secs(5),
        &CancellationToken::new(),
        |u| {
            _ = tx.send(u.to_owned());
        },
    )
    .await
    .expect_err("oversized headers must fail");
    driver.await.expect("driver");
    assert!(matches!(err, OAuthError::Callback(_)));
}

#[tokio::test]
async fn callback_handles_timeout_and_cancellation() {
    let (_dir, server, oauth_cfg, store) = setup_static_oauth_mock().await;
    let uri = server.uri();
    let client = reqwest::Client::new();

    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &client,
        &store,
        Duration::from_millis(50),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect_err("timeout expected");
    assert!(matches!(err, OAuthError::Timeout { .. }));

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        trigger.cancel();
    });
    let err = run_interactive_auth_with_options(
        &format!("{uri}/mcp"),
        &oauth_cfg,
        &client,
        &store,
        Duration::from_secs(5),
        &cancel,
        |_| {},
    )
    .await
    .expect_err("cancel expected");
    assert!(matches!(err, OAuthError::Cancelled));
}

async fn mount_discovery_and_dcr_mocks(server: &MockServer, uri: &str) {
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_servers": [uri],
            "scopes_supported": ["mcp:read"]
        })))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": uri,
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token"),
            "registration_endpoint": format!("{uri}/register"),
            "code_challenge_methods_supported": ["S256"]
        })))
        .mount(server)
        .await;

    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "client_id": "dcr-client-123"
        })))
        .mount(server)
        .await;
}

fn assert_pkce_token_request(
    req: &wiremock::Request,
    captured_challenge: &StdMutex<Option<String>>,
) {
    let form = reqwest::Url::parse(&format!(
        "http://localhost?{}",
        String::from_utf8_lossy(&req.body)
    ))
    .expect("parse form body");
    let verifier = query_param(&form, "code_verifier");
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let expected = captured_challenge
        .lock()
        .expect("lock challenge")
        .clone()
        .expect("captured challenge");
    assert_eq!(
        computed, expected,
        "PKCE S256 verifier must match challenge"
    );
}

async fn setup_static_oauth_mock() -> (TempDir, MockServer, OAuthConfig, TokenStore) {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": uri,
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token")
        })))
        .mount(&server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let store = TokenStore::new(dir.path().join("tokens.json"));
    let oauth_cfg = OAuthConfig {
        client_id: Some("cid".to_owned()),
        authorization_server: Some(uri),
        ..OAuthConfig::default()
    };
    (dir, server, oauth_cfg, store)
}

fn query_param(url: &reqwest::Url, key: &str) -> String {
    url.query_pairs().find(|(k, _)| k == key).map_or_else(
        || panic!("missing query param `{key}`"),
        |(_, v)| v.into_owned(),
    )
}
