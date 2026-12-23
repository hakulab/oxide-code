//! Offline stdio integration tests for ACP client capability proxying (`fs/*`, `terminal/*`),
//! `elicitation/create` (`ask_user`), and session-scoped `mcpServers`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_acp::{AcpMcpServer, AcpServerConfig, AcpSession, AcpSessionRequest};
use ox_core::agent::{ASK_USER_TOOL_NAME, AskUserTool, SessionMode};
use ox_core::client::Wire;
use ox_core::config::AttachmentsConfig;
use ox_core::test_support::{AgentTestBuilder, ScriptedWire, text_turn, tool_call_turn};
use ox_core::tools::ToolRegistry;
use ox_jsonrpc::INVALID_PARAMS;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{StubBashTool, StubReadTool, TestHarness};

fn build_session_from_request<W: Wire + 'static>(
    req: AcpSessionRequest,
    wire: Arc<W>,
    default_cwd: PathBuf,
) -> AcpSession {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(StubReadTool));
    registry.register(Arc::new(StubBashTool));
    for tool in req.tool_overrides {
        registry.register(tool);
    }
    if let Some(handler) = req.elicitation_handler
        && handler.supports_form()
    {
        registry.register(Arc::new(AskUserTool::new(handler)));
    }
    let agent = AgentTestBuilder::new(req.cwd.unwrap_or(default_cwd))
        .wire(wire)
        .tools(registry)
        .session_mode(SessionMode::Yolo)
        .build()
        .with_permission_handler(req.permission_handler);
    AcpSession::new(agent)
}

#[tokio::test]
async fn initialize_advertises_mcp_capabilities_and_parses_client_capabilities() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
    let seen_overrides = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_elicit = Arc::new(AtomicBool::new(false));

    let seen_overrides_clone = Arc::clone(&seen_overrides);
    let seen_elicit_clone = Arc::clone(&seen_elicit);
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        *seen_overrides_clone.lock().expect("lock") =
            req.tool_overrides.iter().map(|t| t.spec().name).collect();
        seen_elicit_clone.store(
            req.elicitation_handler
                .as_ref()
                .is_some_and(|h| h.supports_form() && h.supports_url()),
            Ordering::SeqCst,
        );
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire),
            cwd.clone(),
        ))
    });

    harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": true,
                    "elicitation": { "form": {}, "url": {} }
                }
            })),
        )
        .await?;
    let init = harness.read().await?;
    assert_eq!(
        init["result"]["agentCapabilities"]["mcpCapabilities"],
        json!({ "http": true, "sse": false })
    );

    let _session_id = harness.new_session(2).await?;
    let mut names = seen_overrides.lock().expect("lock").clone();
    names.sort();
    assert_eq!(
        names,
        vec!["bash", "bash_output", "bash_stop", "edit", "read", "write"]
    );
    assert!(seen_elicit.load(Ordering::SeqCst));

    harness.shutdown(3).await
}

#[tokio::test]
async fn fs_proxying_routes_read_write_edit_and_emits_diff_updates() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "note.txt" })),
        tool_call_turn(
            "c2",
            "edit",
            json!({
                "path": "note.txt",
                "edits": [{ "old_text": "hello", "new_text": "oxide" }]
            }),
        ),
        tool_call_turn(
            "c3",
            "write",
            json!({ "path": "created.txt", "content": "brand new\n" }),
        ),
        text_turn("all fs calls complete"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire),
            cwd.clone(),
        ))
    });

    harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true }
                }
            })),
        )
        .await?;
    let _init = harness.read().await?;
    let session_id = harness.new_session(2).await?;

    let files = Arc::new(Mutex::new(BTreeMap::from([(
        dir.path().join("note.txt").display().to_string(),
        "hello\nworld\n".to_owned(),
    )])));

    harness
        .send_prompt(
            3,
            &session_id,
            json!([{ "type": "text", "text": "edit files" }]),
        )
        .await?;

    let (saw_read_rpc, saw_write_rpc, diff_updates) =
        drive_fs_prompt(&mut harness, 3, &files).await?;

    assert!(saw_read_rpc);
    assert_eq!(saw_write_rpc, 2);
    assert_eq!(diff_updates.len(), 2);
    assert_eq!(diff_updates[0]["oldText"], "hello\nworld\n");
    assert_eq!(diff_updates[0]["newText"], "oxide\nworld\n");
    assert_eq!(diff_updates[1]["oldText"], Value::Null);
    assert_eq!(diff_updates[1]["newText"], "brand new\n");

    {
        let stored = files.lock().expect("lock");
        assert_eq!(
            stored
                .get(&dir.path().join("note.txt").display().to_string())
                .map(String::as_str),
            Some("oxide\nworld\n")
        );
        assert_eq!(
            stored
                .get(&dir.path().join("created.txt").display().to_string())
                .map(String::as_str),
            Some("brand new\n")
        );
    }

    harness.shutdown(4).await
}

