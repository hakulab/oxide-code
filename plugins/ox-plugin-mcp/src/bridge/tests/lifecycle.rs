use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::{authenticate_server_cli, authenticate_server_cli_impl};
use super::{TestBridge, http_server_config, mock_mcp_command};
use crate::auth::token_store::open_token_store;
use crate::config::{
    CommandSpec, HttpServerConfig, McpConfig, McpServerConfig, OAuthConfig, StdioServerConfig,
};
use crate::protocol::{PluginCommandOutput, PluginManifest, PluginServiceState, RpcRequest};
use crate::test_support::{
    AsyncMcpResponse, AsyncMcpTestServer, MockMcpServerBuilder, mcp_init_reply,
};

#[tokio::test]
async fn initialize_defers_tools_and_builds_prompt_section_for_deferred_servers() {
    let server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/ping")
        .tool("ping", "Tool ping")
        .mount(&server)
        .await;
    MockMcpServerBuilder::new()
        .path("/search")
        .tool("search", "Tool search")
        .mount(&server)
        .await;

    let make_server = |endpoint: &str, defer_tools: Option<bool>| {
        McpServerConfig::Http(HttpServerConfig {
            url: format!("{}{endpoint}", server.uri()),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools,
            subagent_only: false,
        })
    };

    let mut mixed_servers = BTreeMap::new();
    mixed_servers.insert("eager_srv".to_owned(), make_server("/ping", Some(false)));
    mixed_servers.insert("lazy_srv".to_owned(), make_server("/search", None));

    let bridge = TestBridge::new(McpConfig {
        defer_tools: true,
        servers: mixed_servers,
        ..McpConfig::default()
    });
    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    assert!(manifest.capabilities.cancellation);
    assert_eq!(manifest.tools.len(), 2);
    let eager_tool = manifest
        .tools
        .iter()
        .find(|t| t.name == "eager_srv__ping")
        .expect("eager tool");
    let lazy_tool = manifest
        .tools
        .iter()
        .find(|t| t.name == "lazy_srv__search")
        .expect("lazy tool");
    assert!(!eager_tool.deferred);
    assert!(lazy_tool.deferred);
    assert_eq!(manifest.prompt_sections.len(), 1);
    let section = &manifest.prompt_sections[0];
    assert_eq!(section.name, "mcp_tools");
    assert!(section.content.contains("### lazy_srv"));
    assert!(section.content.contains("lazy_srv__search"));
    assert!(!section.content.contains("### eager_srv"));
    assert!(!section.content.contains("eager_srv__ping"));
    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_omits_prompt_section_when_all_servers_are_eager() {
    let server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/ping")
        .tool("ping", "Tool ping")
        .mount(&server)
        .await;

    let mut eager_servers = BTreeMap::new();
    eager_servers.insert(
        "alpha".to_owned(),
        McpServerConfig::Http(HttpServerConfig {
            url: format!("{}/ping", server.uri()),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );

    let eager_bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers: eager_servers,
        ..McpConfig::default()
    });
    let resp = eager_bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    assert_eq!(manifest.tools.len(), 1);
    assert!(!manifest.tools[0].deferred);
    assert_eq!(manifest.prompt_sections, Vec::new());

    let sections_resp = eager_bridge
        .handle_request(RpcRequest::new(2, "prompt/sections", json!({})))
        .await;
    assert_eq!(sections_resp.result.expect("result")["sections"], json!([]));
    eager_bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_merges_inline_params_config_servers() {
    let server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/file")
        .tool("from_file", "File tool")
        .mount(&server)
        .await;
    MockMcpServerBuilder::new()
        .path("/inline")
        .tool("from_inline", "Inline tool")
        .mount(&server)
        .await;

    let mut base_servers = BTreeMap::new();
    base_servers.insert(
        "file_srv".to_owned(),
        McpServerConfig::Http(HttpServerConfig {
            url: format!("{}/file", server.uri()),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers: base_servers,
        ..McpConfig::default()
    });

    let resp = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": {
                    "servers": {
                        "inline_srv": {
                            "url": format!("{}/inline", server.uri()),
                            "timeout_ms": 5000
                        }
                    }
                }
            }),
        ))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    let tool_names: Vec<&str> = manifest
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(
        tool_names,
        vec!["file_srv__from_file", "inline_srv__from_inline"]
    );
    assert!(manifest.tools.iter().all(|tool| !tool.deferred));
    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_merges_inline_timeout_defaults_and_applies_them_to_servers() {
    let bridge = TestBridge::new(McpConfig::default());
    let resp = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": {
                    "timeout_ms": 60_000,
                    "startup_timeout_ms": 150,
                    "servers": {
                        "slow_srv": {
                            "command": ["sleep", "5"]
                        }
                    }
                }
            }),
        ))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");

    let guard = bridge.lock().await;
    assert_eq!(guard.config.timeout_ms, Some(60_000));
    assert_eq!(guard.config.startup_timeout_ms, Some(150));
    drop(guard);

    assert_eq!(manifest.services.len(), 1);
    assert_eq!(manifest.services[0].name, "slow_srv");
    assert_eq!(manifest.services[0].state, PluginServiceState::Failed);
    let err = manifest.services[0].error.as_deref();
    assert!(
        err.is_some_and(|msg| msg.contains("timed out after 150ms")),
        "expected merged 150ms startup timeout error, got {err:?}"
    );
    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_merges_inline_max_list_pages_and_rejects_zero() {
    let bridge = TestBridge::new(McpConfig::default());
    let bad_resp = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": { "max_list_pages": 0 }
            }),
        ))
        .await;
    let bad_err = bad_resp.error.expect("zero should fail");
    assert_eq!(bad_err.code, ox_jsonrpc::INVALID_PARAMS);
    assert!(bad_err.message.contains("max_list_pages"));

    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "paged", "version": "1.0.0" }
                    }
                })),
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{ "name": "t1", "inputSchema": { "type": "object" } }],
                        "nextCursor": "next-page"
                    }
                })),
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(&server)
        .await;

    let init_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": {
                    "max_list_pages": 1,
                    "servers": {
                        "paged": { "url": server.uri() }
                    }
                }
            }),
        ))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("manifest");
    assert_eq!(bridge.lock().await.config.max_list_pages, Some(1));
    assert_eq!(manifest.services[0].state, PluginServiceState::Failed);
    let err = manifest.services[0].error.as_deref().unwrap_or_default();
    assert!(
        err.contains("exceeded pagination limit"),
        "expected inherited max_list_pages=1 error, got `{err}`"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_rejects_invalid_inline_config() {
    let bridge = TestBridge::new(McpConfig::default());

    let cases = [
        (
            "non_object",
            json!({ "config": "bad" }),
            "invalid initialize params",
        ),
        (
            "invalid_server_url",
            json!({
                "config": {
                    "servers": {
                        "bad_srv": { "url": "ftp://invalid.example.com" }
                    }
                }
            }),
            "http://",
        ),
    ];

    for (idx, (name, params, expected_needle)) in cases.into_iter().enumerate() {
        let resp = bridge
            .handle_request(RpcRequest::new((idx + 1) as u64, "initialize", params))
            .await;
        let err = resp
            .error
            .unwrap_or_else(|| panic!("case `{name}` should error"));
        assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS, "case `{name}`");
        assert!(
            err.message.contains(expected_needle),
            "case `{name}` expected `{expected_needle}` in `{}`",
            err.message
        );
    }
}

