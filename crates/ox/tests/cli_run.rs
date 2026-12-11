//! Offline end-to-end integration tests for `ox run` and `ox sessions`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use indoc::{formatdoc, indoc};
use ox_core::test_support::TEST_PROVIDER;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request};

use crate::common::{anthropic_text_sse, ox_bin, sse_events, sse_response, write_mock_config};

#[tokio::test]
async fn run_text_and_tool_roundtrip() {
    ensure_tools_plugin_built();
    let harness = CliHarness::new().await;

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
        .mount(harness.server())
        .await;

    let output = harness.run_ok("write and read hello.txt", &["--no-session"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("done reading hello.txt"), "stdout={stdout}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        std::fs::read_to_string(harness.path().join("hello.txt")).expect("read written file"),
        "hello from tool\n"
    );
}

#[tokio::test]
async fn run_with_attachments() {
    let harness = CliHarness::new().await;

    let pdf_path = harness.path().join("doc.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4\n%%EOF\n").expect("write doc.pdf");
    let png_path = harness.path().join("pixel.png");
    std::fs::write(&png_path, TINY_PNG).expect("write pixel.png");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("saw attachments")))
        .mount(harness.server())
        .await;

    let output = harness
        .run_cmd("inspect these files")
        .arg("--no-session")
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

    let received = harness
        .server()
        .received_requests()
        .await
        .expect("received requests");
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

#[tokio::test]
async fn run_session_lifecycle() {
    let harness = CliHarness::new().await;
    let db_path = harness.path().join("sessions.db");
    let db_arg = db_path.to_str().expect("utf8 db path");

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
        .mount(harness.server())
        .await;

    harness.run_ok("first turn", &["--session-db", db_arg]);
    harness.run_ok("second turn", &["--continue", "--session-db", db_arg]);
    harness.run_ok("third turn", &["--fork", "--session-db", db_arg]);

    let session_ids = CliHarness::list_session_ids(&db_path);
    assert_eq!(session_ids.len(), 2, "expected 2 sessions after fork");

    CliHarness::sessions_ok(&db_path, &["delete", &session_ids[0]]);

    let remaining = CliHarness::list_session_ids(&db_path);
    assert_eq!(remaining.len(), 1, "expected 1 remaining session");
}

#[tokio::test]
async fn run_no_session_does_not_create_session_db() {
    let harness = CliHarness::new().await;
    let db_path = harness.path().join("nonexistent-sessions.db");
    let db_arg = db_path.to_str().expect("utf8 db path");

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_response(anthropic_text_sse("ephemeral reply")))
        .mount(harness.server())
        .await;

    harness.run_ok("hello", &["--no-session", "--session-db", db_arg]);
    assert!(
        !db_path.exists(),
        "--no-session must not create session DB at {}",
        db_path.display()
    );
}

