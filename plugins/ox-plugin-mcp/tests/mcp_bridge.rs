//! Offline end-to-end integration test for `ox-plugin-mcp` over real process stdio.

use std::collections::BTreeMap;
use std::sync::Arc;

use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig, PromptSectionsParams};
use ox_plugin_mcp::mcp::MCP_PROTOCOL_VERSION;
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[tokio::test]
async fn mcp_bridge_http_initialize_list_call_shutdown() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse MCP JSON body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);

            match rpc_method {
                "initialize" => ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "mcp-test-session")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    })),

                "notifications/initialized" => ResponseTemplate::new(202),

                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "ping",
                            "description": "Returns pong",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "msg": { "type": "string" }
                                }
                            }
                        }]
                    }
                })),

                "tools/call" => {
                    let msg = body["params"]["arguments"]["msg"]
                        .as_str()
                        .unwrap_or("empty");
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("pong:{msg}") }],
                            "isError": false
                        }
                    }))
                }

                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&server)
        .await;

    let config = PluginConfig {
        name: "ox-plugin-mcp".to_owned(),
        command: vec![
            env!("CARGO_BIN_EXE_ox-plugin-mcp").to_owned(),
            "--http".to_owned(),
            format!("remote={}", server.uri()),
        ],
        enabled: None,
        timeout_ms: Some(10_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn ox-plugin-mcp");

    let tools = &client.manifest().tools;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "remote__ping");
    assert!(tools[0].deferred);

    let manifest_sections = &client.manifest().prompt_sections;
    assert_eq!(manifest_sections.len(), 1);
    assert_eq!(manifest_sections[0].name, "mcp_tools");
    assert!(manifest_sections[0].content.contains("remote__ping"));
    assert!(manifest_sections[0].content.contains("load_tool_schemas"));

    let rpc_sections = client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .expect("query prompt/sections");
    assert_eq!(rpc_sections, *manifest_sections);

    let output = client
        .call_tool(
            "remote__ping",
            json!({ "msg": "hello" }),
            ox_core::plugin::ToolCallOptions::default(),
        )
        .await
        .expect("call remote__ping");
    assert_eq!(output.content, "pong:hello");
    assert!(!output.is_error);

    client.shutdown().await.expect("shutdown ox-plugin-mcp");
}