#[tokio::test]
async fn initialize_isolates_failed_server_and_serves_healthy_server_tools() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "a_good".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("echo")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );
    servers.insert(
        "b_bad".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["false".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    let tool_names: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["a_good__echo"]);
    assert_eq!(manifest.services.len(), 2);
    assert_eq!(manifest.services[0].name, "a_good");
    assert_eq!(manifest.services[0].state, PluginServiceState::Ready);
    assert_eq!(manifest.services[0].summary.as_deref(), Some("1 tool"));
    assert_eq!(manifest.services[0].error, None);
    assert_eq!(manifest.services[1].name, "b_bad");
    assert_eq!(manifest.services[1].state, PluginServiceState::Failed);
    assert_eq!(manifest.services[1].summary, None);
    let bad_error = manifest.services[1]
        .error
        .as_deref()
        .expect("failed server should report an error");
    assert_ne!(bad_error, "");
    assert!(
        !bad_error.contains("b_bad"),
        "service error should not repeat server name: {bad_error}"
    );
    {
        let guard = bridge.lock().await;
        assert!(guard.initialized);
        assert!(guard.clients.contains_key("a_good"));
        assert!(guard.failed_servers.contains_key("b_bad"));
    }

    let call_resp = bridge
        .handle_request(RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "a_good__echo", "arguments": {} }),
        ))
        .await;
    assert_eq!(
        call_resp.result.expect("result")["content"],
        json!("stdio-ok")
    );

    let failed_call_resp = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "b_bad__ping", "arguments": {} }),
        ))
        .await;
    let err = failed_call_resp.error.expect("error");
    assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR);
    assert!(err.message.contains("b_bad"));
    assert!(err.message.contains("unavailable"));

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_connects_in_parallel_and_bounds_stalled_server_by_startup_timeout() {
    let mut servers = BTreeMap::new();
    for name in ["slow_a", "slow_b"] {
        servers.insert(
            name.to_owned(),
            McpServerConfig::Stdio(StdioServerConfig {
                command: CommandSpec::List(vec!["sleep".into(), "5".into()]),
                args: Vec::new(),
                env: BTreeMap::new(),
                env_files: BTreeMap::new(),
                env_commands: BTreeMap::new(),
                clear_proxy: false,
                timeout_ms: Some(30_000),
                startup_timeout_ms: Some(250),
                max_list_pages: None,
                defer_tools: None,
                subagent_only: false,
            }),
        );
    }
    servers.insert(
        "healthy".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("echo")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let started = Instant::now();
    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let elapsed = started.elapsed();

    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    let tool_names: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["healthy__echo"]);
    assert_eq!(manifest.services.len(), 3);
    assert_eq!(manifest.services[0].name, "healthy");
    assert_eq!(manifest.services[0].state, PluginServiceState::Ready);
    assert_eq!(manifest.services[1].name, "slow_a");
    assert_eq!(manifest.services[1].state, PluginServiceState::Failed);
    assert_eq!(manifest.services[2].name, "slow_b");
    assert_eq!(manifest.services[2].state, PluginServiceState::Failed);
    {
        let guard = bridge.lock().await;
        assert!(guard.failed_servers.contains_key("slow_a"));
        assert!(guard.failed_servers.contains_key("slow_b"));
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "expected parallel startup timeouts to finish quickly, took {elapsed:?}"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_supports_prompts_only_and_minimal_capability_servers() {
    let prompts_only = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => wiremock::ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "prompts-only-1")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "prompts": {} },
                            "serverInfo": { "name": "prompts-only", "version": "1.0.0" }
                        }
                    })),
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "method not found" }
                })),
                "prompts/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "prompts": [{ "name": "summarize", "description": "Summarize changes" }]
                    }
                })),
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(&prompts_only)
        .await;

    let minimal_tools = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": { "name": "minimal", "version": "1.0.0" }
                    }
                })),
                "notifications/initialized" => wiremock::ResponseTemplate::new(202),
                "tools/list" => wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "echo",
                            "description": "Echo input",
                            "inputSchema": { "type": "object" }
                        }]
                    }
                })),
                _ => wiremock::ResponseTemplate::new(400),
            }
        })
        .mount(&minimal_tools)
        .await;

    let mut servers = BTreeMap::new();
    servers.insert("docs".to_owned(), http_server_config(prompts_only.uri()));
    servers.insert(
        "minimal".to_owned(),
        http_server_config(minimal_tools.uri()),
    );
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });

    let init_resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("manifest");
    assert_eq!(manifest.tools.len(), 1);
    assert_eq!(manifest.tools[0].name, "minimal__echo");
    assert_eq!(manifest.commands.len(), 2);
    assert_eq!(manifest.commands[0].name, "mcp");
    assert_eq!(manifest.commands[1].name, "docs:summarize");
    assert_eq!(manifest.services.len(), 2);
    assert!(
        manifest
            .services
            .iter()
            .all(|s| s.state == PluginServiceState::Ready)
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_overlaps_tools_list_and_prompts_list_discovery() {
    let barrier = Arc::new(Barrier::new(2));
    let server = AsyncMcpTestServer::start(move |body| {
        let barrier = Arc::clone(&barrier);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    mcp_init_reply(&id, "barrier-mcp", &json!({ "tools": {}, "prompts": {} }))
                }

                "notifications/initialized" => AsyncMcpResponse::empty(202),

                "tools/list" => {
                    _ = barrier.wait().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                }]
                            }
                        }),
                    )
                }

                "prompts/list" => {
                    _ = barrier.wait().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "prompts": [{
                                    "name": "review",
                                    "description": "Review changes"
                                }]
                            }
                        }),
                    )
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

    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");

    assert!(manifest.capabilities.cancellation);
    assert_eq!(manifest.services.len(), 1);
    assert_eq!(manifest.services[0].state, PluginServiceState::Ready);
    assert_eq!(manifest.tools.len(), 1);
    assert_eq!(manifest.tools[0].name, "svc__ping");
    assert!(manifest.tools[0].read_only);
    assert!(manifest.tools[0].parallel_safe);
    assert!(manifest.commands.iter().any(|cmd| cmd.name == "svc:review"));

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_preserves_tools_list_error_precedence_when_prompts_fails_first() {
    let prompts_flushed = Arc::new(Notify::new());
    let server = AsyncMcpTestServer::start(move |body| {
        let prompts_flushed = Arc::clone(&prompts_flushed);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    mcp_init_reply(&id, "failing-mcp", &json!({ "tools": {}, "prompts": {} }))
                }

                "notifications/initialized" => AsyncMcpResponse::empty(202),

                "prompts/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": "prompts exploded" }
                    }),
                )
                .notify_after_flush(prompts_flushed),

                "tools/list" => {
                    prompts_flushed.notified().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": "tools exploded" }
                        }),
                    )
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

    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");

    assert_eq!(manifest.services.len(), 1);
    assert_eq!(manifest.services[0].state, PluginServiceState::Failed);
    let err = manifest.services[0]
        .error
        .as_deref()
        .expect("service failure message");
    assert!(
        err.contains("failed to list tools") && err.contains("tools exploded"),
        "expected tools/list error precedence, got: {err}"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn initialize_reports_auth_required_without_blocking_and_scopes_subagent_only_tools() {
    let healthy_http = MockServer::start().await;
    MockMcpServerBuilder::new()
        .path("/mcp")
        .tool("scoped_ping", "Scoped ping tool")
        .mount(&healthy_http)
        .await;

    let mut servers = BTreeMap::new();
    servers.insert(
        "oauth_srv".to_owned(),
        McpServerConfig::Http(HttpServerConfig {
            url: "https://unauthenticated.example.invalid/mcp".to_owned(),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: Some(crate::config::OAuthConfig {
                client_id: Some("missing-token-client".to_owned()),
                ..crate::config::OAuthConfig::default()
            }),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );
    servers.insert(
        "subagent_srv".to_owned(),
        McpServerConfig::Http(HttpServerConfig {
            url: format!("{}/mcp", healthy_http.uri()),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            max_list_pages: None,
            defer_tools: Some(true),
            subagent_only: true,
        }),
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_token_store(dir.path().join("tokens.json"));
    let bridge = TestBridge::with_token_store(
        McpConfig {
            defer_tools: true,
            servers,
            ..McpConfig::default()
        },
        store,
    );
    let started = Instant::now();
    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "unauthenticated OAuth server must fail fast without blocking"
    );

    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");

    let oauth_status = manifest
        .services
        .iter()
        .find(|s| s.name == "oauth_srv")
        .expect("oauth_srv status");
    assert_eq!(oauth_status.state, PluginServiceState::AuthRequired);
    assert_eq!(
        oauth_status.error.as_deref(),
        Some("Authentication required. Run /mcp auth oauth_srv (or ox mcp auth oauth_srv).")
    );

    let subagent_status = manifest
        .services
        .iter()
        .find(|s| s.name == "subagent_srv")
        .expect("subagent_srv status");
    assert_eq!(subagent_status.state, PluginServiceState::Ready);

    assert_eq!(manifest.tools.len(), 1);
    assert_eq!(manifest.tools[0].name, "subagent_srv__scoped_ping");
    assert!(manifest.tools[0].subagent_only);
    assert!(
        manifest.prompt_sections.is_empty(),
        "subagent_only tools must be excluded from the root mcp_tools prompt section"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn handle_request_covers_invalid_params_and_unknown_command_server() {
    let bridge = TestBridge::new(McpConfig::default());

    let cases = [
        (
            1,
            "tool/call",
            json!({"wrong": true}),
            "invalid tool/call params",
        ),
        (
            2,
            "command/invoke",
            json!({"wrong": true}),
            "invalid command/invoke params",
        ),
        (
            3,
            "command/invoke",
            json!({"name": "missing:prompt", "args": ""}),
            "unknown MCP server",
        ),
    ];
    for (id, method, params, expected_msg) in cases {
        let resp = bridge
            .handle_request(RpcRequest::new(id, method, params))
            .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(
            err.message.contains(expected_msg),
            "expected `{expected_msg}` in `{}`",
            err.message
        );
    }
}

#[tokio::test]
async fn pre_cancelled_tool_call_bails_before_lazy_initialization() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "svc".to_owned(),
        http_server_config("http://127.0.0.1:1/mcp".to_owned()),
    );
    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });

    let cancel = CancellationToken::new();
    cancel.cancel();

    let (resp, logs) = bridge
        .handle_request_with_cancel(
            RpcRequest::new(
                1,
                "tool/call",
                json!({ "name": "svc__ping", "arguments": {} }),
            ),
            cancel,
        )
        .await;

    let err = resp.error.expect("cancelled error");
    assert_eq!(err.code, ox_jsonrpc::REQUEST_CANCELLED);
    assert!(logs.is_empty(), "unexpected logs: {logs:?}");
    assert!(!bridge.lock().await.initialized);
}

#[tokio::test]
async fn tool_call_cancelled_while_waiting_on_lifecycle_lock_during_initialize() {
    let init_started = Arc::new(Notify::new());
    let init_release = Arc::new(Notify::new());
    let init_started_hook = Arc::clone(&init_started);
    let init_release_hook = Arc::clone(&init_release);

    let server = AsyncMcpTestServer::start(move |body| {
        let init_started = Arc::clone(&init_started_hook);
        let init_release = Arc::clone(&init_release_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => mcp_init_reply(&id, "slow-init", &json!({ "tools": {} })),
                "notifications/initialized" => AsyncMcpResponse::empty(202),
                "tools/list" => {
                    init_started.notify_one();
                    init_release.notified().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        }),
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
        defer_tools: false,
        servers,
        ..McpConfig::default()
    }));

    let init_bridge = Arc::clone(&bridge);
    let init_task = tokio::spawn(async move {
        init_bridge
            .handle_request(RpcRequest::new(1, "initialize", json!({})))
            .await
    });
    init_started.notified().await;

    let cancel = CancellationToken::new();
    let mut call_fut = Box::pin(bridge.handle_request_with_cancel(
        RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "svc__ping", "arguments": {} }),
        ),
        cancel.clone(),
    ));
    assert!(
        futures_util::poll!(&mut call_fut).is_pending(),
        "tool/call should block on lifecycle lock while initialize is in flight"
    );

    cancel.cancel();
    let (resp, logs) = call_fut.await;
    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );
    assert!(logs.is_empty(), "unexpected logs: {logs:?}");

    init_release.notify_one();
    let init_resp = init_task.await.expect("join initialize");
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("manifest");
    assert_eq!(manifest.services[0].state, PluginServiceState::Ready);

    bridge.shutdown().await;
}

