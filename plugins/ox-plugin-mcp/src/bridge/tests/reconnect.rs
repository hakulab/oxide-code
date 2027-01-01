use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;
use wiremock::MockServer;

use super::super::McpBridge;
use super::{TestBridge, http_server_config};
use crate::config::{McpConfig, McpServerConfig};
use crate::protocol::{
    METHOD_SERVICE_RESTART, PluginManifest, PluginServiceState, RpcRequest, ServiceRestartResult,
};
use crate::test_support::{
    AsyncMcpResponse, AsyncMcpTestServer, MockMcpServerBuilder, mcp_init_reply, mcp_text_reply,
};

#[tokio::test]
async fn service_restart_reconnects_single_server_without_disturbing_siblings() {
    let healthy_server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/healthy")
        .tool("ping", "Healthy ping")
        .mount(&healthy_server)
        .await;

    let flaky_server = MockServer::start().await;
    let mut servers = BTreeMap::new();
    servers.insert(
        "healthy".to_owned(),
        http_server_config(format!("{}/healthy", healthy_server.uri())),
    );
    servers.insert(
        "flaky".to_owned(),
        http_server_config(format!("{}/flaky", flaky_server.uri())),
    );

    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    let init_resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("deserialize manifest");
    assert!(init_manifest.capabilities.service_restart);
    assert_eq!(init_manifest.tools.len(), 1);
    assert_eq!(init_manifest.tools[0].name, "healthy__ping");
    let flaky_init = init_manifest
        .services
        .iter()
        .find(|s| s.name == "flaky")
        .expect("flaky service");
    assert_eq!(flaky_init.state, PluginServiceState::Failed);

    MockMcpServerBuilder::new()
        .path("/flaky")
        .tool("recover", "Recovered tool")
        .mount(&flaky_server)
        .await;

    let restart_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "flaky" }),
        ))
        .await;
    let restart_result: ServiceRestartResult =
        serde_json::from_value(restart_resp.result.expect("result")).expect("ServiceRestartResult");
    assert_eq!(restart_result.service.name, "flaky");
    assert_eq!(restart_result.service.state, PluginServiceState::Ready);
    assert_eq!(restart_result.service.summary.as_deref(), Some("1 tool"));
    assert_eq!(restart_result.service.error, None);

    let updated = restart_result.manifest.expect("updated manifest");
    let tool_names: Vec<&str> = updated.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["flaky__recover", "healthy__ping"]);
    assert!(
        updated
            .services
            .iter()
            .all(|s| s.state == PluginServiceState::Ready)
    );

    for (id, params) in [(3, json!({ "name": "nonexistent" })), (4, json!({}))] {
        let resp = bridge
            .handle_request(RpcRequest::new(id, METHOD_SERVICE_RESTART, params))
            .await;
        assert_eq!(resp.error.expect("error").code, ox_jsonrpc::INVALID_PARAMS);
    }

    flaky_server.reset().await;
    let failed_resp = bridge
        .handle_request(RpcRequest::new(
            5,
            METHOD_SERVICE_RESTART,
            json!({ "name": "flaky" }),
        ))
        .await;
    let failed_result: ServiceRestartResult =
        serde_json::from_value(failed_resp.result.expect("result"))
            .expect("failed ServiceRestartResult");
    assert_eq!(failed_result.service.state, PluginServiceState::Failed);
    assert!(failed_result.service.error.is_some());

    bridge.shutdown().await;
}

#[tokio::test]
async fn service_restart_validates_name_before_lazy_init_and_avoids_double_connect() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let init_calls_hook = Arc::clone(&init_calls);
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    init_calls_hook.fetch_add(1, Ordering::SeqCst);
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    }))
                }
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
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
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(&server)
        .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    let unknown_resp = bridge
        .handle_request(RpcRequest::new(
            1,
            METHOD_SERVICE_RESTART,
            json!({ "name": "nonexistent" }),
        ))
        .await;
    let unknown_err = unknown_resp.error.expect("unknown server error");
    assert_eq!(unknown_err.code, ox_jsonrpc::INVALID_PARAMS);
    assert_eq!(init_calls.load(Ordering::SeqCst), 0);
    assert!(!bridge.lock().await.initialized);

    let restart_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "svc" }),
        ))
        .await;
    let result: ServiceRestartResult =
        serde_json::from_value(restart_resp.result.expect("result")).expect("ServiceRestartResult");
    assert_eq!(result.service.name, "svc");
    assert_eq!(result.service.state, PluginServiceState::Ready);
    assert_eq!(result.service.summary.as_deref(), Some("1 tool"));
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    bridge.shutdown().await;
}

