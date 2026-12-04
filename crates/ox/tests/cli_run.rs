//! Offline end-to-end integration tests for `ox run` and `ox sessions`.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use indoc::formatdoc;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request};

use crate::common::{anthropic_text_sse, ox_bin, sse_response, write_anthropic_config};

/// Valid 1x1 transparent PNG image bytes.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn anthropic_tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let partial_json = serde_json::to_string(&input.to_string()).expect("serialize tool input");
    formatdoc! {r#"
        event: message_start
        data: {{"type":"message_start","message":{{"usage":{{"input_tokens":10}}}}}}

        event: content_block_start
        data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{id}","name":"{name}","input":{{}}}}}}

        event: content_block_delta
        data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{partial_json}}}}}

        event: content_block_stop
        data: {{"type":"content_block_stop","index":0}}

        event: message_delta
        data: {{"type":"message_delta","delta":{{"stop_reason":"tool_use"}},"usage":{{"output_tokens":8}}}}

        event: message_stop
        data: {{"type":"message_stop"}}

    "#}
}

#[tokio::test]
async fn run_text_and_tool_roundtrip() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let turn = calls_clone.fetch_add(1, Ordering::SeqCst);
            if turn == 0 {
                let body = anthropic_tool_call_sse(
                    "call_write",
                    "write",
                    &serde_json::json!({
                        "path": "hello.txt",
                        "content": "hello from tool\n"
                    }),
                );
                sse_response(body)
            } else if turn == 1 {
                let body = anthropic_tool_call_sse(
                    "call_read",
                    "read",
                    &serde_json::json!({ "path": "hello.txt" }),
                );
                sse_response(body)
            } else {
                let req_json: Value = serde_json::from_slice(&req.body).expect("parse request");
                let req_text = req_json.to_string();
                assert!(
                    req_text.contains("hello from tool"),
                    "expected read tool output in turn 3 request: {req_text}"
                );
                sse_response(anthropic_text_sse("done reading hello.txt"))
            }
        })
        .mount(&server)
        .await;

    let output = Command::new(ox_bin())
        .args(["run", "-p", "write and read hello.txt", "--no-session"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .output()
        .expect("run ox");

    assert!(
        output.status.success(),
        "ox run failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("done reading hello.txt"), "stdout={stdout}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("hello.txt")).expect("read written file"),
        "hello from tool\n"
    );
}