#[tokio::test]
async fn tool_call_cancelled_while_waiting_on_lifecycle_lock_during_reconnect() {
    let server = MockServer::start().await;
    MockMcpServerBuilder::new()
        .tool("ping", "Ping")
        .call_text_reply("pong")
        .mount(&server)
        .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(server.uri()));
    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;

    // Close the existing HTTP client transport so tool/call enters the reconnect path.
    let client = Arc::clone(bridge.lock().await.clients.get("svc").expect("svc client"));
    client.shutdown_shared().await;
    assert!(
        bridge
            .lock()
            .await
            .clients
            .get("svc")
            .expect("svc client")
            .is_closed()
    );

    let lifecycle = Arc::clone(&bridge.lock().await.lifecycle);
    let lifecycle_guard = lifecycle.lock_owned().await;

    let cancel = CancellationToken::new();
    let mut call_fut = Box::pin(bridge.handle_request_with_cancel(
        RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "svc__ping", "arguments": {} }),
        ),
        cancel.clone(),
    ));
    assert!(
        futures_util::poll!(&mut call_fut).is_pending(),
        "tool/call should block on lifecycle lock while another reconnect holds it"
    );

    cancel.cancel();
    let (resp, logs) = call_fut.await;
    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );
    assert!(logs.is_empty(), "unexpected logs: {logs:?}");

    drop(lifecycle_guard);
    bridge.shutdown().await;
}