#[tokio::test]
async fn mcp_reconnect_reports_failure_unknown_empty_and_shutdown_rejection() {
    let empty_bridge = TestBridge::new(McpConfig::default());
    let resp = empty_bridge
        .handle_request(RpcRequest::new(
            1,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect ghost" }),
        ))
        .await;
    let err = resp
        .error
        .expect("unknown server on empty config must fail");
    assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
    assert!(
        err.message.contains("no MCP servers are configured"),
        "unexpected error: {}",
        err.message
    );
    empty_bridge.shutdown().await;

    let dead_server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .mount(&dead_server)
        .await;
    let mut servers = BTreeMap::new();
    servers.insert("dead".to_owned(), http_server_config(dead_server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });
    _ = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({ "protocol_version": 1 }),
        ))
        .await;

    let fail_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect dead" }),
        ))
        .await;
    let output: ox_protocol::plugin::PluginCommandOutput =
        serde_json::from_value(fail_resp.result.expect("result")).expect("PluginCommandOutput");
    assert!(
        output
            .content
            .starts_with("Failed to reconnect MCP server `dead`:"),
        "unexpected summary: {}",
        output.content
    );
    let manifest = output
        .manifest
        .expect("manifest should accompany reconnect");
    assert_eq!(manifest.services[0].state, PluginServiceState::Failed);

    bridge.shutdown().await;

    let post_shutdown_cmd = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let cmd_err = post_shutdown_cmd
        .error
        .expect("reconnect after shutdown must fail");
    assert_eq!(cmd_err.code, ox_jsonrpc::INVALID_REQUEST);
    assert!(cmd_err.message.contains("shutting down"));

    let post_shutdown_restart = bridge
        .handle_request(RpcRequest::new(
            4,
            METHOD_SERVICE_RESTART,
            json!({ "name": "dead" }),
        ))
        .await;
    let restart_err = post_shutdown_restart
        .error
        .expect("service/restart after shutdown must fail");
    assert_eq!(restart_err.code, ox_jsonrpc::INVALID_REQUEST);
    assert!(restart_err.message.contains("shutting down"));
}

