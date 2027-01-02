use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use indoc::indoc;
use ox_jsonrpc::CANCEL_REQUEST_METHOD;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Barrier, Notify, oneshot};

use super::super::serve;
use super::super::server::serve_with_ready;
use super::{TestStdioClient, http_server_config, mock_mcp_command};
use crate::config::{CommandSpec, McpConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{HOST_METHOD_LOG, PluginManifest, PluginServiceState};
use crate::test_support::{AsyncMcpResponse, AsyncMcpTestServer, mcp_init_reply, mcp_text_reply};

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
    let mut client = TestStdioClient::spawn(McpConfig::default());

    let inputs = [
        "not valid json",
        r#"{"jsonrpc":"2.0","id":1,"method":"tool/call","params":{"name":"unqualified","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tool/call","params":{"name":"missing__tool","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"unknown/method","params":{}}"#,
        r#"{"jsonrpc":"1.0","id":7,"method":"tools/list"}"#,
    ];

    client
        .send_line(r#"{"jsonrpc":"2.0","method":"notifications/unknown","params":{}}"#)
        .await;

    let mut lines = Vec::with_capacity(inputs.len());
    for line in inputs {
        client.send_line(line).await;
        lines.push(client.read_json().await);
    }
    _ = client.shutdown_and_join(99).await;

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
async fn serve_isolates_stdio_server_stderr_and_emits_host_log_warn_on_startup_failure() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "chrome".to_owned(),
        McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(mock_mcp_command("startup-failure")),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(2_000),
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        }),
    );
    let config = McpConfig {
        servers,
        ..McpConfig::default()
    };

    let mut client = TestStdioClient::spawn(config);
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;

    let log_note = client.read_json().await;
    let init_resp = client.read_json().await;
    let shutdown_resp = client.shutdown_and_join(2).await;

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
        serde_json::from_value(init_resp["result"].clone()).expect("manifest");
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
    assert_eq!(shutdown_resp["result"], json!({}));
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
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(2_000),
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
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
async fn serve_dispatches_concurrent_tool_calls_across_servers() {
    let barrier = Arc::new(Barrier::new(2));
    let alpha = start_barrier_tool_server("slow_a", "from-alpha", Arc::clone(&barrier)).await;
    let beta = start_barrier_tool_server("slow_b", "from-beta", barrier).await;

    let mut servers = BTreeMap::new();
    servers.insert("alpha".to_owned(), http_server_config(alpha.url()));
    servers.insert("beta".to_owned(), http_server_config(beta.url()));
    let config = McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    };

    let mut client = TestStdioClient::spawn(config);
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    let init_resp = client.read_json().await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp["result"].clone()).expect("manifest");
    assert!(manifest.capabilities.cancellation);

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tool/call",
            "params": { "name": "alpha__slow_a", "arguments": {} },
        }))
        .await;
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tool/call",
            "params": { "name": "beta__slow_b", "arguments": {} },
        }))
        .await;

    let mut replies = BTreeMap::new();
    for _ in 0..2 {
        let frame = client.read_json().await;
        let id = frame["id"].as_u64().expect("response id");
        replies.insert(id, frame);
    }

    assert_eq!(replies[&2]["result"]["content"], json!("from-alpha"));
    assert_eq!(replies[&3]["result"]["content"], json!("from-beta"));

    let shutdown = client.shutdown_and_join(4).await;
    assert_eq!(shutdown["result"], json!({}));
}