#[tokio::test]
async fn mcp_auth_command_authenticates_reconnects_and_updates_manifest() {
    let (server, oauth_config) = mount_oauth_mcp_mock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_token_store(dir.path().join("tokens.json"));
    let mut servers = BTreeMap::new();
    servers.insert("oauth_srv".to_owned(), oauth_config);

    let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
    let url_tx = Arc::new(std::sync::Mutex::new(Some(url_tx)));
    let hook = Arc::new(move |url: &str| {
        if let Some(tx) = url_tx.lock().expect("lock").take() {
            _ = tx.send(url.to_owned());
        }
    });

    let bridge = TestBridge::with_oauth_harness(
        McpConfig {
            servers,
            ..McpConfig::default()
        },
        store,
        hook,
    );
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;

    // Reconnecting while unauthenticated formats AuthRequired summaries cleanly.
    let reconnect_single = bridge
        .handle_request(RpcRequest::new(
            2,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect oauth_srv" }),
        ))
        .await;
    let single_out: PluginCommandOutput =
        serde_json::from_value(reconnect_single.result.expect("res")).expect("out");
    assert!(single_out.content.contains("requires authentication"));

    let reconnect_all = bridge
        .handle_request(RpcRequest::new(
            3,
            "command/invoke",
            json!({ "name": "mcp", "args": "reconnect" }),
        ))
        .await;
    let all_out: PluginCommandOutput =
        serde_json::from_value(reconnect_all.result.expect("res")).expect("out");
    assert!(all_out.content.contains("auth required"));

    // Drive loopback callback when `/mcp auth oauth_srv` emits the authorization URL.
    let driver = tokio::spawn(drive_oauth_callback(url_rx));
    let auth_resp = bridge
        .handle_request(RpcRequest::new(
            4,
            "command/invoke",
            json!({ "name": "mcp", "args": "auth oauth_srv" }),
        ))
        .await;
    driver.await.expect("callback driver");

    let auth_out: PluginCommandOutput =
        serde_json::from_value(auth_resp.result.expect("res")).expect("out");
    assert!(
        auth_out
            .content
            .contains("Authenticated and connected MCP server `oauth_srv`: ready (1 tool)."),
        "unexpected content: {}",
        auth_out.content
    );
    let manifest = auth_out.manifest.expect("updated manifest");
    assert!(
        manifest
            .tools
            .iter()
            .any(|t| t.name == "oauth_srv__authed_ping")
    );
    assert!(
        manifest
            .services
            .iter()
            .any(|s| s.name == "oauth_srv" && s.state == PluginServiceState::Ready)
    );

    // Reject `/mcp auth` once bridge is shutting down.
    bridge.shutdown().await;
    let resp = bridge
        .handle_request(RpcRequest::new(
            5,
            "command/invoke",
            json!({ "name": "mcp", "args": "auth oauth_srv" }),
        ))
        .await;
    let err = resp.error.expect("shutdown error");
    assert_eq!(err.code, ox_jsonrpc::INVALID_REQUEST);
    drop(server);
}

