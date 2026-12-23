use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use indoc::indoc;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use super::super::serve;
use super::super::server::serve_with_ready;
use super::mock_mcp_command;
use crate::config::{CommandSpec, McpConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{HOST_METHOD_LOG, PluginManifest, PluginServiceState};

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
            subagent_only: false,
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