#[tokio::test]
async fn serve_dispatches_concurrent_tool_calls_on_same_server() {
    let barrier = Arc::new(Barrier::new(2));
    let svc = AsyncMcpTestServer::start(move |body| {
        let barrier = Arc::clone(&barrier);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => mcp_init_reply(&id, "same-srv", &json!({ "tools": {} })),

                "notifications/initialized" => AsyncMcpResponse::empty(202),

                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "work",
                                "description": "Concurrent tool",
                                "inputSchema": { "type": "object" },
                                "annotations": { "readOnlyHint": true }
                            }]
                        }
                    }),
                ),

                "tools/call" => {
                    _ = barrier.wait().await;
                    let tag = body["params"]["arguments"]["tag"]
                        .as_str()
                        .unwrap_or("missing");
                    mcp_text_reply(&id, &format!("done:{tag}"))
                }

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(svc.url()));
    let config = McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    };

    let mut client = TestStdioClient::spawn(config);
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    _ = client.read_json().await;

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tool/call",
            "params": { "name": "svc__work", "arguments": { "tag": "first" } },
        }))
        .await;
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tool/call",
            "params": { "name": "svc__work", "arguments": { "tag": "second" } },
        }))
        .await;

    let mut replies = BTreeMap::new();
    for _ in 0..2 {
        let frame = client.read_json().await;
        let id = frame["id"].as_u64().expect("response id");
        replies.insert(id, frame);
    }

    assert_eq!(replies[&2]["result"]["content"], json!("done:first"));
    assert_eq!(replies[&3]["result"]["content"], json!("done:second"));

    let shutdown = client.shutdown_and_join(4).await;
    assert_eq!(shutdown["result"], json!({}));
}

#[tokio::test]
async fn serve_cancel_request_isolates_sibling_and_avoids_reconnect() {
    let cancel_srv = start_cancel_tool_server().await;

    let mut servers = BTreeMap::new();
    servers.insert(
        "svc".to_owned(),
        http_server_config(cancel_srv.server.url()),
    );
    let config = McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    };

    let mut client = TestStdioClient::spawn(config);
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    let init_resp = client.read_json().await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp["result"].clone()).expect("manifest");
    assert!(manifest.capabilities.cancellation);
    assert_eq!(cancel_srv.init_count.load(Ordering::SeqCst), 1);

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tool/call",
            "params": { "name": "svc__hang", "arguments": {} },
        }))
        .await;
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tool/call",
            "params": { "name": "svc__quick", "arguments": {} },
        }))
        .await;

    tokio::join!(
        cancel_srv.hang_started.notified(),
        cancel_srv.quick_started.notified()
    );

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "method": CANCEL_REQUEST_METHOD,
            "params": { "id": 2 },
        }))
        .await;

    let cancelled_resp = client.read_json().await;
    assert!(
        cancelled_resp.get("method").is_none(),
        "cancellation must not emit a host/log warning: {cancelled_resp}"
    );
    assert_eq!(cancelled_resp["id"], json!(2));
    assert_eq!(
        cancelled_resp["error"]["code"],
        json!(ox_jsonrpc::REQUEST_CANCELLED)
    );

    cancel_srv.quick_release.notify_one();

    let sibling_resp = client.read_json().await;
    assert!(
        sibling_resp.get("method").is_none(),
        "sibling call must not emit a host/log warning: {sibling_resp}"
    );
    assert_eq!(sibling_resp["id"], json!(3));
    assert_eq!(sibling_resp["result"]["content"], json!("quick-ok"));
    assert_eq!(
        cancel_srv.init_count.load(Ordering::SeqCst),
        1,
        "cancellation must not trigger HTTP reconnection"
    );

    cancel_srv.hang_release.notify_one();
    let shutdown = client.shutdown_and_join(4).await;
    assert_eq!(shutdown["result"], json!({}));
}

#[tokio::test]
async fn serve_shutdown_cancels_in_flight_tool_call_promptly() {
    let cancel_srv = start_cancel_tool_server().await;
    let mut servers = BTreeMap::new();
    servers.insert(
        "svc".to_owned(),
        http_server_config(cancel_srv.server.url()),
    );
    let mut client = TestStdioClient::spawn(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    _ = client.read_json().await;

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tool/call",
            "params": { "name": "svc__hang", "arguments": {} },
        }))
        .await;
    cancel_srv.hang_started.notified().await;

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "shutdown",
            "params": {},
        }))
        .await;
    let (call_resp, shutdown_resp) = tokio::time::timeout(Duration::from_secs(5), async {
        let call_resp = client.read_json().await;
        let shutdown_resp = client.read_json().await;
        drop(client.writer);
        drop(client.reader);
        client
            .server_task
            .await
            .expect("join serve task")
            .expect("serve succeeds");
        (call_resp, shutdown_resp)
    })
    .await
    .expect("shutdown should unwind in-flight tool/call before hang_release is notified");
    assert!(
        call_resp.get("method").is_none(),
        "shutdown cancellation must not emit host/log warning: {call_resp}"
    );
    assert_eq!(call_resp["id"], json!(2));
    assert_eq!(
        call_resp["error"]["code"],
        json!(ox_jsonrpc::REQUEST_CANCELLED)
    );
    assert_eq!(shutdown_resp["id"], json!(3));
    assert_eq!(shutdown_resp["result"], json!({}));
    assert_eq!(cancel_srv.init_count.load(Ordering::SeqCst), 1);
    cancel_srv.hang_release.notify_one();
}