async fn drive_fs_prompt(
    harness: &mut TestHarness,
    prompt_id: u64,
    files: &Mutex<BTreeMap<String, String>>,
) -> Result<(bool, usize, Vec<Value>)> {
    let mut diff_updates = Vec::new();
    let mut saw_read_rpc = false;
    let mut saw_write_rpc = 0usize;

    loop {
        let msg = harness.read().await?;
        if msg["id"] == json!(prompt_id) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        match msg["method"].as_str() {
            Some("fs/read_text_file") => {
                saw_read_rpc = true;
                let path = msg["params"]["path"].as_str().expect("path");
                let content = files.lock().expect("lock").get(path).cloned();
                let reply = match content {
                    Some(text) => json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "content": text }
                    }),
                    None => json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "error": { "code": -32602, "message": "not found" }
                    }),
                };
                harness.send(&reply).await?;
            }
            Some("fs/write_text_file") => {
                saw_write_rpc += 1;
                let path = msg["params"]["path"].as_str().expect("path").to_owned();
                let content = msg["params"]["content"]
                    .as_str()
                    .expect("content")
                    .to_owned();
                files.lock().expect("lock").insert(path, content);
                harness
                    .send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }))
                    .await?;
            }
            Some("session/update") => {
                if msg["params"]["update"]["sessionUpdate"] == "tool_call_update"
                    && msg["params"]["update"]["status"] == "completed"
                    && let Some(content) = msg["params"]["update"]["content"].as_array()
                {
                    for item in content {
                        if item["type"] == "diff" {
                            diff_updates.push(item.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok((saw_read_rpc, saw_write_rpc, diff_updates))
}

#[tokio::test]
async fn partial_capabilities_and_proxy_disabled_fallback_behave_cleanly() -> Result<()> {
    let dir = TempDir::new()?;

    // 1. Partial capabilities: only fs.readTextFile -> only `read` is overridden (no write/edit).
    let wire_partial = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
    let seen_partial = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_partial_clone = Arc::clone(&seen_partial);
    let cwd = dir.path().to_path_buf();
    let mut partial_harness = TestHarness::spawn_with_factory(move |req| {
        *seen_partial_clone.lock().expect("lock") =
            req.tool_overrides.iter().map(|t| t.spec().name).collect();
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire_partial),
            cwd.clone(),
        ))
    });
    partial_harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": false },
                    "terminal": false
                }
            })),
        )
        .await?;
    _ = partial_harness.read().await?;
    _ = partial_harness.new_session(2).await?;
    assert_eq!(*seen_partial.lock().expect("lock"), vec!["read"]);
    partial_harness.shutdown(3).await?;

    // 2. proxy_client_capabilities = false -> no fs/terminal overrides even when client advertises
    //    all of them, while elicitation still remains enabled.
    let wire_disabled = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "a.txt" })),
        text_turn("used local"),
    ]));
    let seen_disabled_overrides = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_disabled_elicit = Arc::new(AtomicBool::new(false));
    let seen_disabled_overrides_clone = Arc::clone(&seen_disabled_overrides);
    let seen_disabled_elicit_clone = Arc::clone(&seen_disabled_elicit);
    let cwd = dir.path().to_path_buf();
    let config = AcpServerConfig::new(AttachmentsConfig::default().max_bytes)
        .with_proxy_client_capabilities(false);
    let mut disabled_harness = TestHarness::spawn_with_config(config, move |req| {
        *seen_disabled_overrides_clone.lock().expect("lock") =
            req.tool_overrides.iter().map(|t| t.spec().name).collect();
        seen_disabled_elicit_clone.store(req.elicitation_handler.is_some(), Ordering::SeqCst);
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire_disabled),
            cwd.clone(),
        ))
    });
    disabled_harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": true,
                    "elicitation": { "form": {} }
                }
            })),
        )
        .await?;
    _ = disabled_harness.read().await?;
    let session_id = disabled_harness.new_session(2).await?;
    assert!(seen_disabled_overrides.lock().expect("lock").is_empty());
    assert!(seen_disabled_elicit.load(Ordering::SeqCst));

    // Verify local StubReadTool runs without sending any fs/read_text_file RPC to the client.
    disabled_harness
        .send_prompt(3, &session_id, json!([{ "type": "text", "text": "read" }]))
        .await?;
    loop {
        let msg = disabled_harness.read().await?;
        assert_ne!(msg["method"], "fs/read_text_file");
        if msg["id"] == json!(3) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    disabled_harness.shutdown(4).await
}