#[tokio::test]
async fn run_with_attachments() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");

    let pdf_path = tmp.path().join("doc.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4\n%%EOF\n").expect("write doc.pdf");
    let png_path = tmp.path().join("pixel.png");
    std::fs::write(&png_path, TINY_PNG).expect("write pixel.png");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("saw attachments")))
        .mount(&server)
        .await;

    let output = Command::new(ox_bin())
        .args(["run", "-p", "inspect these files", "--no-session"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .arg("-a")
        .arg(&pdf_path)
        .arg("--attach")
        .arg(&png_path)
        .output()
        .expect("run ox with attachments");

    assert!(
        output.status.success(),
        "ox run failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let received = server.received_requests().await.expect("received requests");
    assert_eq!(received.len(), 1);
    let body: Value = serde_json::from_slice(&received[0].body).expect("parse request body");
    let content = body["messages"][0]["content"]
        .as_array()
        .expect("user content array");

    let has_pdf_attachment = content.iter().any(|block| {
        block["type"] == "document" && block["source"]["media_type"] == "application/pdf"
    });
    let has_image_attachment = content
        .iter()
        .any(|block| block["type"] == "image" && block["source"]["media_type"] == "image/png");
    assert!(has_pdf_attachment, "missing pdf attachment: {content:?}");
    assert!(
        has_image_attachment,
        "missing image attachment: {content:?}"
    );
}

fn list_session_ids(db_path: &std::path::Path) -> Vec<String> {
    let output = Command::new(ox_bin())
        .args(["sessions", "list"])
        .arg("--session-db")
        .arg(db_path)
        .output()
        .expect("list sessions");
    assert!(output.status.success(), "sessions list failed");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| !id.is_empty() && *id != "ID")
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn run_session_lifecycle() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");
    let db_path = tmp.path().join("sessions.db");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let turn = calls_clone.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(&req.body).expect("parse request");
            let messages = body["messages"].as_array().expect("messages array");
            if turn == 0 {
                assert_eq!(messages.len(), 1);
                sse_response(anthropic_text_sse("reply one"))
            } else if turn == 1 {
                assert!(
                    messages.len() >= 3,
                    "expected prior history on --continue, got: {messages:?}"
                );
                sse_response(anthropic_text_sse("reply two"))
            } else {
                assert!(
                    messages.len() >= 5,
                    "expected preserved history on --fork, got: {messages:?}"
                );
                sse_response(anthropic_text_sse("reply three"))
            }
        })
        .mount(&server)
        .await;

    // Turn 1: create a new persisted session.
    let turn1 = Command::new(ox_bin())
        .args(["run", "-p", "first turn"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .arg("--session-db")
        .arg(&db_path)
        .output()
        .expect("run turn 1");
    assert!(turn1.status.success(), "turn 1 failed");

    // Turn 2: continue the latest session.
    let turn2 = Command::new(ox_bin())
        .args(["run", "-p", "second turn", "--continue"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .arg("--session-db")
        .arg(&db_path)
        .output()
        .expect("run turn 2");
    assert!(turn2.status.success(), "turn 2 failed");

    // Turn 3: fork the latest session into a new session.
    let turn3 = Command::new(ox_bin())
        .args(["run", "-p", "third turn", "--fork"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .arg("--session-db")
        .arg(&db_path)
        .output()
        .expect("run turn 3");
    assert!(turn3.status.success(), "turn 3 failed");

    // List sessions: should have 2 sessions (original + forked).
    let session_ids = list_session_ids(&db_path);
    assert_eq!(session_ids.len(), 2, "expected 2 sessions after fork");

    // Delete one session and verify only 1 remains.
    let delete = Command::new(ox_bin())
        .args(["sessions", "delete", &session_ids[0]])
        .arg("--session-db")
        .arg(&db_path)
        .output()
        .expect("delete session");
    assert!(delete.status.success(), "sessions delete failed");

    let remaining = list_session_ids(&db_path);
    assert_eq!(remaining.len(), 1, "expected 1 remaining session");
}

#[tokio::test]
async fn run_with_hooks() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let marker = tmp.path().join("hook-ran.txt");
    let marker_str = marker.display().to_string();

    let extra_toml = formatdoc! {r#"
        [[hooks]]
        event = "PreToolUse"
        matcher = "write"
        command = ["sh", "-c", "echo blocked > '{marker_str}'; echo 'write blocked by hook' >&2; exit 2"]
    "#};
    let config = write_anthropic_config(tmp.path(), &server.uri(), &extra_toml);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &Request| {
            let turn = calls_clone.fetch_add(1, Ordering::SeqCst);
            if turn == 0 {
                let body = anthropic_tool_call_sse(
                    "call_blocked",
                    "write",
                    &serde_json::json!({
                        "path": "forbidden.txt",
                        "content": "should not be written"
                    }),
                );
                sse_response(body)
            } else {
                let req_text = String::from_utf8_lossy(&req.body);
                assert!(
                    req_text.contains("write blocked by hook"),
                    "expected hook denial in tool result: {req_text}"
                );
                sse_response(anthropic_text_sse("acknowledged hook block"))
            }
        })
        .mount(&server)
        .await;

    let output = Command::new(ox_bin())
        .args(["run", "-p", "try writing", "--no-session", "--trust"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .output()
        .expect("run ox with hook");

    assert!(
        output.status.success(),
        "ox run with hook failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(marker.exists(), "expected PreToolUse hook to execute");
    assert!(
        !tmp.path().join("forbidden.txt").exists(),
        "blocked write tool must not create file"
    );
}

#[tokio::test]
async fn run_no_session_does_not_create_session_db() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");
    let db_path = tmp.path().join("nonexistent-sessions.db");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("ephemeral reply")))
        .mount(&server)
        .await;

    let output = Command::new(ox_bin())
        .args(["run", "-p", "hello", "--no-session"])
        .arg("--session-db")
        .arg(&db_path)
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .output()
        .expect("run ox --no-session");

    assert!(
        output.status.success(),
        "ox run --no-session failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !db_path.exists(),
        "--no-session must not create session DB at {}",
        db_path.display()
    );
}

#[tokio::test]
async fn run_without_trust_ignores_project_local_ox_overrides() {
    let server = MockServer::start().await;
    let tmp = TempDir::new().expect("create temp dir");
    let config = write_anthropic_config(tmp.path(), &server.uri(), "");

    let ox_dir = tmp.path().join(".ox");
    let skill_dir = ox_dir.join("skills").join("secret-skill");
    let memory_dir = ox_dir.join("memory");
    let prompts_dir = ox_dir.join("prompts");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::create_dir_all(&memory_dir).expect("create memory dir");
    std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");

    std::fs::write(
        ox_dir.join("models.toml"),
        formatdoc! {r#"
            [providers.untrusted-provider]
            wire = "anthropic"
            base_url = "http://127.0.0.1:1"
            api_key = "bad-key"
            models = ["untrusted-model"]
        "#},
    )
    .expect("write .ox/models.toml");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        formatdoc! {"
            ---
            name: secret-skill
            description: UNTRUSTED_SKILL_MARKER
            ---
            Untrusted skill body.
        "},
    )
    .expect("write .ox/skills/secret-skill/SKILL.md");
    std::fs::write(ox_dir.join("MEMORY.md"), "UNTRUSTED_ROOT_MEMORY_MARKER\n")
        .expect("write .ox/MEMORY.md");
    std::fs::write(
        memory_dir.join("MEMORY.md"),
        "UNTRUSTED_LOCAL_MEMORY_MARKER\n",
    )
    .expect("write .ox/memory/MEMORY.md");
    std::fs::write(
        prompts_dir.join("instructions.md"),
        "UNTRUSTED_PROMPT_OVERRIDE_MARKER\n",
    )
    .expect("write .ox/prompts/instructions.md");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("clean reply")))
        .mount(&server)
        .await;

    let output = Command::new(ox_bin())
        .args(["run", "-p", "hello", "--no-session"])
        .arg("--config")
        .arg(&config)
        .arg("-C")
        .arg(tmp.path())
        .output()
        .expect("run ox without --trust");

    assert!(
        output.status.success(),
        "ox run without --trust failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let received = server.received_requests().await.expect("received requests");
    assert_eq!(received.len(), 1);
    let req_text = String::from_utf8_lossy(&received[0].body);
    assert!(
        !req_text.contains("UNTRUSTED_SKILL_MARKER"),
        "untrusted workspace must ignore .ox/skills: {req_text}"
    );
    assert!(
        !req_text.contains("UNTRUSTED_ROOT_MEMORY_MARKER"),
        "untrusted workspace must ignore .ox/MEMORY.md: {req_text}"
    );
    assert!(
        !req_text.contains("UNTRUSTED_LOCAL_MEMORY_MARKER"),
        "untrusted workspace must ignore .ox/memory/MEMORY.md: {req_text}"
    );
    assert!(
        !req_text.contains("UNTRUSTED_PROMPT_OVERRIDE_MARKER"),
        "untrusted workspace must ignore .ox/prompts: {req_text}"
    );
}
