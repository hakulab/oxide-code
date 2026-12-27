//! Out-of-process OpenAI ChatGPT/Codex OAuth provider authentication plugin for `oxide-code`.

mod config;
mod device;
mod jwt;
mod oauth;
mod provider;
mod store;

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use clap::Parser;
use ox_jsonrpc::{
    ConcurrentAction, Response, RpcError, parse_optional_params, parse_params,
    serve_ndjson_concurrent,
};
use ox_protocol::plugin::{
    AUTH_REQUIRED_ERROR_CODE, AuthAccountParams, AuthLoginParams, AuthResolveParams,
    InitializeParams, METHOD_AUTH_CHALLENGE, METHOD_AUTH_LOGIN, METHOD_AUTH_LOGOUT,
    METHOD_AUTH_RESOLVE, METHOD_AUTH_STATUS, PluginCapabilities, PluginManifest,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::config::PluginConfig;
use crate::oauth::ChallengeEmitter;
use crate::provider::{AuthProvider, ProviderError};

const PLUGIN_NAME: &str = "auth-openai";
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Parser)]
#[command(
    name = "ox-plugin-auth-openai",
    version,
    about = "OpenAI ChatGPT/Codex OAuth provider authentication plugin for oxide-code"
)]
struct Cli {}

struct RuntimeState {
    provider: Arc<AuthProvider>,
    supports_auth_challenge: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    _ = Cli::parse();
    serve(tokio::io::stdin(), tokio::io::stdout()).await
}

/// Serves concurrent NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub(crate) async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let state: Arc<StdMutex<Option<RuntimeState>>> = Arc::new(StdMutex::new(None));
    let state_dispatch = Arc::clone(&state);

    serve_ndjson_concurrent(
        reader,
        writer,
        SHUTDOWN_DRAIN_TIMEOUT,
        move |req, cancel, notifications| {
            let id = req
                .id
                .expect("serve_ndjson_concurrent filters notifications");
            let params = req.params.unwrap_or(Value::Null);

            match req.method.as_str() {
                "initialize" => match handle_initialize(params, &state_dispatch) {
                    Ok(manifest) => ConcurrentAction::Reply(Response::ok_serialize(id, &manifest)),
                    Err(err) => ConcurrentAction::Reply(Response::err(id, err)),
                },

                METHOD_AUTH_RESOLVE => {
                    let parsed =
                        match parse_params::<AuthResolveParams>(METHOD_AUTH_RESOLVE, params) {
                            Ok(p) => p,
                            Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                        };
                    let provider = match active_provider(&state_dispatch) {
                        Ok((p, _)) => p,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match provider.resolve(&parsed, &cancel).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, provider_error_to_rpc(err)),
                        }
                    }))
                }

                METHOD_AUTH_LOGIN => {
                    let parsed =
                        match parse_optional_params::<AuthLoginParams>(METHOD_AUTH_LOGIN, params) {
                            Ok(p) => p,
                            Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                        };
                    let (provider, supports_challenge) = match active_provider(&state_dispatch) {
                        Ok(pair) => pair,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    let emitter = ChallengeEmitter::new(notifications.clone(), supports_challenge);
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match provider.login(&parsed, &emitter, &cancel).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, provider_error_to_rpc(err)),
                        }
                    }))
                }

                METHOD_AUTH_STATUS => {
                    let parsed = match parse_optional_params::<AuthAccountParams>(
                        METHOD_AUTH_STATUS,
                        params,
                    ) {
                        Ok(p) => p,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    let provider = match active_provider(&state_dispatch) {
                        Ok((p, _)) => p,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match provider.status(&parsed).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, provider_error_to_rpc(err)),
                        }
                    }))
                }

                METHOD_AUTH_LOGOUT => {
                    let parsed = match parse_optional_params::<AuthAccountParams>(
                        METHOD_AUTH_LOGOUT,
                        params,
                    ) {
                        Ok(p) => p,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    let provider = match active_provider(&state_dispatch) {
                        Ok((p, _)) => p,
                        Err(err) => return ConcurrentAction::Reply(Response::err(id, err)),
                    };
                    ConcurrentAction::Spawn(Box::pin(async move {
                        match provider.logout(&parsed).await {
                            Ok(result) => Response::ok_serialize(id, &result),
                            Err(err) => Response::err(id, provider_error_to_rpc(err)),
                        }
                    }))
                }

                "shutdown" => ConcurrentAction::Shutdown(Response::ok(id, json!({}))),

                other => {
                    ConcurrentAction::Reply(Response::err(id, RpcError::method_not_found(other)))
                }
            }
        },
    )
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn handle_initialize(
    params: Value,
    state: &StdMutex<Option<RuntimeState>>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<Option<PluginConfig>> =
        parse_optional_params("initialize", params)?;
    let cfg = parsed.config.unwrap_or_default();
    let provider = AuthProvider::new(cfg).map_err(provider_error_to_rpc)?;
    let supports_auth_challenge = parsed
        .capabilities
        .host_callbacks
        .iter()
        .any(|method| method == METHOD_AUTH_CHALLENGE);

    _ = lock_unpoisoned(state).replace(RuntimeState {
        provider: Arc::new(provider),
        supports_auth_challenge,
    });

    Ok(plugin_manifest())
}

