use std::collections::BTreeMap;

use serde_json::{Value, json};
use wiremock::MockServer;

use super::super::parse_command_args;
use super::{TestBridge, TestStdioClient, http_server_config, mock_mcp_command};
use crate::config::{CommandSpec, McpConfig, McpServerConfig, StdioServerConfig};
use crate::protocol::{PluginCommandArg, PluginManifest, RpcRequest};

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
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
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
    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocol_version": 1 },
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "command/list",
            "params": {},
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "command/invoke",
            "params": { "name": "gh:review", "args": "" },
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "command/invoke",
            "params": { "name": "gh:review", "args": "pr=42" },
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "command/invoke",
            "params": { "name": "bad_name", "args": "" },
        }),
    ];
    let mut lines = Vec::with_capacity(requests.len() + 1);
    for request in &requests {
        client.send_json(request).await;
        lines.push(client.read_json().await);
    }
    lines.push(client.shutdown_and_join(6).await);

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

    let init_resp = bridge
        .handle_request(RpcRequest::new(1, "initialize", json!({})))
        .await;
    let init_manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("manifest")).expect("manifest");
    assert_eq!(init_manifest.commands.len(), 2);
    assert_eq!(init_manifest.commands[0].name, "mcp");
    assert_eq!(init_manifest.commands[1].name, "gh:review");

    server.reset().await;
    let list_resp = bridge
        .handle_request(RpcRequest::new(2, "command/list", json!({})))
        .await;
    let commands = list_resp.result.expect("result")["commands"]
        .as_array()
        .expect("commands array")
        .clone();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["name"], json!("mcp"));
    assert_eq!(commands[1]["name"], json!("gh:review"));

    bridge.shutdown().await;
}
