//! Offline end-to-end integration tests for `ox acp` over child process stdio.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use indoc::{formatdoc, indoc};
use ox_core::test_support::{TEST_MODEL_ALT, TEST_PROVIDER};
use ox_sys::process::GracefulStdioChild;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request};

use crate::common::{
    anthropic_text_sse, anthropic_tool_call_sse_with_tokens as anthropic_tool_call_sse,
    build_sibling_plugin, ensure_tools_plugin_built, isolate_xdg_env, ox_bin, sse_response,
    write_mock_config,
};

#[tokio::test]
async fn acp_initialize_new_prompt_shutdown() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("hello from acp")))
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, tmp.path(), tmp.path(), false);

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, tmp.path(), None).await;

    send_acp_prompt(&mut stdin, 3, &session_id, "say hello").await;

    let mut saw_update = false;
    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            saw_update = true;
            continue;
        }
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };
    assert!(
        saw_update,
        "expected at least one session/update notification"
    );
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    shutdown_acp_session(child, stdin, &mut lines).await;
}

#[tokio::test]
async fn acp_standalone_resolves_session_cwd_workspace_config() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let startup_dir = tmp.path().join("startup-ws");
    let session_dir = tmp.path().join("session-ws");
    std::fs::create_dir_all(startup_dir.join(".ox/profiles")).expect("create startup profiles");
    std::fs::create_dir_all(session_dir.join(".ox/profiles")).expect("create session profiles");
    std::fs::write(
        startup_dir.join(".ox/profiles/reviewer.toml"),
        "model = \"test\"\n",
    )
    .expect("write startup workspace profile");
    std::fs::write(
        session_dir.join(".ox/profiles/reviewer.toml"),
        "model = \"alt\"\n",
    )
    .expect("write session workspace profile");

    let extra_toml = formatdoc! {r#"
        [models.alt]
        provider = "{TEST_PROVIDER}"
        model = "{TEST_MODEL_ALT}"
    "#};
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), &extra_toml);

    let captured_model = Arc::new(std::sync::Mutex::new(None::<String>));
    let captured_model_clone = Arc::clone(&captured_model);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse request body");
            *captured_model_clone.lock().expect("lock model") =
                body.get("model").and_then(Value::as_str).map(str::to_owned);
            sse_response(anthropic_text_sse("ok"))
        })
        .mount(&server)
        .await;

    let extra_args = [OsString::from("--profile"), OsString::from("reviewer")];
    let mut child = spawn_acp_child_with_args(&config, &startup_dir, tmp.path(), true, &extra_args);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, &session_dir, None).await;
    send_acp_prompt(&mut stdin, 3, &session_id, "check workspace").await;
    loop {
        let msg = read_json(&mut lines).await;
        if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    shutdown_acp_session(child, stdin, &mut lines).await;

    assert_eq!(
        captured_model.lock().expect("lock model").as_deref(),
        Some(TEST_MODEL_ALT),
        "session/new with distinct cwd must resolve session_dir's workspace profile"
    );
}

#[tokio::test]
async fn acp_persists_session_across_reconnect_and_supports_session_load() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("custom-sessions.db");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            let turn = calls_clone.fetch_add(1, Ordering::SeqCst);
            let reply = if turn == 0 {
                "first persisted reply"
            } else {
                "second persisted reply"
            };
            sse_response(anthropic_text_sse(reply))
        })
        .mount(&server)
        .await;

    let extra_args = [
        OsString::from("--session-db"),
        db_path.as_os_str().to_os_string(),
    ];

    // Process 1: create session and run a prompt turn.
    let mut child1 = spawn_acp_child_with_args(&config, tmp.path(), tmp.path(), false, &extra_args);
    let mut stdin1 = child1.stdin.take().expect("child1 stdin");
    let mut lines1 = BufReader::new(child1.stdout.take().expect("child1 stdout")).lines();
    let session_id = init_acp_session(&mut stdin1, &mut lines1, tmp.path(), None).await;
    send_acp_prompt(&mut stdin1, 3, &session_id, "first prompt").await;
    loop {
        let msg = read_json(&mut lines1).await;
        if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    shutdown_acp_session(child1, stdin1, &mut lines1).await;
    assert!(db_path.exists(), "custom --session-db file should exist");

    // Process 2: reconnect to the same database and call session/load.
    let mut child2 = spawn_acp_child_with_args(&config, tmp.path(), tmp.path(), false, &extra_args);
    let mut stdin2 = child2.stdin.take().expect("child2 stdin");
    let mut lines2 = BufReader::new(child2.stdout.take().expect("child2 stdout")).lines();
    send_json(
        &mut stdin2,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 },
        }),
    )
    .await;
    let init2 = read_json(&mut lines2).await;
    assert_eq!(init2["result"]["agentCapabilities"]["loadSession"], true);

    send_json(
        &mut stdin2,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/load",
            "params": { "sessionId": session_id, "cwd": tmp.path() },
        }),
    )
    .await;
    let mut replayed_types = Vec::new();
    loop {
        let msg = read_json(&mut lines2).await;
        if msg.get("id") == Some(&json!(2)) {
            assert_eq!(msg["result"]["modes"]["currentModeId"], "manual");
            assert!(msg["result"]["configOptions"].is_array());
            break;
        }
        if let Some(kind) = msg["params"]["update"]["sessionUpdate"].as_str() {
            replayed_types.push(kind.to_owned());
        }
    }
    assert_eq!(
        replayed_types,
        vec!["user_message_chunk", "agent_message_chunk"]
    );

    send_acp_prompt(&mut stdin2, 3, &session_id, "second prompt").await;
    loop {
        let msg = read_json(&mut lines2).await;
        if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    shutdown_acp_session(child2, stdin2, &mut lines2).await;
}