#[tokio::test]
async fn mcp_auth_command_honors_cancel_request() {
    let (server, oauth_config) = mount_oauth_mcp_mock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_token_store(dir.path().join("tokens.json"));
    let mut servers = BTreeMap::new();
    servers.insert("oauth_srv".to_owned(), oauth_config);

    let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
    let url_tx = Arc::new(std::sync::Mutex::new(Some(url_tx)));
    let hook = Arc::new(move |url: &str| {
        if let Some(tx) = url_tx.lock().expect("lock").take() {
            _ = tx.send(url.to_owned());
        }
    });

    let bridge = Arc::new(TestBridge::with_oauth_harness(
        McpConfig {
            servers,
            ..McpConfig::default()
        },
        store,
        hook,
    ));
    _ = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;

    let cancel = CancellationToken::new();
    let bridge_task = Arc::clone(&bridge);
    let cancel_task = cancel.clone();
    let auth_task = tokio::spawn(async move {
        bridge_task
            .handle_request_with_cancel(
                RpcRequest::new(
                    2,
                    "command/invoke",
                    json!({ "name": "mcp", "args": "auth oauth_srv" }),
                ),
                cancel_task,
            )
            .await
    });

    _ = tokio::time::timeout(Duration::from_secs(5), url_rx)
        .await
        .expect("oauth url hook timed out")
        .expect("oauth url emitted");
    cancel.cancel();

    let (resp, _logs) = tokio::time::timeout(Duration::from_secs(5), auth_task)
        .await
        .expect("cancelled /mcp auth timed out")
        .expect("join auth task");
    assert_eq!(
        resp.error.expect("cancelled error").code,
        ox_jsonrpc::REQUEST_CANCELLED
    );

    bridge.shutdown().await;
    drop(server);
}

