use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};
use wiremock::MockServer;

use super::super::McpBridge;
use super::{TestBridge, http_server_config};
use crate::config::McpConfig;
use crate::protocol::{
    METHOD_SERVICE_RESTART, PluginManifest, PluginServiceState, RpcRequest, ServiceRestartResult,
};
use crate::test_support::MockMcpServerBuilder;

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

    let (init_resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.expect("init response").result.expect("manifest"))
            .expect("deserialize manifest");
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

    let (restart_resp, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "flaky" }),
        ))
        .await;
    let restart_result: ServiceRestartResult =
        serde_json::from_value(restart_resp.expect("restart").result.expect("result"))
            .expect("ServiceRestartResult");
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
        let (resp, _) = bridge
            .handle_request(RpcRequest::new(id, METHOD_SERVICE_RESTART, params))
            .await;
        assert_eq!(
            resp.expect("resp").error.expect("error").code,
            ox_jsonrpc::INVALID_PARAMS
        );
    }

    flaky_server.reset().await;
    let (failed_resp, _) = bridge
        .handle_request(RpcRequest::new(
            5,
            METHOD_SERVICE_RESTART,
            json!({ "name": "flaky" }),
        ))
        .await;
    let failed_result: ServiceRestartResult =
        serde_json::from_value(failed_resp.expect("failed").result.expect("result"))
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

    let (unknown_resp, _) = bridge
        .handle_request(RpcRequest::new(
            1,
            METHOD_SERVICE_RESTART,
            json!({ "name": "nonexistent" }),
        ))
        .await;
    let unknown_err = unknown_resp
        .expect("response")
        .error
        .expect("unknown server error");
    assert_eq!(unknown_err.code, ox_jsonrpc::INVALID_PARAMS);
    assert_eq!(init_calls.load(Ordering::SeqCst), 0);
    assert!(!bridge.lock().await.initialized);

    let (restart_resp, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "svc" }),
        ))
        .await;
    let result: ServiceRestartResult =
        serde_json::from_value(restart_resp.expect("response").result.expect("result"))
            .expect("ServiceRestartResult");
    assert_eq!(result.service.name, "svc");
    assert_eq!(result.service.state, PluginServiceState::Ready);
    assert_eq!(result.service.summary.as_deref(), Some("1 tool"));
    assert_eq!(init_calls.load(Ordering::SeqCst), 1);

    bridge.shutdown().await;
}

