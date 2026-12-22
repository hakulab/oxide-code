use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use indoc::indoc;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, oneshot};
use wiremock::MockServer;

use super::server::serve_with_ready;
use super::{McpBridge, parse_command_args, serve};
use crate::config::{CommandSpec, HttpServerConfig, McpConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{
    HOST_METHOD_LOG, METHOD_SERVICE_RESTART, PluginCommandArg, PluginManifest, PluginServiceState,
    RpcRequest, RpcResponse, ServiceRestartResult,
};
use crate::test_support::MockMcpServerBuilder;

struct TestBridge(Mutex<McpBridge>);

impl TestBridge {
    fn new(config: McpConfig) -> Self {
        Self(Mutex::new(McpBridge::new(config)))
    }

    async fn handle_request(&self, req: RpcRequest) -> (Option<RpcResponse>, bool) {
        let result = McpBridge::dispatch_request(&self.0, req).await;
        (result.response, result.shutdown)
    }

    async fn shutdown(&self) {
        McpBridge::shutdown_shared(&self.0).await;
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, McpBridge> {
        self.0.lock().await
    }
}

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
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools,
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
    let (resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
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
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );

    let eager_bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers: eager_servers,
        ..McpConfig::default()
    });
    let (resp, _) = eager_bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
    assert_eq!(manifest.tools.len(), 1);
    assert!(!manifest.tools[0].deferred);
    assert_eq!(manifest.prompt_sections, Vec::new());

    let (sections_resp, _) = eager_bridge
        .handle_request(RpcRequest::new(2, "prompt/sections", json!({})))
        .await;
    assert_eq!(
        sections_resp.expect("response").result.expect("result")["sections"],
        json!([])
    );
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
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        defer_tools: false,
        servers: base_servers,
        ..McpConfig::default()
    });

    let (resp, _) = bridge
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
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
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
    let (resp, _) = bridge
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
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");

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
        let (resp, _) = bridge
            .handle_request(RpcRequest::new((idx + 1) as u64, "initialize", params))
            .await;
        let err = resp
            .expect("response")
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
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );
    servers.insert(
        "b_bad".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(vec!["false".into()]),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let (resp, should_exit) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    assert!(!should_exit);
    let manifest: PluginManifest =
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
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

    let (call_resp, _) = bridge
        .handle_request(RpcRequest::new(
            2,
            "tool/call",
            json!({ "name": "a_good__echo", "arguments": {} }),
        ))
        .await;
    assert_eq!(
        call_resp.expect("response").result.expect("result")["content"],
        json!("stdio-ok")
    );

    let (failed_call_resp, _) = bridge
        .handle_request(RpcRequest::new(
            3,
            "tool/call",
            json!({ "name": "b_bad__ping", "arguments": {} }),
        ))
        .await;
    let err = failed_call_resp.expect("response").error.expect("error");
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
                clear_proxy: false,
                timeout_ms: Some(30_000),
                startup_timeout_ms: Some(250),
                max_list_pages: None,
                defer_tools: None,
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
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let started = Instant::now();
    let (resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let elapsed = started.elapsed();

    let manifest: PluginManifest =
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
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
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: Some(400),
                startup_timeout_ms: Some(2_000),
                max_list_pages: None,
                defer_tools: None,
            }),
        );
    }

    let bridge = TestBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });
    let (resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.expect("response").result.expect("manifest"))
            .expect("deserialize manifest");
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

#[tokio::test]
async fn handle_request_covers_notifications_invalid_params_and_unknown_command_server() {
    let bridge = TestBridge::new(McpConfig::default());

    let (resp, should_exit) = bridge
        .handle_request(RpcRequest::notification(
            "notifications/cancelled",
            json!({}),
        ))
        .await;
    assert!(resp.is_none());
    assert!(!should_exit);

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
        let (resp, should_exit) = bridge
            .handle_request(RpcRequest::new(id, method, params))
            .await;
        assert!(!should_exit);
        let err = resp.expect("response").error.expect("error");
        assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(
            err.message.contains(expected_msg),
            "expected `{expected_msg}` in `{}`",
            err.message
        );
    }
}