#[tokio::test]
async fn http_reconnect_deduplicates_stale_expected_client_and_surfaces_failed_prompt_retry() {
    let fail_init = Arc::new(AtomicBool::new(false));
    let server = MockServer::start().await;
    let init_calls = mount_prompt_reconnect_server(&server, Arc::clone(&fail_init)).await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });
    let init_resp = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({ "protocol_version": 1 }),
        ))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("PluginManifest");
    assert_eq!(
        init_manifest.services[0].state,
        PluginServiceState::Ready,
        "svc should connect: {:?}",
        init_manifest.services[0]
    );
    let first_client = Arc::clone(
        bridge
            .lock()
            .await
            .clients
            .get("svc")
            .expect("svc client should be connected"),
    );

    // Reconnect via service/restart replaces the client, so a stale caller passing `first_client`
    // must observe the already-refreshed service without triggering another `initialize`.
    let restart_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "svc" }),
        ))
        .await;
    assert!(restart_resp.result.is_some());
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    let mut logs = Vec::new();
    let (dedup_status, _) =
        McpBridge::reconnect_server(&bridge.0, "svc", Some(&first_client), &mut logs, None)
            .await
            .expect("stale expected client should short-circuit");
    assert_eq!(dedup_status.state, PluginServiceState::Ready);
    assert_eq!(
        init_calls.load(Ordering::SeqCst),
        2,
        "stale expected client must not trigger a duplicate reconnect"
    );

    // Now force reconnect `initialize` to fail (401) when `prompts/get` hits a transient 503.
    // Prompt invocation must fail with the reconnect error instead of retrying a dead client.
    fail_init.store(true, Ordering::SeqCst);
    let prompt_resp = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "svc:hello", "args": "" }),
        ))
        .await;
    let prompt_err = prompt_resp
        .error
        .expect("prompt invoke must fail when reconnect fails");
    assert_eq!(prompt_err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(
        prompt_err.message.contains("401") || prompt_err.message.contains("Authentication"),
        "expected reconnect failure context, got: {}",
        prompt_err.message
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn mcp_reconnect_command_handles_empty_config_and_invalid_usage() {
    let empty_bridge = TestBridge::new(McpConfig::default());
    let empty_resp = empty_bridge
        .handle_request(RpcRequest::new(
            1,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let empty_result = empty_resp.result.expect("result");
    assert_eq!(
        empty_result["content"],
        json!("No MCP servers are configured.")
    );
    assert_eq!(empty_result["mode"], json!("markdown"));

    for (id, args) in [(2, ""), (3, "status"), (4, "reconnect a b")] {
        let resp = empty_bridge
            .handle_request(RpcRequest::new(
                id,
                "command/invoke",
                json!({ "name": "mcp", "args": args }),
            ))
            .await;
        let err = resp.error.expect("invalid usage error");
        assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(
            err.message.contains("usage: /mcp reconnect [server]"),
            "unexpected error for `{args}`: {}",
            err.message
        );
    }
    empty_bridge.shutdown().await;
}

#[tokio::test]
async fn mcp_reconnect_command_reconnects_all_or_single_server_and_validates_name() {
    let ok_server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/alpha")
        .tool("ping", "Alpha ping")
        .mount(&ok_server)
        .await;
    let down_server = MockServer::start().await;

    let mut servers = BTreeMap::new();
    servers.insert(
        "zeta".to_owned(),
        http_server_config(format!("{}/zeta", down_server.uri())),
    );
    servers.insert(
        "alpha".to_owned(),
        http_server_config(format!("{}/alpha", ok_server.uri())),
    );
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    let all_resp = bridge
        .handle_request(RpcRequest::new(
            10,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let all_content = all_resp.result.expect("result")["content"]
        .as_str()
        .expect("content str")
        .to_owned();
    let alpha_pos = all_content.find("`alpha`: ready").expect("alpha ready");
    let zeta_pos = all_content.find("`zeta`: failed").expect("zeta failed");
    assert!(
        alpha_pos < zeta_pos,
        "servers should be listed alphabetically: {all_content}"
    );

    let unknown_resp = bridge
        .handle_request(RpcRequest::new(
            11,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect ghost" }),
        ))
        .await;
    let unknown_err = unknown_resp.error.expect("unknown err");
    assert_eq!(unknown_err.code, ox_jsonrpc::INVALID_PARAMS);
    assert!(unknown_err.message.contains("alpha"));
    assert!(unknown_err.message.contains("zeta"));

    MockMcpServerBuilder::new()
        .path("/zeta")
        .tool("recover", "Zeta recovered")
        .mount(&down_server)
        .await;
    let single_resp = bridge
        .handle_request(RpcRequest::new(
            12,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect zeta" }),
        ))
        .await;
    let single_result = single_resp.result.expect("result");
    let single_content = single_result["content"].as_str().expect("content");
    assert!(
        single_content.contains("`zeta`: ready"),
        "expected zeta ready in `{single_content}`"
    );
    assert_eq!(single_result["mode"], json!("markdown"));
    let refreshed_manifest: PluginManifest =
        serde_json::from_value(single_result["manifest"].clone()).expect("refreshed manifest");
    assert!(
        refreshed_manifest
            .tools
            .iter()
            .any(|tool| tool.name == "zeta__recover"),
        "refreshed manifest should expose recovered server tools"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn command_list_recovers_after_transient_503_on_http_server() {
    let server = MockServer::start().await;
    let init_calls = Arc::new(AtomicUsize::new(0));
    let prompt_list_calls = Arc::new(AtomicUsize::new(0));

    let init_hook = Arc::clone(&init_calls);
    let list_hook = Arc::clone(&prompt_list_calls);
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    init_hook.fetch_add(1, Ordering::SeqCst);
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "prompts": {} },
                            "serverInfo": { "name": "flaky-prompts", "version": "1.0.0" }
                        }
                    }))
                }
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [] }
                })),
                "prompts/list" => {
                    let count = list_hook.fetch_add(1, Ordering::SeqCst);
                    if count == 1 {
                        wiremock::ResponseTemplate::new(503)
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "prompts": [{ "name": "review", "description": "Review PR" }]
                            }
                        }))
                    }
                }
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(&server)
        .await;

    let mut servers = BTreeMap::new();
    servers.insert("gh".to_owned(), http_server_config(server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let list_resp = bridge
        .handle_request(RpcRequest::new(2, "command/list", json!({})))
        .await;
    let commands = list_resp.result.expect("result")["commands"]
        .as_array()
        .expect("commands array")
        .clone();
    let names: Vec<&str> = commands
        .iter()
        .filter_map(|cmd| cmd["name"].as_str())
        .collect();
    assert_eq!(names, vec!["mcp", "gh:review"]);
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);
    assert_eq!(prompt_list_calls.load(Ordering::SeqCst), 3);

    bridge.shutdown().await;
}