fn active_provider(
    state: &StdMutex<Option<RuntimeState>>,
) -> std::result::Result<(Arc<AuthProvider>, bool), RpcError> {
    lock_unpoisoned(state)
        .as_ref()
        .map(|rt| (Arc::clone(&rt.provider), rt.supports_auth_challenge))
        .ok_or_else(|| RpcError::internal_error("plugin has not been initialized"))
}

fn plugin_manifest() -> PluginManifest {
    let mut manifest = PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"));
    manifest.capabilities = PluginCapabilities {
        cancellation: true,
        provider_auth: true,
        ..PluginCapabilities::default()
    };
    manifest
}

fn provider_error_to_rpc(err: ProviderError) -> RpcError {
    match err {
        ProviderError::AuthRequired(msg) => RpcError::new(AUTH_REQUIRED_ERROR_CODE, msg),
        ProviderError::InvalidParams(msg) => RpcError::invalid_params(msg),
        ProviderError::Cancelled => RpcError::request_cancelled("authentication cancelled"),
        other => RpcError::internal_error(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ox_jsonrpc::{
        Notification, ParsedFrame, REQUEST_CANCELLED, Request, Response, parse_frame, read_line,
        write_message,
    };
    use ox_protocol::plugin::{
        AUTH_REQUIRED_ERROR_CODE, AuthChallengeParams, AuthLoginResult, AuthLogoutResult,
        AuthResolveResult, AuthStatusResult, HOST_METHOD_NOTICE, METHOD_AUTH_CHALLENGE,
        METHOD_AUTH_LOGIN, METHOD_AUTH_LOGOUT, METHOD_AUTH_RESOLVE, METHOD_AUTH_STATUS,
        PluginManifest, ProviderWireHints,
    };
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request as WireRequest, Respond, ResponseTemplate};

    use super::serve;

    struct TestHarness {
        reader: BufReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        next_id: u64,
    }

    impl TestHarness {
        fn spawn() -> Self {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (client_read, client_write) = tokio::io::split(client_io);
            let (server_read, server_write) = tokio::io::split(server_io);
            let server = tokio::spawn(serve(server_read, server_write));
            Self {
                reader: BufReader::new(client_read),
                writer: client_write,
                server,
                next_id: 1,
            }
        }

        async fn send_request(&mut self, method: &str, params: Value) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            write_message(&mut self.writer, &Request::new(id, method, params))
                .await
                .expect("write request");
            id
        }

        async fn send_cancel(&mut self, id: u64) {
            write_message(&mut self.writer, &Notification::cancel_request(id))
                .await
                .expect("write cancel");
        }

        async fn next_frame(&mut self) -> ParsedFrame {
            let line = read_line(&mut self.reader)
                .await
                .expect("read line")
                .expect("expected NDJSON frame before EOF");
            parse_frame(&line).expect("valid JSON-RPC frame")
        }

        async fn next_notification(&mut self) -> Request {
            match self.next_frame().await {
                ParsedFrame::Request(req) => req,
                ParsedFrame::Response(resp) => {
                    panic!("expected notification, got response: {resp:?}")
                }
            }
        }

        async fn next_response(&mut self) -> Response {
            match self.next_frame().await {
                ParsedFrame::Response(resp) => resp,
                ParsedFrame::Request(req) => {
                    panic!("expected response, got request/notification: {req:?}")
                }
            }
        }

        async fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> T {
            _ = self.send_request(method, params).await;
            let val = self
                .next_response()
                .await
                .into_result()
                .expect("RPC succeeded");
            serde_json::from_value(val).expect("decode RPC result")
        }

        async fn initialize(&mut self, callbacks: &[&str], config: Value) -> PluginManifest {
            self.call(
                "initialize",
                json!({
                    "protocol_version": 1,
                    "capabilities": {
                        "cancellation": true,
                        "host_callbacks": callbacks,
                    },
                    "config": config,
                }),
            )
            .await
        }

        async fn shutdown(mut self) {
            _ = self.send_request("shutdown", json!({})).await;
            _ = self.next_response().await;
            self.server.await.expect("server join").expect("server ok");
        }
    }

    fn make_jwt(account_id: &str, email: &str, plan: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "email": email,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": account_id,
                    "chatgpt_plan_type": plan,
                }
            })
            .to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    async fn complete_pkce_callback(challenge: &AuthChallengeParams, code: &str) {
        let auth_url = reqwest::Url::parse(
            challenge
                .verification_url
                .as_deref()
                .expect("verification_url"),
        )
        .expect("parse auth_url");
        let query: std::collections::BTreeMap<_, _> = auth_url.query_pairs().into_owned().collect();
        let cb_url = format!(
            "{}?code={code}&state={}",
            query.get("redirect_uri").expect("redirect_uri"),
            query.get("state").expect("state")
        );
        let cb_resp = reqwest::Client::new()
            .get(cb_url)
            .send()
            .await
            .expect("send callback");
        assert_eq!(cb_resp.status(), reqwest::StatusCode::OK);
    }

    fn assert_resolved_credentials(resolved: &AuthResolveResult, token: &str, account_id: &str) {
        assert_eq!(resolved.token.as_deref(), Some(token));
        assert_eq!(
            resolved
                .headers
                .get("ChatGPT-Account-Id")
                .map(String::as_str),
            Some(account_id)
        );
        assert_eq!(
            resolved.headers.get("User-Agent").map(String::as_str),
            Some(format!("oxide-code/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert_eq!(
            resolved.base_url.as_deref(),
            Some("https://chatgpt.com/backend-api/codex")
        );
        assert_eq!(
            resolved.wire_hints,
            Some(ProviderWireHints {
                omit_max_output_tokens: true,
                require_instructions: true,
            })
        );
    }

    #[tokio::test]
    async fn pkce_loopback_login_resolve_status_logout_roundtrip() {
        let mock_server = MockServer::start().await;
        let id_token = make_jwt("acct_pkce_1", "alice@example.com", "plus");
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "access-pkce-1",
                "refresh_token": "refresh-pkce-1",
                "id_token": id_token,
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let mut harness = TestHarness::spawn();
        let manifest = harness
            .initialize(
                &[METHOD_AUTH_CHALLENGE, HOST_METHOD_NOTICE],
                json!({
                    "issuer": mock_server.uri(),
                    "backend_base_url": "https://chatgpt.com/backend-api/codex",
                    "callback_host": "127.0.0.1",
                    "callback_port": 0,
                    "store_path": dir.path().join("openai-auth.json")
                }),
            )
            .await;
        assert_eq!(manifest.name, "auth-openai");
        assert!(manifest.capabilities.provider_auth);
        assert!(manifest.capabilities.cancellation);

        _ = harness
            .send_request(
                METHOD_AUTH_LOGIN,
                json!({ "method": "browser", "no_browser": true }),
            )
            .await;
        let challenge_req = harness.next_notification().await;
        assert_eq!(challenge_req.method, METHOD_AUTH_CHALLENGE);
        let challenge: AuthChallengeParams =
            serde_json::from_value(challenge_req.params.expect("challenge params"))
                .expect("decode challenge");
        complete_pkce_callback(&challenge, "auth-code-123").await;

        let login: AuthLoginResult = serde_json::from_value(
            harness
                .next_response()
                .await
                .into_result()
                .expect("login ok"),
        )
        .expect("decode login");
        assert!(login.authenticated);
        assert_eq!(login.account_id.as_deref(), Some("acct_pkce_1"));
        assert_eq!(
            login.account_label.as_deref(),
            Some("alice@example.com (plus)")
        );

        let resolved: AuthResolveResult = harness
            .call(
                METHOD_AUTH_RESOLVE,
                json!({ "provider": "openai", "wire": "openai-responses" }),
            )
            .await;
        assert_resolved_credentials(&resolved, "access-pkce-1", "acct_pkce_1");

        let status: AuthStatusResult = harness.call(METHOD_AUTH_STATUS, json!({})).await;
        assert!(status.authenticated);
        assert_eq!(status.account_id.as_deref(), Some("acct_pkce_1"));

        let logout: AuthLogoutResult = harness.call(METHOD_AUTH_LOGOUT, json!({})).await;
        assert!(logout.logged_out);

        _ = harness
            .send_request(
                METHOD_AUTH_RESOLVE,
                json!({ "provider": "openai", "wire": "openai-responses" }),
            )
            .await;
        let err = harness
            .next_response()
            .await
            .into_result()
            .expect_err("expected AUTH_REQUIRED after logout");
        assert_eq!(err.code, AUTH_REQUIRED_ERROR_CODE);

        harness.shutdown().await;
    }

    struct PendingThenReady {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for PendingThenReady {
        fn respond(&self, _request: &WireRequest) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(403)
                    .set_body_json(json!({ "error": "authorization_pending" }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "authorization_code": "device-auth-code",
                    "code_verifier": "device-verifier"
                }))
            }
        }
    }

    #[tokio::test]
    async fn device_code_login_and_cancellation() {
        let mock_server = MockServer::start().await;
        let id_token = make_jwt("acct_device_1", "bob@example.com", "team");
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": "dev_123",
                "user_code": "ABCD-1234",
                "interval": 0
            })))
            .mount(&mock_server)
            .await;

        let poll_calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .respond_with(PendingThenReady {
                calls: Arc::clone(&poll_calls),
            })
            .mount(&mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "access-device-1",
                "refresh_token": "refresh-device-1",
                "id_token": id_token,
                "expires_in": 3600
            })))
            .mount(&mock_server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("openai-auth.json");
        let mut harness = TestHarness::spawn();

        // Initialize without `auth/challenge` to verify `host/notice` fallback.
        _ = harness
            .initialize(
                &[HOST_METHOD_NOTICE],
                json!({ "issuer": mock_server.uri(), "store_path": store_path }),
            )
            .await;

        _ = harness
            .send_request(METHOD_AUTH_LOGIN, json!({ "method": "device" }))
            .await;
        let notice = harness.next_notification().await;
        assert_eq!(notice.method, HOST_METHOD_NOTICE);
        let msg = notice
            .params
            .as_ref()
            .and_then(|p| p.get("message"))
            .and_then(Value::as_str)
            .expect("notice message");
        assert!(msg.contains("ABCD-1234"));

        let login: AuthLoginResult = serde_json::from_value(
            harness
                .next_response()
                .await
                .into_result()
                .expect("device login ok"),
        )
        .expect("decode login");
        assert!(login.authenticated);
        assert_eq!(login.account_id.as_deref(), Some("acct_device_1"));
        assert!(poll_calls.load(Ordering::SeqCst) >= 2);

        // Verify $/cancelRequest aborts in-flight device polling.
        let slow_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": "dev_slow",
                "user_code": "WAIT-9999",
                "interval": 60
            })))
            .mount(&slow_server)
            .await;
        _ = harness
            .initialize(
                &[METHOD_AUTH_CHALLENGE],
                json!({ "issuer": slow_server.uri(), "store_path": store_path }),
            )
            .await;

        let req_id = harness
            .send_request(METHOD_AUTH_LOGIN, json!({ "method": "device" }))
            .await;
        assert_eq!(
            harness.next_notification().await.method,
            METHOD_AUTH_CHALLENGE
        );
        harness.send_cancel(req_id).await;
        let cancel_err = harness
            .next_response()
            .await
            .into_result()
            .expect_err("expected cancelled error");
        assert_eq!(cancel_err.code, REQUEST_CANCELLED);

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn addr_in_use_falls_back_to_device_in_auto_and_errors_in_browser_mode() {
        let occupied = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind occupied port");
        let occupied_port = occupied.local_addr().expect("local_addr").port();

        let mock_server = MockServer::start().await;
        let id_token = make_jwt("acct_fallback", "fallback@example.com", "plus");
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/usercode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_auth_id": "dev_fallback",
                "user_code": "FALL-BACK",
                "interval": 0
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/deviceauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "authorization_code": "fallback-code",
                "code_verifier": "fallback-verifier"
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "access-fallback",
                "refresh_token": "refresh-fallback",
                "id_token": id_token,
                "expires_in": 3600
            })))
            .mount(&mock_server)
            .await;

        let dir = TempDir::new().expect("tempdir");
        let mut harness = TestHarness::spawn();
        _ = harness
            .initialize(
                &[METHOD_AUTH_CHALLENGE],
                json!({
                    "issuer": mock_server.uri(),
                    "callback_host": "127.0.0.1",
                    "callback_port": occupied_port,
                    "store_path": dir.path().join("openai-auth.json")
                }),
            )
            .await;

        _ = harness
            .send_request(
                METHOD_AUTH_LOGIN,
                json!({ "method": "browser", "no_browser": true }),
            )
            .await;
        let browser_err = harness
            .next_response()
            .await
            .into_result()
            .expect_err("browser mode must fail when port is occupied");
        assert!(browser_err.message.contains("--device"));

        _ = harness
            .send_request(
                METHOD_AUTH_LOGIN,
                json!({ "method": "auto", "no_browser": true }),
            )
            .await;
        let challenge_req = harness.next_notification().await;
        assert_eq!(challenge_req.method, METHOD_AUTH_CHALLENGE);
        let challenge: AuthChallengeParams =
            serde_json::from_value(challenge_req.params.expect("challenge params"))
                .expect("decode challenge");
        assert_eq!(challenge.user_code.as_deref(), Some("FALL-BACK"));

        let login: AuthLoginResult = serde_json::from_value(
            harness
                .next_response()
                .await
                .into_result()
                .expect("auto fallback ok"),
        )
        .expect("decode login");
        assert!(login.authenticated);
        assert_eq!(login.account_id.as_deref(), Some("acct_fallback"));

        harness.shutdown().await;
        drop(occupied);
    }
}