#[tokio::test]
async fn mcp_auth_command_rejects_unknown_non_oauth_and_stdio_servers() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "plain_http".to_owned(),
        http_server_config("https://plain.example.invalid/mcp".to_owned()),
    );
    servers.insert(
        "local_stdio".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::Single("true".to_owned()),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    for (req_id, args, expected) in [
        (1, "auth missing", "unknown MCP server `missing`"),
        (2, "auth plain_http", "does not have `[oauth]` configured"),
        (3, "auth local_stdio", "stdio server"),
    ] {
        let resp = bridge
            .handle_request(RpcRequest::new(
                req_id,
                "command/invoke",
                json!({ "name": "mcp", "args": args }),
            ))
            .await;
        let err = resp.error.expect("error");
        assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(
            err.message.contains(expected),
            "expected `{expected}` in `{}`",
            err.message
        );
    }
}

#[tokio::test]
async fn authenticate_server_cli_validates_and_authenticates_hermetically() {
    let empty_err = authenticate_server_cli(&McpConfig::default(), "missing")
        .await
        .expect_err("empty config must fail");
    assert!(
        empty_err
            .to_string()
            .contains("no MCP servers are configured")
    );

    let (server, oauth_config) = mount_oauth_mcp_mock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_token_store(dir.path().join("cli-tokens.json"));
    let mut servers = BTreeMap::new();
    servers.insert("oauth_srv".to_owned(), oauth_config);
    let config = McpConfig {
        servers,
        ..McpConfig::default()
    };

    let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
    let url_tx = Arc::new(std::sync::Mutex::new(Some(url_tx)));
    let hook = Arc::new(move |url: &str| {
        if let Some(tx) = url_tx.lock().expect("lock").take() {
            _ = tx.send(url.to_owned());
        }
    });

    let driver = tokio::spawn(drive_oauth_callback(url_rx));
    let msg = authenticate_server_cli_impl(&config, "oauth_srv", Some(store), Some(hook))
        .await
        .expect("standalone cli auth");
    driver.await.expect("callback driver");
    assert_eq!(msg, "Authenticated MCP server `oauth_srv`.");
    drop(server);
}