#[tokio::test]
async fn serve_shutdown_cancels_in_flight_initialize_promptly() {
    let init_started = Arc::new(Notify::new());
    let init_release = Arc::new(Notify::new());
    let init_started_hook = Arc::clone(&init_started);
    let init_release_hook = Arc::clone(&init_release);
    let slow_init_srv = AsyncMcpTestServer::start(move |body| {
        let init_started = Arc::clone(&init_started_hook);
        let init_release = Arc::clone(&init_release_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => mcp_init_reply(&id, "slow-init", &json!({ "tools": {} })),
                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }
                "tools/list" => {
                    init_started.notify_one();
                    init_release.notified().await;
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "tools": [] }
                        }),
                    )
                }
                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut init_servers = BTreeMap::new();
    init_servers.insert("svc".to_owned(), http_server_config(slow_init_srv.url()));
    let mut init_client = TestStdioClient::spawn(McpConfig {
        defer_tools: false,
        servers: init_servers,
        ..McpConfig::default()
    });
    init_client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    init_started.notified().await;

    init_client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "shutdown",
            "params": {},
        }))
        .await;
    let replies = tokio::time::timeout(Duration::from_secs(5), async {
        let mut replies = BTreeMap::new();
        while replies.len() < 2 {
            let frame = init_client.read_json().await;
            assert!(
                frame.get("method").is_none(),
                "shutdown during initialize must not emit host/log warnings: {frame}"
            );
            let id = frame["id"].as_u64().expect("response id");
            replies.insert(id, frame);
        }
        drop(init_client.writer);
        drop(init_client.reader);
        init_client
            .server_task
            .await
            .expect("join init serve task")
            .expect("serve succeeds");
        replies
    })
    .await
    .expect("shutdown should unwind in-flight initialize before init_release is notified");
    assert_eq!(
        replies[&10]["error"]["code"],
        json!(ox_jsonrpc::REQUEST_CANCELLED)
    );
    assert_eq!(replies[&11]["result"], json!({}));
    init_release.notify_one();
}

#[tokio::test]
async fn serve_cancel_request_cancels_in_flight_command_list() {
    let prompts_started = Arc::new(Notify::new());
    let prompts_release = Arc::new(Notify::new());
    let prompts_calls = Arc::new(AtomicUsize::new(0));
    let prompts_started_hook = Arc::clone(&prompts_started);
    let prompts_release_hook = Arc::clone(&prompts_release);
    let prompts_calls_hook = Arc::clone(&prompts_calls);

    let slow_prompts_srv = AsyncMcpTestServer::start(move |body| {
        let prompts_started = Arc::clone(&prompts_started_hook);
        let prompts_release = Arc::clone(&prompts_release_hook);
        let prompts_calls = Arc::clone(&prompts_calls_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    mcp_init_reply(&id, "slow-prompts", &json!({ "tools": {}, "prompts": {} }))
                }
                "notifications/initialized" | "notifications/cancelled" => {
                    AsyncMcpResponse::empty(202)
                }
                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [] }
                    }),
                ),
                "prompts/list" => {
                    if prompts_calls.fetch_add(1, Ordering::SeqCst) > 0 {
                        prompts_started.notify_one();
                        prompts_release.notified().await;
                    }
                    AsyncMcpResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "prompts": [] }
                        }),
                    )
                }
                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    let mut servers = BTreeMap::new();
    servers.insert("svc".to_owned(), http_server_config(slow_prompts_srv.url()));
    let mut client = TestStdioClient::spawn(McpConfig {
        defer_tools: false,
        servers,
        ..McpConfig::default()
    });
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }))
        .await;
    _ = client.read_json().await;

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "command/list",
            "params": {},
        }))
        .await;
    prompts_started.notified().await;

    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": 2 },
        }))
        .await;

    let cancel_resp = tokio::time::timeout(Duration::from_secs(5), client.read_json())
        .await
        .expect("command/list should unwind promptly on $/cancelRequest");
    assert_eq!(cancel_resp["id"], json!(2));
    assert_eq!(
        cancel_resp["error"]["code"],
        json!(ox_jsonrpc::REQUEST_CANCELLED)
    );

    prompts_release.notify_one();
    let shutdown = client.shutdown_and_join(3).await;
    assert_eq!(shutdown["result"], json!({}));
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