#[tokio::test]
async fn serve_exposes_mcp_prompts_via_command_list_and_command_invoke() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "gh".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("prompts")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
        }),
    );
    let config = McpConfig {
        servers,
        ..McpConfig::default()
    };

    let input = indoc! {r#"
        {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}
        {"jsonrpc":"2.0","id":2,"method":"command/list","params":{}}
        {"jsonrpc":"2.0","id":3,"method":"command/invoke","params":{"name":"gh:review","args":""}}
        {"jsonrpc":"2.0","id":4,"method":"command/invoke","params":{"name":"gh:review","args":"pr=42"}}
        {"jsonrpc":"2.0","id":5,"method":"command/invoke","params":{"name":"bad_name","args":""}}
        {"jsonrpc":"2.0","id":6,"method":"shutdown","params":{}}
    "#};
    let mut output = Vec::new();
    serve(input.as_bytes(), &mut output, config, None)
        .await
        .expect("serve succeeds");

    let lines: Vec<Value> = String::from_utf8(output)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect();
    assert_eq!(lines.len(), 6);
    assert_eq!(lines[0]["result"]["commands"][0]["name"], json!("mcp"));
    assert_eq!(
        lines[0]["result"]["commands"][1]["name"],
        json!("gh:review")
    );
    assert_eq!(lines[1]["result"]["commands"][0]["name"], json!("mcp"));
    assert_eq!(
        lines[1]["result"]["commands"][1]["name"],
        json!("gh:review")
    );
    assert_eq!(lines[2]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
    assert!(
        lines[2]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("pr")
    );
    assert_eq!(lines[3]["result"]["content"], json!("Please review PR #42"));
    assert_eq!(lines[3]["result"]["mode"], json!("prompt"));
    assert_eq!(lines[4]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
    assert_eq!(lines[5]["result"], json!({}));
}

#[tokio::test]
async fn serve_rejects_ambiguous_server_names_in_deserialized_config() {
    let config = serde_json::from_value(json!({
        "servers": {"docs_": {"url": "https://example.com/mcp"}}
    }))
    .expect("deserialize config");

    let err = serve(tokio::io::empty(), tokio::io::sink(), config, None)
        .await
        .expect_err("ambiguous server name should fail");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("docs_"));
}

#[tokio::test]
async fn serve_reports_parse_error_unknown_method_and_invalid_tool_name() {
    let input = indoc! {r#"
        not valid json
        {"jsonrpc":"2.0","id":1,"method":"tool/call","params":{"name":"unqualified","arguments":{}}}
        {"jsonrpc":"2.0","id":2,"method":"tool/call","params":{"name":"missing__tool","arguments":{}}}
        {"jsonrpc":"2.0","id":3,"method":"unknown/method","params":{}}
        {"jsonrpc":"1.0","id":7,"method":"tools/list"}
    "#};
    let mut output = Vec::new();
    serve(input.as_bytes(), &mut output, McpConfig::default(), None)
        .await
        .expect("serve succeeds");

    let lines: Vec<Value> = String::from_utf8(output)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["error"]["code"], json!(ox_jsonrpc::PARSE_ERROR));
    assert_eq!(lines[1]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
    assert_eq!(lines[2]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
    assert_eq!(
        lines[3]["error"]["code"],
        json!(ox_jsonrpc::METHOD_NOT_FOUND)
    );
    assert_eq!(lines[4]["id"], json!(7));
    assert_eq!(
        lines[4]["error"]["code"],
        json!(ox_jsonrpc::INVALID_REQUEST)
    );
}

#[tokio::test]
async fn serve_with_socket_sets_0600_permissions_and_removes_socket_on_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("mcp.sock");
    let (mut stdio_client, server_task) = start_test_socket_server(sock_path.clone()).await;

    let mode = std::fs::metadata(&sock_path)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    stdio_client
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write stdio shutdown");
    drop(stdio_client);

    server_task
        .await
        .expect("server task")
        .expect("serve_with_ready succeeds");
    assert!(!sock_path.exists(), "socket file should be removed on exit");
}

#[tokio::test]
async fn serve_with_socket_rejects_lifecycle_methods_on_socket_and_stays_alive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("mcp.sock");
    let (mut stdio_client, server_task) = start_test_socket_server(sock_path.clone()).await;

    let stream = UnixStream::connect(&sock_path)
        .await
        .expect("connect to Unix socket");
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    for (idx, method) in ["shutdown", "initialize"].into_iter().enumerate() {
        let id = idx + 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": { "protocol_version": 1 },
        });
        write_half
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write rejected socket method");
        write_half.flush().await.expect("flush");

        line.clear();
        reader.read_line(&mut line).await.expect("read error");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse error response");
        assert_eq!(
            resp["error"]["code"],
            json!(ox_jsonrpc::INVALID_REQUEST),
            "method `{method}` should be rejected on socket"
        );
    }

    write_half
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write tools/list");
    write_half.flush().await.expect("flush");

    line.clear();
    reader.read_line(&mut line).await.expect("read tools/list");
    let resp: Value = serde_json::from_str(line.trim()).expect("parse tools/list");
    assert_eq!(resp["result"]["tools"], json!([]));

    stdio_client
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":4,"method":"shutdown","params":{}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write stdio shutdown");
    drop(stdio_client);

    server_task
        .await
        .expect("server task")
        .expect("serve_with_ready succeeds");
}

