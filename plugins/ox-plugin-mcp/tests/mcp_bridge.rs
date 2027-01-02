//! Offline end-to-end integration test for `ox-plugin-mcp` over real process stdio.

use std::collections::BTreeMap;
use std::sync::Arc;

use ox_core::plugin::{
    NoopHostCallback, PluginClient, PluginCommandContext, PluginCommandOutputMode, PluginConfig,
    PromptSectionsParams,
};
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
                            "protocolVersion": "2024-11-05",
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
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn ox-plugin-mcp");

    let manifest = client.manifest();
    let tools = &manifest.tools;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "remote__ping");
    assert!(tools[0].deferred);

    let manifest_sections = &manifest.prompt_sections;
    assert_eq!(manifest_sections.len(), 1);
    assert_eq!(manifest_sections[0].name, "mcp_tools");
    assert!(manifest_sections[0].content.contains("remote__ping"));
    assert!(manifest_sections[0].content.contains("load_tool_schemas"));

    let rpc_sections = client
        .prompt_sections(&PromptSectionsParams::default())
        .await
        .expect("query prompt/sections");
    assert_eq!(rpc_sections.sections, *manifest_sections);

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

#[tokio::test]
async fn mcp_bridge_list_commands_and_invoke_command_roundtrip() {
    let server = MockServer::start().await;
    mount_prompt_mcp_server(&server).await;

    let config = PluginConfig {
        name: "ox-plugin-mcp".to_owned(),
        command: vec![
            env!("CARGO_BIN_EXE_ox-plugin-mcp").to_owned(),
            "--http".to_owned(),
            format!("remote={}", server.uri()),
        ],
        enabled: None,
        timeout_ms: Some(10_000),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, None, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn ox-plugin-mcp");

    let commands = client.list_commands().await.expect("list commands");
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].name, "mcp");
    assert_eq!(commands[1].name, "remote:review");
    assert_eq!(commands[1].arguments.len(), 2);

    let ctx = PluginCommandContext::default();
    let reconnect_out = client
        .invoke_command("mcp", "reconnect remote", &ctx, Some(true))
        .await
        .expect("invoke /mcp reconnect remote");
    assert!(reconnect_out.content.contains("`remote`: ready"));
    assert_eq!(reconnect_out.mode, PluginCommandOutputMode::Markdown);
    let missing_err = client
        .invoke_command("remote:review", "", &ctx, Some(true))
        .await
        .expect_err("missing required arg should fail");
    assert!(missing_err.to_string().contains("pr"));

    let required_only = client
        .invoke_command("remote:review", "42", &ctx, Some(true))
        .await
        .expect("invoke with required positional arg");
    assert_eq!(required_only.content, "Review PR #42");
    assert_eq!(required_only.mode, PluginCommandOutputMode::Prompt);

    let with_optional = client
        .invoke_command(
            "remote:review",
            r#"pr=42 focus="error paths""#,
            &ctx,
            Some(true),
        )
        .await
        .expect("invoke with required and optional args");
    assert_eq!(
        with_optional.content,
        "Review PR #42 focusing on error paths"
    );
    assert_eq!(with_optional.mode, PluginCommandOutputMode::Prompt);

    client.shutdown().await.expect("shutdown ox-plugin-mcp");
}

async fn mount_prompt_mcp_server(server: &MockServer) {
    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse MCP JSON body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);

            match rpc_method {
                "initialize" => ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "mcp-prompts-session")
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "prompts": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    })),

                "notifications/initialized" => ResponseTemplate::new(202),

                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [] }
                })),

                "prompts/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "prompts": [{
                            "name": "review",
                            "description": "Review a pull request",
                            "arguments": [
                                { "name": "pr", "description": "PR number", "required": true },
                                { "name": "focus", "description": "Focus area", "required": false }
                            ]
                        }]
                    }
                })),

                "prompts/get" => {
                    let args = &body["params"]["arguments"];
                    let pr = args["pr"].as_str().unwrap_or("?");
                    let text = match args.get("focus").and_then(Value::as_str) {
                        Some(focus) => format!("Review PR #{pr} focusing on {focus}"),
                        None => format!("Review PR #{pr}"),
                    };
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "description": "Review a pull request",
                            "messages": [{
                                "role": "user",
                                "content": { "type": "text", "text": text }
                            }]
                        }
                    }))
                }

                _ => ResponseTemplate::new(400),
            }
        })
        .mount(server)
        .await;
}