#[tokio::test]
async fn http_mid_session_drop_recovers_for_subsequent_tool_calls_and_retries_prompt_once() {
    let server = MockServer::start().await;
    let (init_calls, tool_calls, prompt_calls) = mount_flaky_mid_session_server(&server).await;

    let mut servers = BTreeMap::new();
    servers.insert("remote".to_owned(), http_server_config(server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let first_call = bridge
        .handle_request(RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "remote__ping", "arguments": {} }),
        ))
        .await;
    assert!(
        first_call.error.is_some(),
        "transient tool/call failure must not replay the tool call"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    let second_call = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "remote__ping", "arguments": {} }),
        ))
        .await;
    assert_eq!(
        second_call.result.expect("result")["content"],
        json!("pong-after-reconnect")
    );

    let prompt_resp = bridge
        .handle_request(RpcRequest::new(
            4,
            "command/invoke",
            json!({ "name": "remote:hello", "args": "" }),
        ))
        .await;
    assert_eq!(
        prompt_resp.result.expect("result")["content"],
        json!("hello after reconnect")
    );
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 2);
    assert_eq!(init_calls.load(Ordering::SeqCst), 3);

    bridge.shutdown().await;
}

#[tokio::test]
async fn mid_session_http_reconnect_preserves_healthy_concurrent_sibling() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let healthy_started = Arc::new(Notify::new());
    let healthy_release = Arc::new(Notify::new());

    let init_hook = Arc::clone(&init_calls);
    let healthy_started_hook = Arc::clone(&healthy_started);
    let healthy_release_hook = Arc::clone(&healthy_release);

    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let healthy_started = Arc::clone(&healthy_started_hook);
        let healthy_release = Arc::clone(&healthy_release_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    init_calls.fetch_add(1, Ordering::SeqCst);
                    mcp_init_reply(&id, "sibling-safe", &json!({ "tools": {} }))
                }

                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }

                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                {
                                    "name": "healthy",
                                    "description": "In-flight healthy sibling",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "flaky",
                                    "description": "Returns 503",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                }
                            ]
                        }
                    }),
                ),

                "tools/call" => match body["params"]["name"].as_str().unwrap_or("") {
                    "healthy" => {
                        healthy_started.notify_one();
                        healthy_release.notified().await;
                        mcp_text_reply(&id, "sibling-survived")
                    }
                    "flaky" => AsyncMcpResponse::empty(503),
                    _ => AsyncMcpResponse::empty(400),
                },

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.url()));
    let bridge = Arc::new(TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    }));

    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let sibling_bridge = Arc::clone(&bridge);
    let sibling_task = tokio::spawn(async move {
        sibling_bridge
            .handle_request(RpcRequest::new(
                2,
                "tool/call",
                json!({ "name": "svc__healthy", "arguments": {} }),
            ))
            .await
    });

    healthy_started.notified().await;

    let flaky_resp = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "svc__flaky", "arguments": {} }),
        ))
        .await;
    assert!(flaky_resp.error.is_some());
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    healthy_release.notify_one();
    let sibling_resp = sibling_task.await.expect("join sibling");
    assert_eq!(
        sibling_resp.result.expect("healthy sibling must survive")["content"],
        json!("sibling-survived")
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn parallel_wave_deduplicates_failed_http_reconnect() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let call_barrier = Arc::new(Barrier::new(3));

    let init_hook = Arc::clone(&init_calls);
    let barrier_hook = Arc::clone(&call_barrier);

    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let barrier = Arc::clone(&barrier_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    if init_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        mcp_init_reply(&id, "wave-srv", &json!({ "tools": {} }))
                    } else {
                        AsyncMcpResponse::empty(401)
                    }
                }

                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }

                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "boom",
                                "description": "Fails with 503",
                                "inputSchema": { "type": "object" },
                                "annotations": { "readOnlyHint": true }
                            }]
                        }
                    }),
                ),

                "tools/call" => {
                    _ = barrier.wait().await;
                    AsyncMcpResponse::empty(503)
                }

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.url()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let (r1, r2, r3) = tokio::join!(
        bridge.handle_request(RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "svc__boom", "arguments": {} }),
        )),
        bridge.handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "svc__boom", "arguments": {} }),
        )),
        bridge.handle_request(RpcRequest::new(
            4,
            "tool/call",
            json!({ "name": "svc__boom", "arguments": {} }),
        )),
    );

    assert!(r1.error.is_some());
    assert!(r2.error.is_some());
    assert!(r3.error.is_some());
    assert_eq!(
        init_calls.load(Ordering::SeqCst),
        2,
        "failed reconnect must be deduplicated across the entire parallel wave"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn single_http_tool_call_timeout_does_not_reconnect_open_client() {
    let (server, init_calls, slow_release) = start_timeout_tool_server().await;

    let McpServerConfig::Http(mut http_cfg) = http_server_config(server.url()) else {
        unreachable!("http_server_config returns Http");
    };
    http_cfg.timeout_ms = Some(100);
    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), McpServerConfig::Http(http_cfg));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let (timeout_resp, logs) = bridge
        .handle_request_with_cancel(
            RpcRequest::new(
                2,
                "tool/call",
                json!({ "name": "svc__slow", "arguments": {} }),
            ),
            CancellationToken::new(),
        )
        .await;
    slow_release.notify_one();

    let err = timeout_resp.error.expect("slow tool call should time out");
    assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(
        err.message.contains("timed out"),
        "expected timeout error, got: {}",
        err.message
    );
    assert!(logs.is_empty(), "timeout must not emit warn logs: {logs:?}");
    assert_eq!(
        init_calls.load(Ordering::SeqCst),
        1,
        "single-call timeout on an open HTTP client must not trigger reconnection"
    );

    let fast_resp = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "svc__fast", "arguments": {} }),
        ))
        .await;
    assert_eq!(
        fast_resp.result.expect("fast ok")["content"],
        json!("fast-ok")
    );
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    bridge.shutdown().await;
}