#[tokio::test]
async fn acp_no_session_disables_load_session() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    let extra_args = [OsString::from("--no-session")];
    let mut child = spawn_acp_child_with_args(&config, tmp.path(), tmp.path(), false, &extra_args);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": 1 },
        }),
    )
    .await;
    let init = read_json(&mut lines).await;
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], false);

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/load",
            "params": { "sessionId": "missing", "cwd": tmp.path() },
        }),
    )
    .await;
    let err = read_json(&mut lines).await;
    assert_eq!(err["id"], 2);
    assert_eq!(err["error"]["code"], -32601);

    shutdown_acp_session(child, stdin, &mut lines).await;
}

#[tokio::test]
async fn acp_cancel_in_flight_prompt_via_session_cancel_and_lsp_cancel_request() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    let request_started = Arc::new(Notify::new());
    let request_started_clone = Arc::clone(&request_started);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            request_started_clone.notify_one();
            sse_response(anthropic_text_sse("too late")).set_delay(Duration::from_secs(5))
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, tmp.path(), tmp.path(), false);

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, tmp.path(), None).await;

    for (prompt_id, cancel_msg) in [
        (
            3,
            json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": session_id }
            }),
        ),
        (
            4,
            json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": { "id": 4 }
            }),
        ),
    ] {
        send_acp_prompt(&mut stdin, prompt_id, &session_id, "slow prompt").await;

        tokio::time::timeout(Duration::from_secs(5), request_started.notified())
            .await
            .expect("timed out waiting for in-flight request");

        send_json(&mut stdin, &cancel_msg).await;

        let prompt_resp = loop {
            let msg = read_json(&mut lines).await;
            if msg.get("id") == Some(&json!(prompt_id)) {
                break msg;
            }
        };
        assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");
    }

    shutdown_acp_session(child, stdin, &mut lines).await;
}

#[tokio::test]
async fn acp_tools_plugin_end_to_end_and_clean_background_shutdown() {
    ensure_tools_plugin_built();
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            sse_response(tools_sequence_sse(
                turn_clone.fetch_add(1, Ordering::SeqCst),
            ))
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, &workdir, tmp.path(), true);
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, &workdir, None).await;

    send_acp_prompt(&mut stdin, 3, &session_id, "exercise tools").await;

    let mut permission_count = 0usize;
    let mut completed_tools = Vec::new();
    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            permission_count += 1;
            send_permission_reply(&mut stdin, &msg["id"], "allow_once").await;
            continue;
        }
        if let Some(update) = msg.pointer("/params/update")
            && update["sessionUpdate"] == "tool_call_update"
        {
            assert_eq!(
                update["status"], "completed",
                "unexpected tool failure: {update:?}"
            );
            completed_tools.push(
                update["toolCallId"]
                    .as_str()
                    .expect("toolCallId")
                    .to_owned(),
            );
            continue;
        }
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };

    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(permission_count, 7);
    assert_eq!(
        completed_tools,
        vec![
            "call_write",
            "call_read",
            "call_edit",
            "call_glob",
            "call_grep",
            "call_bash_fg",
            "call_bash_bg",
        ]
    );
    assert_eq!(
        std::fs::read_to_string(workdir.join("demo.txt")).expect("read demo.txt"),
        "alpha\ngamma\n"
    );

    shutdown_acp_session(child, stdin, &mut lines).await;
}

