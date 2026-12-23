use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::*;
use super::{init_ok_response, test_http_config};
use crate::config::HttpServerConfig;

#[tokio::test]
async fn pagination_collects_multiple_pages_of_tools_and_prompts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let cursor = body["params"]["cursor"].as_str();

            match rpc_method {
                "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {}, "prompts": {} },
                        "serverInfo": { "name": "paged", "version": "1.0.0" }
                    }
                })),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => match cursor {
                    None => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{ "name": "t1", "description": "Tool 1", "inputSchema": { "type": "object" } }],
                            "nextCursor": "p2"
                        }
                    })),
                    Some("p2") => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{ "name": "t2", "description": "Tool 2", "inputSchema": { "type": "object" } }],
                            "nextCursor": "p3"
                        }
                    })),
                    Some("p3") => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{ "name": "t3", "description": "Tool 3", "inputSchema": { "type": "object" } }]
                        }
                    })),
                    _ => ResponseTemplate::new(400),
                },
                "prompts/list" => match cursor {
                    None => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "prompts": [{ "name": "p1", "description": "Prompt 1" }],
                            "nextCursor": "c2"
                        }
                    })),
                    Some("c2") => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "prompts": [{ "name": "p2", "description": "Prompt 2" }]
                        }
                    })),
                    _ => ResponseTemplate::new(400),
                },
                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&server)
        .await;

    let cfg = McpServerConfig::Http(HttpServerConfig {
        max_list_pages: Some(3),
        ..test_http_config(server.uri())
    });
    let client = McpClient::connect("paged", &cfg, None, &CancellationToken::new())
        .await
        .expect("connect paged server");

    let tools = client
        .list_tools(false, false, None)
        .await
        .expect("list tools");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["paged__t1", "paged__t2", "paged__t3"]);

    let prompts = client.list_prompts(None).await.expect("list prompts");
    let prompt_names: Vec<&str> = prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(prompt_names, vec!["paged:p1", "paged:p2"]);
    client.shutdown().await;
}

#[tokio::test]
async fn pagination_enforces_page_cap() {
    let cap_server = MockServer::start().await;
    let page_counter = Arc::new(AtomicUsize::new(0));
    let counter_hook = Arc::clone(&page_counter);
    Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => init_ok_response(&id),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => {
                    let page = counter_hook.fetch_add(1, Ordering::SeqCst) + 1;
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{ "name": format!("t{page}"), "inputSchema": { "type": "object" } }],
                            "nextCursor": format!("cursor-{page}")
                        }
                    }))
                }
                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&cap_server)
        .await;

    let cap_cfg = McpServerConfig::Http(HttpServerConfig {
        max_list_pages: Some(2),
        ..test_http_config(cap_server.uri())
    });
    let cap_client = McpClient::connect("cap", &cap_cfg, None, &CancellationToken::new())
        .await
        .expect("connect cap server");
    let cap_err = cap_client
        .list_tools(false, false, None)
        .await
        .expect_err("exceeding max_list_pages must fail");
    assert!(matches!(
        cap_err,
        McpError::PaginationLimitExceeded {
            ref server,
            method: "tools/list",
            max_pages: 2,
        } if server == "cap"
    ));
    assert_eq!(page_counter.load(Ordering::SeqCst), 2);
    cap_client.shutdown().await;
}

#[tokio::test]
async fn pagination_rejects_self_and_two_step_cursor_cycles() {
    let self_loop = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match rpc_method {
                "initialize" => init_ok_response(&id),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{ "name": "loop", "inputSchema": { "type": "object" } }],
                        "nextCursor": "same-cursor"
                    }
                })),
                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&self_loop)
        .await;

    let self_cfg = McpServerConfig::Http(test_http_config(self_loop.uri()));
    let self_client = McpClient::connect("self_loop", &self_cfg, None, &CancellationToken::new())
        .await
        .expect("connect self_loop");
    let self_err = self_client
        .list_tools(false, false, None)
        .await
        .expect_err("self-loop cursor must fail");
    assert!(matches!(
        self_err,
        McpError::PaginationCycle {
            ref server,
            method: "tools/list",
            ref cursor,
            page: 2,
        } if server == "self_loop" && cursor == "same-cursor"
    ));
    self_client.shutdown().await;

    let two_step = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            let rpc_method = body["method"].as_str().unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let cursor = body["params"]["cursor"].as_str();
            match rpc_method {
                "initialize" => init_ok_response(&id),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => {
                    let next = match cursor {
                        None | Some("c2") => "c1",
                        Some("c1") => "c2",
                        _ => "other",
                    };
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [],
                            "nextCursor": next
                        }
                    }))
                }
                _ => ResponseTemplate::new(400),
            }
        })
        .mount(&two_step)
        .await;

    let two_cfg = McpServerConfig::Http(test_http_config(two_step.uri()));
    let two_client = McpClient::connect("two_step", &two_cfg, None, &CancellationToken::new())
        .await
        .expect("connect two_step");
    let two_err = two_client
        .list_tools(false, false, None)
        .await
        .expect_err("2-step cursor cycle must fail");
    assert!(matches!(
        two_err,
        McpError::PaginationCycle {
            ref server,
            method: "tools/list",
            ref cursor,
            page: 3,
        } if server == "two_step" && cursor == "c1"
    ));
    two_client.shutdown().await;
}