#[tokio::test]
async fn cancelling_inflight_prompt_invoke_returns_cancelled_without_reconnect() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let prompt_entered = Arc::new(Notify::new());
    let prompt_release = Arc::new(Notify::new());

    let init_hook = Arc::clone(&init_calls);
    let entered_hook = Arc::clone(&prompt_entered);
    let release_hook = Arc::clone(&prompt_release);
    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let prompt_entered = Arc::clone(&entered_hook);
        let prompt_release = Arc::clone(&release_hook);
        async move {
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    init_calls.fetch_add(1, Ordering::SeqCst);
                    mcp_init_reply(&id, "prompt-cancel-srv", &json!({ "prompts": {} }))
                }
                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }
                "tools/list" => {
                    AsyncMcpResponse::json(200, json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }))
                }
                "prompts/list" => AsyncMcpResponse::json(
                    200,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [{ "name": "slow", "description": "Blocks" }] } }),
                ),
                "prompts/get" => {
                    prompt_entered.notify_one();
                    prompt_release.notified().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "messages": [{ "role": "user", "content": { "type": "text", "text": "done" } }] } }),
                    )
                }
                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.url()));
    let bridge = Arc::new(TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    }));
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    let cancel = CancellationToken::new();
    let bridge_task = Arc::clone(&bridge);
    let cancel_task = cancel.clone();
    let invoke = tokio::spawn(async move {
        bridge_task
            .handle_request_with_cancel(
                RpcRequest::new(
                    2,
                    "command/invoke",
                    json!({ "name": "svc:slow", "args": "" }),
                ),
                cancel_task,
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), prompt_entered.notified())
        .await
        .expect("prompt request reached server");
    cancel.cancel();

    let (resp, logs) = tokio::time::timeout(Duration::from_secs(5), invoke)
        .await
        .expect("cancelled prompt invoke timed out")
        .expect("join prompt invoke");
    prompt_release.notify_one();

    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );
    assert!(logs.is_empty(), "cancellation must not emit logs: {logs:?}");
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    bridge.shutdown().await;
}