async fn start_barrier_tool_server(
    tool_name: &'static str,
    reply_text: &'static str,
    barrier: Arc<Barrier>,
) -> AsyncMcpTestServer {
    AsyncMcpTestServer::start(move |body| {
        let barrier = Arc::clone(&barrier);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => mcp_init_reply(&id, "barrier-srv", &json!({ "tools": {} })),

                "notifications/initialized" => AsyncMcpResponse::empty(202),

                "tools/list" => AsyncMcpResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": tool_name,
                                "description": "Barrier tool",
                                "inputSchema": { "type": "object" },
                                "annotations": { "readOnlyHint": true }
                            }]
                        }
                    }),
                ),

                "tools/call" => {
                    _ = barrier.wait().await;
                    mcp_text_reply(&id, reply_text)
                }

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await
}

struct CancelToolServer {
    server: AsyncMcpTestServer,
    init_count: Arc<AtomicUsize>,
    hang_started: Arc<Notify>,
    hang_release: Arc<Notify>,
    quick_started: Arc<Notify>,
    quick_release: Arc<Notify>,
}

async fn start_cancel_tool_server() -> CancelToolServer {
    let init_count = Arc::new(AtomicUsize::new(0));
    let hang_started = Arc::new(Notify::new());
    let hang_release = Arc::new(Notify::new());
    let quick_started = Arc::new(Notify::new());
    let quick_release = Arc::new(Notify::new());

    let init_count_hook = Arc::clone(&init_count);
    let hang_started_hook = Arc::clone(&hang_started);
    let hang_release_hook = Arc::clone(&hang_release);
    let quick_started_hook = Arc::clone(&quick_started);
    let quick_release_hook = Arc::clone(&quick_release);

    let server = AsyncMcpTestServer::start(move |body| {
        let init_count = Arc::clone(&init_count_hook);
        let hang_started = Arc::clone(&hang_started_hook);
        let hang_release = Arc::clone(&hang_release_hook);
        let quick_started = Arc::clone(&quick_started_hook);
        let quick_release = Arc::clone(&quick_release_hook);
        async move {
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => {
                    init_count.fetch_add(1, Ordering::SeqCst);
                    mcp_init_reply(&id, "cancel-srv", &json!({ "tools": {} }))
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
                                    "name": "hang",
                                    "description": "Blocks until cancelled",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                },
                                {
                                    "name": "quick",
                                    "description": "Waits for sibling release",
                                    "inputSchema": { "type": "object" },
                                    "annotations": { "readOnlyHint": true }
                                }
                            ]
                        }
                    }),
                ),

                "tools/call" => match body["params"]["name"].as_str().unwrap_or("") {
                    "hang" => {
                        hang_started.notify_one();
                        hang_release.notified().await;
                        mcp_text_reply(&id, "hang-done")
                    }

                    "quick" => {
                        quick_started.notify_one();
                        quick_release.notified().await;
                        mcp_text_reply(&id, "quick-ok")
                    }

                    _ => AsyncMcpResponse::empty(400),
                },

                _ => AsyncMcpResponse::empty(400),
            }
        }
    })
    .await;

    CancelToolServer {
        server,
        init_count,
        hang_started,
        hang_release,
        quick_started,
        quick_release,
    }
}