#[tokio::test]
async fn terminal_proxying_supports_foreground_background_and_session_close_teardown() -> Result<()>
{
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("t1", "bash", json!({ "command": "echo hello" })),
        tool_call_turn(
            "t2",
            "bash",
            json!({ "command": "sleep 60", "run_in_background": true }),
        ),
        text_turn("started background task"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire),
            cwd.clone(),
        ))
    });

    harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({ "clientCapabilities": { "terminal": true } })),
        )
        .await?;
    _ = harness.read().await?;
    let session_id = harness.new_session(2).await?;

    harness
        .send_prompt(
            3,
            &session_id,
            json!([{ "type": "text", "text": "run commands" }]),
        )
        .await?;

    let mut killed = Vec::<String>::new();
    let mut released = Vec::<String>::new();
    drive_terminal_prompt(&mut harness, 3, &mut released).await?;
    assert_eq!(released, vec!["term-1"]);

    // Closing the session must kill and release the lingering background terminal (`term-2`).
    harness
        .send_rpc(4, "session/close", Some(json!({ "sessionId": session_id })))
        .await?;
    drain_terminal_close(&mut harness, 4, &mut killed, &mut released).await?;

    assert_eq!(killed, vec!["term-2"]);
    assert_eq!(released, vec!["term-1", "term-2"]);
    harness.shutdown(5).await
}

async fn drive_terminal_prompt(
    harness: &mut TestHarness,
    prompt_id: u64,
    released: &mut Vec<String>,
) -> Result<()> {
    let mut next_term = 0u32;
    loop {
        let msg = harness.read().await?;
        if msg["id"] == json!(prompt_id) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            return Ok(());
        }
        match msg["method"].as_str() {
            Some("terminal/create") => {
                next_term += 1;
                let tid = format!("term-{next_term}");
                harness
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "terminalId": tid }
                    }))
                    .await?;
            }
            Some("terminal/wait_for_exit") => {
                harness
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": { "exitCode": 0 }
                    }))
                    .await?;
            }
            Some("terminal/output") => {
                harness
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "output": "hello\n",
                            "truncated": false,
                            "exitStatus": { "exitCode": 0 }
                        }
                    }))
                    .await?;
            }
            Some("terminal/release") => {
                released.push(
                    msg["params"]["terminalId"]
                        .as_str()
                        .expect("terminalId")
                        .to_owned(),
                );
                harness
                    .send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }))
                    .await?;
            }
            _ => {}
        }
    }
}

async fn drain_terminal_close(
    harness: &mut TestHarness,
    close_id: u64,
    killed: &mut Vec<String>,
    released: &mut Vec<String>,
) -> Result<()> {
    loop {
        let msg = harness.read().await?;
        if msg["id"] == json!(close_id) {
            break;
        }
        match msg["method"].as_str() {
            Some("terminal/kill") => {
                killed.push(
                    msg["params"]["terminalId"]
                        .as_str()
                        .expect("terminalId")
                        .to_owned(),
                );
                harness
                    .send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }))
                    .await?;
            }
            Some("terminal/release") => {
                released.push(
                    msg["params"]["terminalId"]
                        .as_str()
                        .expect("terminalId")
                        .to_owned(),
                );
                harness
                    .send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }))
                    .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test]
