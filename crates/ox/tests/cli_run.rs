//! Offline end-to-end integration tests for `ox run` and `ox sessions`.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use indoc::{formatdoc, indoc};
use ox_core::test_support::TEST_PROVIDER;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request};

use crate::common::{
    anthropic_text_sse, anthropic_tool_call_sse, ensure_skills_plugin_built,
    ensure_tools_plugin_built, isolated_ox_cmd, run_blocking_output, sse_response,
    write_mock_config,
};

#[tokio::test]
async fn run_text_and_tool_roundtrip() {
    ensure_tools_plugin_built();
    let harness = CliHarness::with_extra_toml(indoc! {r#"
        [[hooks]]
        event = "PermissionRequest"
        matchers = ["write"]
        command = ["printf", '%s\n', '{"hookSpecificOutput":{"permissionDecision":"allow"}}']
    "#})
    .await;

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
                    &json!({
                        "path": "hello.txt",
                        "content": "hello from tool\n"
                    }),
                );
                sse_response(body)
            } else if turn == 1 {
                let body =
                    anthropic_tool_call_sse("call_read", "read", &json!({ "path": "hello.txt" }));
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

    let output = harness
        .run_ok("write and read hello.txt", &["--no-session"])
        .await;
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

    let mut cmd = harness.run_cmd("inspect these files");
    cmd.arg("--no-session")
        .arg("-a")
        .arg(&pdf_path)
        .arg("--attach")
        .arg(&png_path);
    let output = run_blocking_output(cmd, "run ox with attachments").await;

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

    harness
        .run_ok("first turn", &["--session-db", db_arg])
        .await;
    harness
        .run_ok("second turn", &["--continue", "--session-db", db_arg])
        .await;
    harness
        .run_ok("third turn", &["--fork", "--session-db", db_arg])
        .await;

    let session_ids = harness.list_session_ids(&db_path).await;
    assert_eq!(session_ids.len(), 2, "expected 2 sessions after fork");

    harness
        .sessions_ok(&db_path, &["delete", &session_ids[0]])
        .await;

    let remaining = harness.list_session_ids(&db_path).await;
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

    harness
        .run_ok("hello", &["--no-session", "--session-db", db_arg])
        .await;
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
        let marker = marker.display();
        let hook = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/block_hook.sh");
        formatdoc! {r#"
            [[hooks]]
            event = "PreToolUse"
            matchers = ["write"]
            command = ["sh", "{hook}", "write blocked by hook", "--marker", "{marker}"]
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
                    &json!({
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

    harness
        .run_ok("try writing", &["--no-session", "--trust"])
        .await;
    assert!(marker.exists(), "expected PreToolUse hook to execute");
    assert!(
        !harness.path().join("forbidden.txt").exists(),
        "blocked write tool must not create file"
    );
}

#[tokio::test]
async fn run_without_trust_ignores_project_local_ox_overrides() {
    ensure_skills_plugin_built();
    let harness = CliHarness::new().await;

    let ox_dir = harness.path().join(".ox");
    let skill_dir = ox_dir.join("skills").join("secret-skill");
    let prompts_dir = ox_dir.join("prompts");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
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

    harness.run_ok("hello", &["--no-session"]).await;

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
        !req_text.contains("UNTRUSTED_PROMPT_OVERRIDE_MARKER"),
        "untrusted workspace must ignore .ox/prompts: {req_text}"
    );

    // Companion check: with `--trust`, project-local `.ox/skills` is loaded by `ox-plugin-skills`.
    std::fs::remove_file(ox_dir.join("models.toml")).expect("remove bad models.toml");
    harness
        .run_ok("hello trusted", &["--no-session", "--trust"])
        .await;
    let received_after = harness
        .server()
        .received_requests()
        .await
        .expect("received requests after trust");
    assert_eq!(received_after.len(), 2);
    let trusted_req_text = String::from_utf8_lossy(&received_after[1].body);
    assert!(
        trusted_req_text.contains("UNTRUSTED_SKILL_MARKER"),
        "trusted workspace must include .ox/skills via ox-plugin-skills: {trusted_req_text}"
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

struct CliHarness {
    server: MockServer,
    tmp: TempDir,
    sandbox: TempDir,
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
        let sandbox = TempDir::new().expect("create sandbox dir");
        let extra = extra_toml(tmp.path());
        let config = write_mock_config(tmp.path(), "anthropic", &server.uri(), &extra);
        Self {
            server,
            tmp,
            sandbox,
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
        let mut cmd = isolated_ox_cmd(self.sandbox.path());
        cmd.args(["run", "-p", prompt])
            .arg("--config")
            .arg(&self.config)
            .arg("-C")
            .arg(self.tmp.path());
        cmd
    }

    async fn run_ok(&self, prompt: &str, extra_args: &[&str]) -> Output {
        let mut cmd = self.run_cmd(prompt);
        cmd.args(extra_args);
        let output = run_blocking_output(cmd, "run ox").await;
        assert!(
            output.status.success(),
            "ox run failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    async fn sessions_ok(&self, db_path: &Path, args: &[&str]) -> Output {
        let mut cmd = isolated_ox_cmd(self.sandbox.path());
        cmd.arg("sessions")
            .args(args)
            .arg("--session-db")
            .arg(db_path);
        let output = run_blocking_output(cmd, "run ox sessions").await;
        assert!(
            output.status.success(),
            "ox sessions {args:?} failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    async fn list_session_ids(&self, db_path: &Path) -> Vec<String> {
        let output = self.sessions_ok(db_path, &["list"]).await;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|id| !id.is_empty() && *id != "ID")
            .map(str::to_owned)
            .collect()
    }
}