#[tokio::test]
async fn acp_permission_rejection_blocks_tool_execution() {
    ensure_tools_plugin_built();
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), "");

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            let body = if turn_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                anthropic_tool_call_sse(
                    "call_blocked",
                    "write",
                    &json!({ "path": "forbidden.txt", "content": "nope" }),
                    20,
                )
            } else {
                anthropic_text_sse("understood")
            };
            sse_response(body)
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, &workdir, tmp.path(), true);
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, &workdir, None).await;

    send_acp_prompt(&mut stdin, 3, &session_id, "write file").await;

    let mut saw_failed_update = false;
    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            send_permission_reply(&mut stdin, &msg["id"], "reject_once").await;
            continue;
        }
        if let Some(update) = msg.pointer("/params/update")
            && update["sessionUpdate"] == "tool_call_update"
        {
            assert_eq!(update["status"], "failed");
            assert!(
                update["rawOutput"]
                    .as_str()
                    .expect("rawOutput")
                    .contains("Permission denied")
            );
            saw_failed_update = true;
            continue;
        }
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };

    assert!(saw_failed_update);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert!(!workdir.join("forbidden.txt").exists());

    shutdown_acp_session(child, stdin, &mut lines).await;
}

#[tokio::test]
async fn acp_compaction_streams_structured_updates() {
    ensure_tools_plugin_built();
    ensure_compaction_plugin_built();
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");
    std::fs::write(workdir.join("note.txt"), "hello\n").expect("write note");
    write_compaction_model_catalog(tmp.path());

    let extra_toml = formatdoc! {"
        [compaction]
        enabled = true
        auto_compact_pct = 80
        reserve_tokens = 100
        keep_recent_tokens = 0
    "};
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), &extra_toml);

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &Request| {
            let body = match turn_clone.fetch_add(1, Ordering::SeqCst) {
                0 => anthropic_text_sse("prior history"),
                1 => anthropic_tool_call_sse(
                    "call_read",
                    "read",
                    &json!({ "path": "note.txt" }),
                    900,
                ),
                2 => anthropic_text_sse("## Goal\nCompacted history"),
                _ => anthropic_text_sse("done after compact"),
            };
            sse_response(body)
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, &workdir, tmp.path(), true);
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(
        &mut stdin,
        &mut lines,
        &workdir,
        Some(json!({ "session": { "compaction": true, "notices": true } })),
    )
    .await;

    send_acp_prompt(&mut stdin, 3, &session_id, "turn 1").await;
    while read_json(&mut lines).await.get("id") != Some(&json!(3)) {}

    send_acp_prompt(&mut stdin, 4, &session_id, "turn 2").await;
    let mut compaction_statuses = Vec::new();
    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            send_permission_reply(&mut stdin, &msg["id"], "allow_once").await;
            continue;
        }
        if let Some(update) = msg.pointer("/params/update")
            && update["sessionUpdate"] == "compaction_update"
        {
            compaction_statuses.push(update["status"].as_str().expect("status").to_owned());
            continue;
        }
        if msg.get("id") == Some(&json!(4)) {
            break msg;
        }
    };

    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(compaction_statuses, vec!["in_progress", "completed"]);

    shutdown_acp_session(child, stdin, &mut lines).await;
}