#[tokio::test]
async fn serve_with_socket_refuses_to_overwrite_non_socket_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let regular_file = dir.path().join("not-a-socket");
    std::fs::write(&regular_file, b"keep").expect("write regular file");

    let (stdio_server, _stdio_client) = tokio::io::duplex(64);
    let err = serve(
        stdio_server,
        tokio::io::sink(),
        McpConfig::default(),
        Some(regular_file.clone()),
    )
    .await
    .expect_err("non-socket path should be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(regular_file.exists());
}

#[tokio::test]
async fn serve_with_socket_rejects_second_listener_on_live_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("mcp.sock");
    let (mut stdio_client, server_task) = start_test_socket_server(sock_path.clone()).await;

    let (second_stdio, _second_client) = tokio::io::duplex(64);
    let err = serve(
        second_stdio,
        tokio::io::sink(),
        McpConfig::default(),
        Some(sock_path),
    )
    .await
    .expect_err("second listener on live socket must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

    stdio_client
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write stdio shutdown");
    drop(stdio_client);

    server_task
        .await
        .expect("server task")
        .expect("serve_with_ready succeeds");
}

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

#[test]
fn parse_command_args_handles_named_quoted_and_positional_fallback() {
    let declared = vec![
        PluginCommandArg {
            name: "pr".to_owned(),
            description: None,
            required: true,
        },
        PluginCommandArg {
            name: "focus".to_owned(),
            description: None,
            required: false,
        },
    ];

    assert_eq!(
        parse_command_args(r#"pr=42 focus="error handling""#, &declared),
        BTreeMap::from([
            ("focus".to_owned(), "error handling".to_owned()),
            ("pr".to_owned(), "42".to_owned()),
        ])
    );
    assert_eq!(
        parse_command_args("42 'edge cases'", &declared),
        BTreeMap::from([
            ("focus".to_owned(), "edge cases".to_owned()),
            ("pr".to_owned(), "42".to_owned()),
        ])
    );
    assert_eq!(
        parse_command_args(r#"focus="a \"b\" \\ c" 99"#, &declared),
        BTreeMap::from([
            ("focus".to_owned(), r#"a "b" \ c"#.to_owned()),
            ("pr".to_owned(), "99".to_owned()),
        ])
    );
    assert_eq!(
        parse_command_args(r#""a=b""#, &declared),
        BTreeMap::from([("pr".to_owned(), "a=b".to_owned())])
    );
}

#[test]
fn parse_command_args_treats_undeclared_equals_as_positional_and_joins_trailing_tokens() {
    let single_arg = vec![PluginCommandArg {
        name: "task".to_owned(),
        description: None,
        required: true,
    }];
    assert_eq!(
        parse_command_args("fix the bug", &single_arg),
        BTreeMap::from([("task".to_owned(), "fix the bug".to_owned())])
    );

    let url_and_note = vec![
        PluginCommandArg {
            name: "url".to_owned(),
            description: None,
            required: true,
        },
        PluginCommandArg {
            name: "note".to_owned(),
            description: None,
            required: false,
        },
    ];
    assert_eq!(
        parse_command_args(
            "https://example.com?foo=bar check query params",
            &url_and_note
        ),
        BTreeMap::from([
            ("note".to_owned(), "check query params".to_owned()),
            ("url".to_owned(), "https://example.com?foo=bar".to_owned()),
        ])
    );
}

#[tokio::test]
async fn refresh_commands_retains_prior_commands_when_server_list_prompts_fails() {
    let server = MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse body");
            let method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => wiremock::ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "session-1")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "prompts": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    })),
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
                        "prompts": [{ "name": "review", "description": "Review PR" }]
                    }
                })),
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

    let (init_resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.expect("init").result.expect("manifest"))
            .expect("manifest");
    assert_eq!(init_manifest.commands.len(), 2);
    assert_eq!(init_manifest.commands[0].name, "mcp");
    assert_eq!(init_manifest.commands[1].name, "gh:review");

    server.reset().await;
    let (list_resp, _) = bridge
        .handle_request(RpcRequest::new(2, "command/list", json!({})))
        .await;
    let commands = list_resp.expect("list").result.expect("result")["commands"]
        .as_array()
        .expect("commands array")
        .clone();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["name"], json!("mcp"));
    assert_eq!(commands[1]["name"], json!("gh:review"));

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

    let (init_resp, _) = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.expect("init").result.expect("manifest"))
            .expect("manifest");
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