#[tokio::test]
async fn shutdown_closes_unresponsive_servers_concurrently_within_bounded_timeout() {
    let server = MockServer::start().await;
    let delete_arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut servers = BTreeMap::new();

    for idx in 1..=4 {
        let endpoint = format!("/hang-{idx}");
        MockMcpServerBuilder::new()
            .path(&endpoint)
            .session_id(format!("session-{idx}"))
            .tool("ping", "Ping tool")
            .mount(&server)
            .await;

        let arrivals = Arc::clone(&delete_arrivals);
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(endpoint.as_str()))
            .respond_with(move |_req: &wiremock::Request| {
                arrivals
                    .lock()
                    .expect("lock delete arrivals")
                    .push(Instant::now());
                wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5))
            })
            .mount(&server)
            .await;

        servers.insert(
            format!("srv_{idx}"),
            McpServerConfig::Http(HttpServerConfig {
                url: format!("{}{endpoint}", server.uri()),
                headers: BTreeMap::new(),
                header_files: BTreeMap::new(),
                bearer_token_file: None,
                auth_command: None,
                auth_command_ttl_secs: None,
                oauth: None,
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: Some(400),
                startup_timeout_ms: Some(2_000),
                max_list_pages: None,
                defer_tools: None,
                subagent_only: false,
            }),
        );
    }

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("manifest")).expect("deserialize manifest");
    assert_eq!(manifest.tools.len(), 4);

    let started = Instant::now();
    bridge.shutdown().await;
    let elapsed = started.elapsed();

    let arrivals = delete_arrivals.lock().expect("lock delete arrivals");
    assert_eq!(
        arrivals.len(),
        4,
        "expected all 4 servers to initiate DELETE teardown"
    );
    let first = arrivals.iter().min().copied().expect("first arrival");
    let last = arrivals.iter().max().copied().expect("last arrival");
    let spread = last.saturating_duration_since(first);

    assert!(
        spread < Duration::from_secs(1),
        "expected all 4 DELETE teardowns to overlap concurrently (spread {spread:?} >= 1s)"
    );
    assert!(
        elapsed >= Duration::from_millis(350),
        "expected hanging DELETE teardown to hit per-client 400ms timeout, finished in {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected 4 unresponsive servers with 400ms timeout to shut down concurrently, took {elapsed:?}"
    );
}