fn write_compaction_model_catalog(sandbox_root: &Path) {
    let xdg_ox = sandbox_root.join("xdg_config").join("ox");
    std::fs::create_dir_all(&xdg_ox).expect("create xdg ox dir");
    std::fs::write(
        xdg_ox.join("models.toml"),
        formatdoc! {r#"
            [[models]]
            id = "{model}"
            provider_wire = "anthropic"
            context_window = 1000
            max_output_tokens = 256
        "#, model = ox_core::test_support::TEST_MODEL},
    )
    .expect("write models.toml");
}

#[tokio::test]
async fn acp_dynamic_prompt_sections_and_session_lifecycle_hooks() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let default_dir = tmp.path().join("default");
    let session_dir = tmp.path().join("session-cwd");
    std::fs::create_dir_all(&default_dir).expect("create default dir");
    std::fs::create_dir_all(&session_dir).expect("create session dir");
    let hook_log = tmp.path().join("session's hooks.log");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let plugin_script = fixtures.join("mock_plugin.sh");
    let hook_script = fixtures.join("log_hook.sh");

    let extra_toml = formatdoc! {r#"
        [[plugins]]
        name = "dyn-prompt"
        command = ["sh", "{plugin}", "dynamic_prompt"]

        [[hooks]]
        event = "SessionStart"
        command = ["sh", "{hook}", "{log}"]

        [[hooks]]
        event = "SessionEnd"
        command = ["sh", "{hook}", "{log}"]
    "#,
        plugin = plugin_script.display(),
        hook = hook_script.display(),
        log = hook_log.display(),
    };
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), &extra_toml);

    let captured_system = Arc::new(std::sync::Mutex::new(None::<String>));
    let captured_system_clone = Arc::clone(&captured_system);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("parse request body");
            let system = body.get("system").map(ToString::to_string);
            *captured_system_clone.lock().expect("lock system") = system;
            sse_response(anthropic_text_sse("observed"))
        })
        .mount(&server)
        .await;

    let mut child = spawn_acp_child(&config, &default_dir, tmp.path(), true);
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, &session_dir, None).await;

    send_acp_prompt(&mut stdin, 3, &session_id, "check hooks").await;

    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    shutdown_acp_session(child, stdin, &mut lines).await;

    let system = captured_system
        .lock()
        .expect("lock system")
        .clone()
        .expect("system prompt captured");
    assert!(
        system.contains("DYNAMIC_CWD="),
        "expected dynamic prompt/sections output in system prompt: {system}"
    );
    assert!(
        system.contains("session-cwd"),
        "expected session/new cwd in dynamic prompt section: {system}"
    );

    let log_text = std::fs::read_to_string(&hook_log).expect("read hook log");
    let entries: Vec<Value> = log_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("parse hook JSON"))
        .collect();
    assert!(
        entries
            .iter()
            .any(|e| e["event"] == "SessionStart" && e["session_id"] == session_id),
        "expected SessionStart with session_id={session_id}: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["event"] == "SessionEnd" && e["session_id"] == session_id),
        "expected SessionEnd with session_id={session_id}: {entries:?}"
    );
}

#[tokio::test]
async fn acp_standalone_computes_per_cwd_sandbox_for_session_new() {
    ensure_tools_plugin_built();
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let startup_dir = tmp.path().join("startup");
    let session_dir = tmp.path().join("other-session");
    let session_hooks_dir = session_dir.join(".git").join("hooks");
    std::fs::create_dir_all(&startup_dir).expect("create startup dir");
    std::fs::create_dir_all(&session_hooks_dir).expect("create session .git/hooks dir");
    let canonical_session_dir =
        std::fs::canonicalize(&session_dir).expect("canonicalize session dir");
    let target_file = canonical_session_dir.join("created.txt");
    let protected_hook_file = canonical_session_dir
        .join(".git")
        .join("hooks")
        .join("pre-commit");

    let extra_toml = indoc! {"
        [sandbox]
        enabled = true
        enforce_file_tools = true
    "};
    let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), extra_toml);

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_clone = Arc::clone(&turn);
    let target_str = target_file.display().to_string();
    let hook_str = protected_hook_file.display().to_string();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            move |_req: &Request| match turn_clone.fetch_add(1, Ordering::SeqCst) {
                0 => sse_response(anthropic_tool_call_sse(
                    "call_write_session",
                    "write",
                    &json!({ "path": target_str, "content": "in-session" }),
                    10,
                )),
                1 => sse_response(anthropic_tool_call_sse(
                    "call_write_protected",
                    "write",
                    &json!({ "path": hook_str, "content": "escape" }),
                    10,
                )),
                _ => sse_response(anthropic_text_sse("done")),
            },
        )
        .mount(&server)
        .await;

    let extra_args = [OsString::from("--mode"), OsString::from("yolo")];
    let mut child =
        spawn_acp_child_with_args(&config, &startup_dir, tmp.path(), false, &extra_args);
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();

    let session_id = init_acp_session(&mut stdin, &mut lines, &canonical_session_dir, None).await;
    send_acp_prompt(&mut stdin, 3, &session_id, "write files").await;

    let prompt_resp = loop {
        let msg = read_json(&mut lines).await;
        if msg.get("id") == Some(&json!(3)) {
            break msg;
        }
    };
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    shutdown_acp_session(child, stdin, &mut lines).await;

    assert_eq!(
        std::fs::read_to_string(&target_file).expect("session cwd write must succeed"),
        "in-session"
    );
    assert!(
        !protected_hook_file.exists(),
        "writing to session_dir/.git/hooks must be blocked by per-cwd sandbox"
    );
}