async fn elicitation_create_bridges_ask_user_tool_roundtrip() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "e1",
            ASK_USER_TOOL_NAME,
            json!({
                "message": "Choose environment",
                "schema": {
                    "type": "object",
                    "properties": { "env": { "type": "string" } },
                    "required": ["env"]
                }
            }),
        ),
        text_turn("deploying to prod"),
    ]));
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        Ok(build_session_from_request(
            req,
            Arc::clone(&wire),
            cwd.clone(),
        ))
    });

    harness
        .send_rpc(
            1,
            "initialize",
            Some(json!({ "clientCapabilities": { "elicitation": { "form": {} } } })),
        )
        .await?;
    _ = harness.read().await?;
    let session_id = harness.new_session(2).await?;

    harness
        .send_prompt(
            3,
            &session_id,
            json!([{ "type": "text", "text": "deploy" }]),
        )
        .await?;

    let mut saw_elicit = false;
    loop {
        let msg = harness.read().await?;
        if msg["id"] == json!(3) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        if msg["method"] == "elicitation/create" {
            saw_elicit = true;
            assert_eq!(msg["params"]["sessionId"], session_id);
            assert_eq!(msg["params"]["mode"], "form");
            assert_eq!(msg["params"]["message"], "Choose environment");
            harness
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {
                        "action": "accept",
                        "content": { "env": "prod" }
                    }
                }))
                .await?;
        }
    }

    assert!(saw_elicit);
    harness.shutdown(4).await
}

#[tokio::test]
async fn mcp_servers_validation_and_session_teardown_hook() -> Result<()> {
    let dir = TempDir::new()?;
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
    let captured_servers = Arc::new(Mutex::new(Vec::<AcpMcpServer>::new()));
    let shutdown_fired = Arc::new(AtomicBool::new(false));

    let captured_clone = Arc::clone(&captured_servers);
    let shutdown_clone = Arc::clone(&shutdown_fired);
    let cwd = dir.path().to_path_buf();
    let mut harness = TestHarness::spawn_with_factory(move |req| {
        *captured_clone.lock().expect("lock") = req.mcp_servers.clone();
        let flag = Arc::clone(&shutdown_clone);
        let session = build_session_from_request(req, Arc::clone(&wire), cwd.clone())
            .with_on_shutdown(move || async move {
                flag.store(true, Ordering::SeqCst);
            });
        Ok(session)
    });

    harness.send_rpc(1, "initialize", None).await?;
    _ = harness.read().await?;

    // Reject sse, unknown type, invalid name, duplicate names with -32602.
    let invalid_cases = [
        json!([{ "name": "s1", "type": "sse", "url": "https://example.com/sse" }]),
        json!([{ "name": "s1", "type": "websocket", "url": "wss://example.com" }]),
        json!([{ "name": "bad__name", "command": "echo" }]),
        json!([{ "name": "dup", "command": "echo" }, { "name": "dup", "type": "http", "url": "https://example.com" }]),
        json!([{ "name": "empty_cmd", "command": "   " }]),
        json!([{ "name": "bad_url", "type": "http", "url": "ftp://example.com" }]),
    ];
    for (idx, servers) in invalid_cases.into_iter().enumerate() {
        let req_id = 10 + idx as u64;
        harness
            .send_rpc(
                req_id,
                "session/new",
                Some(json!({ "mcpServers": servers })),
            )
            .await?;
        let resp = harness.read().await?;
        assert_eq!(resp["id"], req_id);
        assert_eq!(
            resp["error"]["code"], INVALID_PARAMS,
            "expected -32602 for invalid mcpServers case {idx}: {resp}"
        );
    }

    // Valid stdio + http servers pass through to the factory and teardown fires on session/close.
    harness
        .send_rpc(
            20,
            "session/new",
            Some(json!({
                "mcpServers": [
                    {
                        "name": "local",
                        "command": "/usr/bin/env",
                        "args": ["true"],
                        "env": [{ "name": "API_TOKEN", "value": "super-secret" }]
                    },
                    {
                        "name": "remote",
                        "type": "http",
                        "url": "https://mcp.example.com/rpc",
                        "headers": [{ "name": "Authorization", "value": "Bearer secret" }]
                    }
                ]
            })),
        )
        .await?;
    let created = harness.read().await?;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    let _avail_cmds = harness.read().await?;

    let servers = captured_servers.lock().expect("lock").clone();
    assert_eq!(servers.len(), 2);
    let debug_text = format!("{servers:?}");
    assert!(!debug_text.contains("super-secret"));
    assert!(!debug_text.contains("Bearer secret"));
    assert!(debug_text.contains("[REDACTED]"));

    assert!(!shutdown_fired.load(Ordering::SeqCst));
    harness
        .send_rpc(
            21,
            "session/close",
            Some(json!({ "sessionId": session_id })),
        )
        .await?;
    let closed = harness.read().await?;
    assert_eq!(closed["id"], 21);
    assert!(shutdown_fired.load(Ordering::SeqCst));

    harness.shutdown(22).await
}