#[tokio::test]
async fn cancelling_mcp_reconnect_command_returns_cancelled() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let reconnect_entered = Arc::new(Notify::new());
    let reconnect_release = Arc::new(Notify::new());

    let init_hook = Arc::clone(&init_calls);
    let entered_hook = Arc::clone(&reconnect_entered);
    let release_hook = Arc::clone(&reconnect_release);
    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let reconnect_entered = Arc::clone(&entered_hook);
        let reconnect_release = Arc::clone(&release_hook);
        async move {
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let count = init_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if count == 2 {
                        reconnect_entered.notify_one();
                        reconnect_release.notified().await;
                    }
                    mcp_init_reply(&id, "reconnect-cancel-srv", &json!({ "tools": {} }))
                }
                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }
                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }),
                ),
                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.url()));
    let bridge = Arc::new(TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    }));
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;

    let cancel = CancellationToken::new();
    let bridge_task = Arc::clone(&bridge);
    let cancel_task = cancel.clone();
    let reconnect = tokio::spawn(async move {
        bridge_task
            .handle_request_with_cancel(
                RpcRequest::new(
                    2,
                    "command/invoke",
                    json!({ "name": "mcp", "args": "reconnect" }),
                ),
                cancel_task,
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), reconnect_entered.notified())
        .await
        .expect("reconnect request reached server");
    cancel.cancel();

    let (resp, _logs) = tokio::time::timeout(Duration::from_secs(5), reconnect)
        .await
        .expect("cancelled /mcp reconnect timed out")
        .expect("join /mcp reconnect");
    reconnect_release.notify_one();
    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );

    bridge.shutdown().await;
    let shutdown_resp = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    assert_eq!(
        shutdown_resp.error.expect("shutdown error").code,
        ox_jsonrpc::INVALID_REQUEST
    );
}

#[tokio::test]
async fn cancelling_service_restart_returns_cancelled() {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let restart_entered = Arc::new(Notify::new());
    let restart_release = Arc::new(Notify::new());

    let init_hook = Arc::clone(&init_calls);
    let entered_hook = Arc::clone(&restart_entered);
    let release_hook = Arc::clone(&restart_release);
    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let restart_entered = Arc::clone(&entered_hook);
        let restart_release = Arc::clone(&release_hook);
        async move {
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let count = init_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if count == 2 {
                        restart_entered.notify_one();
                        restart_release.notified().await;
                    }
                    mcp_init_reply(&id, "restart-cancel-srv", &json!({ "tools": {} }))
                }
                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }
                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }),
                ),
                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.url()));
    let bridge = Arc::new(TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    }));
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;

    let cancel = CancellationToken::new();
    let bridge_task = Arc::clone(&bridge);
    let cancel_task = cancel.clone();
    let restart = tokio::spawn(async move {
        bridge_task
            .handle_request_with_cancel(
                RpcRequest::new(2, METHOD_SERVICE_RESTART, json!({ "name": "svc" })),
                cancel_task,
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), restart_entered.notified())
        .await
        .expect("restart request reached server");
    cancel.cancel();

    let (resp, _logs) = tokio::time::timeout(Duration::from_secs(5), restart)
        .await
        .expect("cancelled service/restart timed out")
        .expect("join service/restart");
    restart_release.notify_one();
    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );

    let err = bridge
        .0
        .lock()
        .await
        .resolve_client("svc")
        .err()
        .expect("cancelled reconnect must not leave server active");
    assert!(
        !err.message.contains("is reconnecting"),
        "cancelled reconnect must record failed state, got: {}",
        err.message
    );
    assert!(
        err.message.contains("reconnect cancelled"),
        "expected reconnect cancelled error, got: {}",
        err.message
    );

    bridge.shutdown().await;
}