fn tools_sequence_sse(turn: usize) -> String {
    match turn {
        0 => anthropic_tool_call_sse(
            "call_write",
            "write",
            &json!({ "path": "demo.txt", "content": "alpha\nbeta\n" }),
            20,
        ),
        1 => anthropic_tool_call_sse("call_read", "read", &json!({ "path": "demo.txt" }), 20),
        2 => anthropic_tool_call_sse(
            "call_edit",
            "edit",
            &json!({
                "path": "demo.txt",
                "edits": [{ "old_text": "beta", "new_text": "gamma" }],
            }),
            20,
        ),
        3 => anthropic_tool_call_sse("call_glob", "glob", &json!({ "pattern": "*.txt" }), 20),
        4 => anthropic_tool_call_sse("call_grep", "grep", &json!({ "pattern": "gamma" }), 20),
        5 => anthropic_tool_call_sse(
            "call_bash_fg",
            "bash",
            &json!({ "command": "printf fg-ok" }),
            20,
        ),
        6 => anthropic_tool_call_sse(
            "call_bash_bg",
            "bash",
            &json!({ "command": "sleep 30", "run_in_background": true }),
            20,
        ),
        _ => anthropic_text_sse("all tools completed"),
    }
}

async fn send_acp_prompt(
    stdin: &mut tokio::process::ChildStdin,
    id: u64,
    session_id: &str,
    text: &str,
) {
    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }]
            }
        }),
    )
    .await;
}

async fn send_permission_reply(
    stdin: &mut tokio::process::ChildStdin,
    id: &Value,
    option_id: &str,
) {
    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": { "outcome": "selected", "optionId": option_id }
            }
        }),
    )
    .await;
}

async fn send_json(stdin: &mut tokio::process::ChildStdin, msg: &Value) {
    let mut line = serde_json::to_string(msg).expect("serialize rpc message");
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.expect("write stdin");
    stdin.flush().await.expect("flush stdin");
}

async fn read_json(lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("timed out reading ACP stdout")
        .expect("read stdout")
        .expect("unexpected EOF from ACP server");
    serde_json::from_str(&line).expect("parse ACP JSON line")
}

fn spawn_acp_child(
    config: &Path,
    cwd: &Path,
    sandbox_root: &Path,
    trust: bool,
) -> GracefulStdioChild {
    spawn_acp_child_with_args(config, cwd, sandbox_root, trust, &[])
}

fn spawn_acp_child_with_args(
    config: &Path,
    cwd: &Path,
    sandbox_root: &Path,
    trust: bool,
    extra_args: &[OsString],
) -> GracefulStdioChild {
    let mut cmd = Command::new(ox_bin());
    isolate_xdg_env(cmd.as_std_mut(), sandbox_root);
    cmd.arg("acp")
        .arg("--config")
        .arg(config)
        .arg("-C")
        .arg(cwd)
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if trust {
        cmd.arg("--trust");
    }
    GracefulStdioChild::spawn(&mut cmd).expect("spawn ox acp")
}

async fn init_acp_session(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    cwd: &Path,
    client_capabilities: Option<Value>,
) -> String {
    let mut init_params = json!({ "protocolVersion": 1 });
    if let Some(caps) = client_capabilities {
        init_params["clientCapabilities"] = caps;
    }
    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": init_params,
        }),
    )
    .await;
    let init_resp = read_json(lines).await;
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "ox");
    assert_eq!(
        init_resp["result"]["agentCapabilities"]["loadSession"],
        true
    );
    assert_eq!(init_resp["result"]["authMethods"], json!([]));

    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": cwd }
        }),
    )
    .await;
    let new_resp = read_json(lines).await;
    assert_eq!(new_resp["id"], 2);
    new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned()
}

async fn shutdown_acp_session(
    mut child: GracefulStdioChild,
    mut stdin: tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "shutdown",
            "params": {}
        }),
    )
    .await;
    let shutdown_resp = read_json(lines).await;
    assert_eq!(shutdown_resp["id"], 99);
    drop(stdin);

    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("timed out waiting for ox acp exit")
        .expect("wait ox acp");
    assert!(status.success(), "ox acp exited with {status}");
}

fn ensure_compaction_plugin_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| build_sibling_plugin("ox-plugin-compaction"));
}
