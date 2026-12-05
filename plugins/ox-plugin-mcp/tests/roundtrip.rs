//! End-to-end integration tests for the `ox-plugin-mcp` binary.

use std::process::Stdio;

use indoc::indoc;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const MOCK_STDIO_SCRIPT: &str = indoc! {r#"
    while IFS= read -r line; do
      if printf '%s' "$line" | grep -q '"method":"initialize"'; then
        printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}}\n'
      elif printf '%s' "$line" | grep -q '"method":"tools/list"'; then
        printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}}\n'
      elif printf '%s' "$line" | grep -q '"method":"tools/call"'; then
        printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"stdio-ok"}],"isError":false}}\n'
      fi
    done
"#};

async fn start_mock_http_server() -> MockServer {
    let http_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock-http", "version": "0.1.0"}
                    }
                })),

                "notifications/initialized" => ResponseTemplate::new(202),

                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "fail",
                            "description": "Returns an error result",
                            "inputSchema": {"type": "object"}
                        }]
                    }
                })),

                "tools/call" => ResponseTemplate::new(200).set_body_raw(
                    format!(
                        "event: message\ndata: {}\n\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": "http-err"}],
                                "isError": true
                            }
                        })
                    ),
                    "text/event-stream",
                ),

                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&http_server)
        .await;
    http_server
}

#[tokio::test]
async fn binary_bridges_stdio_and_http_mcp_servers() {
    let http_server = start_mock_http_server().await;

    let script_file = NamedTempFile::with_suffix(".sh").expect("temp script");
    std::fs::write(script_file.path(), MOCK_STDIO_SCRIPT).expect("write script");

    let config_file = NamedTempFile::with_suffix(".toml").expect("temp config");
    std::fs::write(
        config_file.path(),
        format!(
            indoc! {r#"
                [servers.local]
                command = ["sh", "{script}"]

                [servers.remote]
                url = "{url}"
            "#},
            script = script_file.path().display(),
            url = http_server.uri(),
        ),
    )
    .expect("write config");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ox-plugin-mcp"))
        .arg("--config")
        .arg(config_file.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ox-plugin-mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout")).lines();

    // 1. initialize
    stdin
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write init");
    let init_line = stdout.next_line().await.expect("read init").expect("line");
    let init_resp: Value = serde_json::from_str(&init_line).expect("json");
    let tools = init_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["local__echo", "remote__fail"]);

    // 2. tool/call -> stdio server
    stdin
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","id":2,"method":"tool/call","params":{"name":"local__echo","arguments":{"text":"hi"}}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write stdio call");
    let stdio_line = stdout.next_line().await.expect("read stdio").expect("line");
    let stdio_resp: Value = serde_json::from_str(&stdio_line).expect("json");
    assert_eq!(stdio_resp["result"]["content"], json!("stdio-ok"));
    assert_eq!(stdio_resp["result"]["is_error"], json!(false));

    // 3. tool/call -> HTTP SSE server
    stdin
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","id":3,"method":"tool/call","params":{"name":"remote__fail","arguments":{}}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write http call");
    let http_line = stdout.next_line().await.expect("read http").expect("line");
    let http_resp: Value = serde_json::from_str(&http_line).expect("json");
    assert_eq!(http_resp["result"]["content"], json!("http-err"));
    assert_eq!(http_resp["result"]["is_error"], json!(true));

    // 4. shutdown
    stdin
        .write_all(
            concat!(
                r#"{"jsonrpc":"2.0","id":4,"method":"shutdown","params":{}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write shutdown");
    let shut_line = stdout
        .next_line()
        .await
        .expect("read shutdown")
        .expect("line");
    let shut_resp: Value = serde_json::from_str(&shut_line).expect("json");
    assert_eq!(shut_resp["result"], json!({}));

    let status = child.wait().await.expect("wait child");
    assert!(status.success());
}