#[test]
fn resolve_client_reports_reconnecting_and_shutdown_errors() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "docs".to_owned(),
        http_server_config("http://127.0.0.1:9999/mcp".to_owned()),
    );
    let bridge = McpBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });

    let reconnecting = bridge
        .resolve_client("docs")
        .err()
        .expect("configured server without active client should report reconnecting");
    assert_eq!(reconnecting.code, ox_jsonrpc::INTERNAL_ERROR);
    assert_eq!(reconnecting.message, "MCP server `docs` is reconnecting");

    let unknown = bridge
        .resolve_client("missing")
        .err()
        .expect("unknown server should report invalid params");
    assert_eq!(unknown.code, ox_jsonrpc::INVALID_PARAMS);
    assert_eq!(unknown.message, "unknown MCP server `missing`");

    bridge.shutdown_token.cancel();
    let shutting_down = bridge
        .resolve_client("docs")
        .err()
        .expect("shutting down bridge should reject client resolution");
    assert_eq!(shutting_down.code, ox_jsonrpc::INVALID_REQUEST);
    assert_eq!(shutting_down.message, "bridge is shutting down");
}

async fn mount_prompt_reconnect_server(
    server: &MockServer,
    fail_init: Arc<AtomicBool>,
) -> Arc<AtomicUsize> {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let init_hook = Arc::clone(&init_calls);
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    if fail_init.load(Ordering::SeqCst) {
                        return wiremock::ResponseTemplate::new(401);
                    }
                    init_hook.fetch_add(1, Ordering::SeqCst);
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {}, "prompts": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    }))
                }
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [] }
                })),
                "prompts/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "prompts": [{ "name": "hello", "description": "Say hello" }]
                    }
                })),
                "prompts/get" => wiremock::ResponseTemplate::new(503),
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(server)
        .await;
    init_calls
}

async fn mount_flaky_mid_session_server(
    server: &MockServer,
) -> (Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let prompt_calls = Arc::new(AtomicUsize::new(0));

    let init_hook = Arc::clone(&init_calls);
    let tool_hook = Arc::clone(&tool_calls);
    let prompt_hook = Arc::clone(&prompt_calls);
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    init_hook.fetch_add(1, Ordering::SeqCst);
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {}, "prompts": {} },
                            "serverInfo": { "name": "flaky-http", "version": "1.0.0" }
                        }
                    }))
                }
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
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
                "prompts/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "prompts": [{ "name": "hello", "description": "Say hello" }]
                    }
                })),
                "tools/call" => {
                    let count = tool_hook.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        wiremock::ResponseTemplate::new(503)
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": "pong-after-reconnect" }],
                                "isError": false
                            }
                        }))
                    }
                }
                "prompts/get" => {
                    let count = prompt_hook.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        wiremock::ResponseTemplate::new(503)
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "description": "Say hello",
                                "messages": [{
                                    "role": "user",
                                    "content": { "type": "text", "text": "hello after reconnect" }
                                }]
                            }
                        }))
                    }
                }
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(server)
        .await;

    (init_calls, tool_calls, prompt_calls)
}

async fn start_timeout_tool_server() -> (AsyncMcpTestServer, Arc<AtomicUsize>, Arc<Notify>) {
    let init_calls = Arc::new(AtomicUsize::new(0));
    let slow_release = Arc::new(Notify::new());

    let init_hook = Arc::clone(&init_calls);
    let release_hook = Arc::clone(&slow_release);

    let server = AsyncMcpTestServer::start(move |body| {
        let init_calls = Arc::clone(&init_hook);
        let slow_release = Arc::clone(&release_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    init_calls.fetch_add(1, Ordering::SeqCst);
                    mcp_init_reply(&id, "timeout-srv", &json!({ "tools": {} }))
                }

                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }

                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                {
                                    "name": "slow",
                                    "description": "Blocks past request timeout",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "fast",
                                    "description": "Returns immediately",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                }
                            ]
                        }
                    }),
                ),

                "tools/call" => match body["params"]["name"].as_str().unwrap_or("") {
                    "slow" => {
                        slow_release.notified().await;
                        mcp_text_reply(&id, "slow-done")
                    }
                    "fast" => mcp_text_reply(&id, "fast-ok"),
                    _ => AsyncMcpResponse::empty(400),
                },

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    (server, init_calls, slow_release)
}