#[tokio::test]
async fn run_with_hooks() {
    ensure_tools_plugin_built();
    let harness = CliHarness::with_extra_toml_fn(|dir| {
        let marker = dir.join("hook-ran.txt");
        let marker_str = marker.display().to_string();
        formatdoc! {r#"
            [[hooks]]
            event = "PreToolUse"
            matchers = ["write"]
            command = ["sh", "-c", "echo blocked > '{marker_str}'; echo 'write blocked by hook' >&2; exit 2"]
        "#}
    })
    .await;
    let marker = harness.path().join("hook-ran.txt");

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
        .mount(harness.server())
        .await;

    harness.run_ok("try writing", &["--no-session", "--trust"]);
    assert!(marker.exists(), "expected PreToolUse hook to execute");
    assert!(
        !harness.path().join("forbidden.txt").exists(),
        "blocked write tool must not create file"
    );
}

#[tokio::test]
async fn run_without_trust_ignores_project_local_ox_overrides() {
    let harness = CliHarness::new().await;

    let ox_dir = harness.path().join(".ox");
    let skill_dir = ox_dir.join("skills").join("secret-skill");
    let memory_dir = ox_dir.join("memory");
    let prompts_dir = ox_dir.join("prompts");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::create_dir_all(&memory_dir).expect("create memory dir");
    std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");

    std::fs::write(
        ox_dir.join("models.toml"),
        formatdoc! {r#"
            [providers.{TEST_PROVIDER}]
            wire = "anthropic"
            base_url = "http://127.0.0.1:1"
            api_key = "bad-key"
        "#},
    )
    .expect("write .ox/models.toml");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        indoc! {"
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
        .mount(harness.server())
        .await;

    harness.run_ok("hello", &["--no-session"]);

    let received = harness
        .server()
        .received_requests()
        .await
        .expect("received requests");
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

/// Valid 1x1 transparent PNG image bytes.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn anthropic_tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    sse_events(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "usage": { "input_tokens": 10 } },
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": {},
                },
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": input.to_string(),
                },
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use" },
                "usage": { "output_tokens": 8 },
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

struct CliHarness {
    server: MockServer,
    tmp: TempDir,
    config: PathBuf,
}

impl CliHarness {
    async fn new() -> Self {
        Self::with_extra_toml("").await
    }

    async fn with_extra_toml(extra_toml: &str) -> Self {
        Self::with_extra_toml_fn(|_| extra_toml.to_owned()).await
    }

    async fn with_extra_toml_fn(extra_toml: impl FnOnce(&Path) -> String) -> Self {
        let server = MockServer::start().await;
        let tmp = TempDir::new().expect("create temp dir");
        let extra = extra_toml(tmp.path());
        let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), &extra);
        Self {
            server,
            tmp,
            config,
        }
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }

    fn server(&self) -> &MockServer {
        &self.server
    }

    fn run_cmd(&self, prompt: &str) -> Command {
        let mut cmd = Command::new(ox_bin());
        cmd.args(["run", "-p", prompt])
            .arg("--config")
            .arg(&self.config)
            .arg("-C")
            .arg(self.tmp.path());
        cmd
    }

    fn run_ok(&self, prompt: &str, extra_args: &[&str]) -> Output {
        let output = self
            .run_cmd(prompt)
            .args(extra_args)
            .output()
            .expect("run ox");
        assert!(
            output.status.success(),
            "ox run failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn sessions_ok(db_path: &Path, args: &[&str]) -> Output {
        let output = Command::new(ox_bin())
            .arg("sessions")
            .args(args)
            .arg("--session-db")
            .arg(db_path)
            .output()
            .expect("run ox sessions");
        assert!(
            output.status.success(),
            "ox sessions {args:?} failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn list_session_ids(db_path: &Path) -> Vec<String> {
        let output = Self::sessions_ok(db_path, &["list"]);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|id| !id.is_empty() && *id != "ID")
            .map(str::to_owned)
            .collect()
    }
}

/// Ensures `ox-plugin-tools` is built beside `ox` so auto-enablement works even when running
/// `cargo test -p ox` standalone.
fn ensure_tools_plugin_built() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let plugin_bin = Path::new(ox_bin()).with_file_name("ox-plugin-tools");
        if !plugin_bin.exists() {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut cmd = Command::new(cargo);
            cmd.args(["build", "-p", "ox-plugin-tools", "--bin", "ox-plugin-tools"]);
            if let Some(profile_dir) = plugin_bin.parent() {
                if let Some(target_dir) = profile_dir.parent() {
                    cmd.arg("--target-dir").arg(target_dir);
                }
                if let Some(profile) = profile_dir.file_name().and_then(std::ffi::OsStr::to_str) {
                    match profile {
                        "debug" => {}
                        "release" => {
                            cmd.arg("--release");
                        }
                        other => {
                            cmd.args(["--profile", other]);
                        }
                    }
                }
            }
            let status = cmd.status().expect("build ox-plugin-tools");
            assert!(status.success(), "building ox-plugin-tools failed");
            assert!(
                plugin_bin.exists(),
                "expected ox-plugin-tools binary at {}",
                plugin_bin.display()
            );
        }
    });
}