async fn mount_prompt_reconnect_server(
    server: &MockServer,
    fail_init: Arc<std::sync::atomic::AtomicBool>,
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

#[tokio::test]
async fn http_reconnect_deduplicates_stale_expected_client_and_surfaces_failed_prompt_retry() {
    let fail_init = Arc::new(std::sync::atomic::AtomicBool::new(false));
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

    // Reconnect via service/restart replaces the client; a stale caller passing `first_client`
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
async fn serve_isolates_stdio_server_stderr_and_emits_host_log_warn_on_startup_failure() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "chrome".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("startup-failure")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(2_000),
            max_list_pages: None,
            defer_tools: None,
        }),
    );
    let config = McpConfig {
        servers,
        ..McpConfig::default()
    };

    let input = indoc! {r#"
        {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}
        {"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}}
    "#};
    let mut output = Vec::new();
    serve(input.as_bytes(), &mut output, config, None)
        .await
        .expect("serve succeeds");

    let lines: Vec<Value> = String::from_utf8(output)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect();
    assert_eq!(lines.len(), 3);

    let log_note = &lines[0];
    assert_eq!(log_note["method"], json!(HOST_METHOD_LOG));
    assert!(log_note.get("id").is_none());
    assert_eq!(log_note["params"]["level"], json!("warn"));
    assert_eq!(log_note["params"]["target"], json!("ox_plugin_mcp"));
    let log_message = log_note["params"]["message"].as_str().expect("log message");
    assert!(log_message.contains("chrome"), "message: {log_message}");
    assert!(
        log_message.contains("Error: No such option '--executable-path'"),
        "message: {log_message}"
    );

    let manifest: PluginManifest =
        serde_json::from_value(lines[1]["result"].clone()).expect("manifest");
    assert_eq!(manifest.services.len(), 1);
    assert_eq!(manifest.services[0].name, "chrome");
    assert_eq!(manifest.services[0].state, PluginServiceState::Failed);
    let service_err = manifest.services[0]
        .error
        .as_deref()
        .expect("service error");
    assert!(
        service_err.contains("Error: No such option '--executable-path'"),
        "service error: {service_err}"
    );
    assert_eq!(lines[2]["result"], json!({}));
}

#[tokio::test]
async fn serve_with_socket_omits_host_log_notifications_on_socket_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("mcp.sock");
    let mut servers = BTreeMap::new();
    servers.insert(
        "broken".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("startup-failure")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(2_000),
            max_list_pages: None,
            defer_tools: None,
        }),
    );
    let config = McpConfig {
        servers,
        ..McpConfig::default()
    };

    let (mut stdio_client, stdio_server) = tokio::io::duplex(4096);
    let (ready_tx, ready_rx) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        serve_with_ready(
            stdio_server,
            tokio::io::sink(),
            config,
            Some(sock_path),
            Some(ready_tx),
        )
        .await
    });
    ready_rx.await.expect("socket listener bound");

    let stream = UnixStream::connect(dir.path().join("mcp.sock"))
        .await
        .expect("connect to Unix socket");
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    write_half
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":1,"method":"service/restart","params":{"name":"broken"}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write service/restart");
    write_half.flush().await.expect("flush");

    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read response");
    let resp: Value = serde_json::from_str(line.trim()).expect("parse json response");
    assert_eq!(resp["id"], json!(1));
    assert!(resp.get("method").is_none());
    assert_eq!(resp["result"]["service"]["name"], json!("broken"));
    assert_eq!(resp["result"]["service"]["state"], json!("failed"));

    stdio_client
        .write_all(
            indoc! {r#"
                {"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}}
            "#}
            .as_bytes(),
        )
        .await
        .expect("write stdio shutdown");
    drop(stdio_client);
    server_task
        .await
        .expect("server task")
        .expect("serve_with_ready succeeds");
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
async fn initialize_merges_inline_max_list_pages_and_rejects_zero() {
    let bridge = TestBridge::new(McpConfig::default());
    let (bad_resp, _) = bridge
        .handle_request(RpcRequest::new(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": { "max_list_pages": 0 }
            }),
        ))
        .await;
    let bad_err = bad_resp.expect("resp").error.expect("zero should fail");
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

    let (init_resp, _) = bridge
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
        serde_json::from_value(init_resp.expect("resp").result.expect("manifest"))
            .expect("manifest");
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

fn http_server_config(url: String) -> McpServerConfig {
    McpServerConfig::Http(HttpServerConfig {
        url,
        headers: BTreeMap::new(),
        header_files: BTreeMap::new(),
        bearer_token_file: None,
        auth_command: None,
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(2_000),
        max_list_pages: None,
        defer_tools: None,
    })
}

fn mock_mcp_command(mode: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_mcp.sh");
    vec![
        "sh".to_owned(),
        path.to_string_lossy().into_owned(),
        mode.to_owned(),
    ]
}

async fn start_test_socket_server(
    sock_path: PathBuf,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (stdio_client, stdio_server) = tokio::io::duplex(4096);
    let (ready_tx, ready_rx) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        serve_with_ready(
            stdio_server,
            tokio::io::sink(),
            McpConfig::default(),
            Some(sock_path),
            Some(ready_tx),
        )
        .await
    });

    ready_rx.await.expect("socket listener bound");
    (stdio_client, server_task)
}