async fn mount_oauth_mcp_mock() -> (MockServer, McpServerConfig) {
    let server = MockServer::start().await;
    let uri = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": uri,
            "authorization_endpoint": format!("{uri}/authorize"),
            "token_endpoint": format!("{uri}/token"),
            "code_challenge_methods_supported": ["S256"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "oauth-access-1",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .mount(&server)
        .await;
    MockMcpServerBuilder::new()
        .path("/mcp")
        .require_header("authorization", "Bearer oauth-access-1")
        .tool("authed_ping", "Authenticated tool")
        .mount(&server)
        .await;

    let cfg = McpServerConfig::Http(HttpServerConfig {
        url: format!("{uri}/mcp"),
        headers: BTreeMap::new(),
        header_files: BTreeMap::new(),
        bearer_token_file: None,
        auth_command: None,
        auth_command_ttl_secs: None,
        oauth: Some(OAuthConfig {
            client_id: Some("test-cli".to_owned()),
            client_secret: None,
            client_secret_file: None,
            scopes: vec!["mcp:tools".to_owned()],
            authorization_server: Some(uri),
        }),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(2_000),
        max_list_pages: None,
        defer_tools: Some(false),
        subagent_only: false,
    });
    (server, cfg)
}

async fn drive_oauth_callback(url_rx: tokio::sync::oneshot::Receiver<String>) {
    let auth_url = url_rx.await.expect("auth url");
    let parsed = reqwest::Url::parse(&auth_url).expect("parse auth url");
    let redirect_uri = parsed
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .expect("redirect_uri");
    let state = parsed
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .expect("state");
    let resp = reqwest::Client::new()
        .get(format!("{redirect_uri}?code=test-code&state={state}"))
        .send()
        .await
        .expect("send callback");
    assert_eq!(resp.status(), 200);
}