#[tokio::test]
async fn mcp_reconnect_reports_failure_unknown_empty_and_shutdown_rejection() {
    let empty_bridge = TestBridge::new(McpConfig::default());
    let (resp, _) = empty_bridge
        .handle_request(RpcRequest::new(
            1,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect ghost" }),
        ))
        .await;
    let err = resp
        .expect("response")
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

    let (fail_resp, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect dead" }),
        ))
        .await;
    let output: ox_protocol::plugin::PluginCommandOutput =
        serde_json::from_value(fail_resp.expect("response").result.expect("result"))
            .expect("PluginCommandOutput");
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

    let (post_shutdown_cmd, _) = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let cmd_err = post_shutdown_cmd
        .expect("response")
        .error
        .expect("reconnect after shutdown must fail");
    assert_eq!(cmd_err.code, ox_jsonrpc::INVALID_REQUEST);
    assert!(cmd_err.message.contains("shutting down"));

    let (post_shutdown_restart, _) = bridge
        .handle_request(RpcRequest::new(
            4,
            METHOD_SERVICE_RESTART,
            json!({ "name": "dead" }),
        ))
        .await;
    let restart_err = post_shutdown_restart
        .expect("response")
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
    let (init_resp, _) = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({ "protocol_version": 1 }),
        ))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.expect("response").result.expect("manifest"))
            .expect("PluginManifest");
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
    let (restart_resp, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            METHOD_SERVICE_RESTART,
            json!({ "name": "svc" }),
        ))
        .await;
    assert!(restart_resp.expect("response").result.is_some());
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    let mut logs = Vec::new();
    let (dedup_status, _) =
        McpBridge::reconnect_server(&bridge.0, "svc", Some(&first_client), &mut logs)
            .await
            .expect("stale expected client should short-circuit");
    assert_eq!(dedup_status.state, PluginServiceState::Ready);
    assert_eq!(
        init_calls.load(Ordering::SeqCst),
        2,
        "stale expected client must not trigger a duplicate reconnect"
    );

    // Now force reconnect `initialize` to fail (401) when `prompts/get` hits a transient 503:
    // the prompt invocation must fail with the reconnect error instead of retrying on a dead client.
    fail_init.store(true, Ordering::SeqCst);
    let (prompt_resp, _) = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "svc:hello", "args": "" }),
        ))
        .await;
    let prompt_err = prompt_resp
        .expect("response")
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
    let (empty_resp, _) = empty_bridge
        .handle_request(RpcRequest::new(
            1,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let empty_result = empty_resp.expect("response").result.expect("result");
    assert_eq!(
        empty_result["content"],
        json!("No MCP servers are configured.")
    );
    assert_eq!(empty_result["mode"], json!("markdown"));

    for (id, args) in [(2, ""), (3, "status"), (4, "reconnect a b")] {
        let (resp, _) = empty_bridge
            .handle_request(RpcRequest::new(
                id,
                "command/invoke",
                json!({ "name": "mcp", "args": args }),
            ))
            .await;
        let err = resp.expect("response").error.expect("invalid usage error");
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

    let (all_resp, _) = bridge
        .handle_request(RpcRequest::new(
            10,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let all_content = all_resp.expect("response").result.expect("result")["content"]
        .as_str()
        .expect("content str")
        .to_owned();
    let alpha_pos = all_content.find("`alpha`: ready").expect("alpha ready");
    let zeta_pos = all_content.find("`zeta`: failed").expect("zeta failed");
    assert!(
        alpha_pos < zeta_pos,
        "servers should be listed alphabetically: {all_content}"
    );

    let (unknown_resp, _) = bridge
        .handle_request(RpcRequest::new(
            11,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect ghost" }),
        ))
        .await;
    let unknown_err = unknown_resp.expect("response").error.expect("unknown err");
    assert_eq!(unknown_err.code, ox_jsonrpc::INVALID_PARAMS);
    assert!(unknown_err.message.contains("alpha"));
    assert!(unknown_err.message.contains("zeta"));

    MockMcpServerBuilder::new()
        .path("/zeta")
        .tool("recover", "Zeta recovered")
        .mount(&down_server)
        .await;
    let (single_resp, _) = bridge
        .handle_request(RpcRequest::new(
            12,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect zeta" }),
        ))
        .await;
    let single_result = single_resp.expect("response").result.expect("result");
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

    let (list_resp, _) = bridge
        .handle_request(RpcRequest::new(2, "command/list", json!({})))
        .await;
    let commands = list_resp.expect("list").result.expect("result")["commands"]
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

    let (first_call, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "remote__ping", "arguments": {} }),
        ))
        .await;
    assert!(
        first_call.expect("resp").error.is_some(),
        "transient tool/call failure must not replay the tool call"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    let (second_call, _) = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "remote__ping", "arguments": {} }),
        ))
        .await;
    assert_eq!(
        second_call.expect("resp").result.expect("result")["content"],
        json!("pong-after-reconnect")
    );

    let (prompt_resp, _) = bridge
        .handle_request(RpcRequest::new(
            4,
            "command/invoke",
            json!({ "name": "remote:hello", "args": "" }),
        ))
        .await;
    assert_eq!(
        prompt_resp.expect("resp").result.expect("result")["content"],
        json!("hello after reconnect")
    );
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 2);
    assert_eq!(init_calls.load(Ordering::SeqCst), 3);

    bridge.shutdown().await;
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

#[test]
fn resolve_client_reports_reconnecting_and_shutdown_errors() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "docs".to_owned(),
        http_server_config("http://127.0.0.1:9999/mcp".to_owned()),
    );
    let mut bridge = McpBridge::new(McpConfig {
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

    bridge.shutting_down = true;
    let shutting_down = bridge
        .resolve_client("docs")
        .err()
        .expect("shutting down bridge should reject client resolution");
    assert_eq!(shutting_down.code, ox_jsonrpc::INVALID_REQUEST);
    assert_eq!(shutting_down.message, "bridge is shutting down");
}
