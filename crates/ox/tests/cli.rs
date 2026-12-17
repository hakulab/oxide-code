//! End-to-end CLI integration tests exercising the compiled `ox` binary.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use indoc::indoc;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn help_lists_subcommands() {
    let sandbox = TempDir::new().expect("create sandbox dir");
    let output = common::isolated_ox_cmd(sandbox.path())
        .arg("--help")
        .output()
        .expect("run ox --help");

    assert!(output.status.success(), "expected exit 0");
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    assert!(stdout.contains("acp"));
    assert!(stdout.contains("chat"));
    assert!(stdout.contains("complete"));
    assert!(stdout.contains("run"));
    assert!(stdout.contains("sessions"));
}

#[test]
fn invalid_cli_arguments_return_non_zero() {
    let sandbox = TempDir::new().expect("create sandbox dir");
    let output = common::isolated_ox_cmd(sandbox.path())
        .arg("--unknown-flag-for-test")
        .output()
        .expect("run ox with unknown flag");

    assert!(!output.status.success(), "expected non-zero exit status");
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(stderr.contains("unexpected argument"));

    let conflict = common::isolated_ox_cmd(sandbox.path())
        .args(["run", "-p", "hi", "--continue", "--no-session"])
        .output()
        .expect("run ox with conflicting flags");

    assert!(
        !conflict.status.success(),
        "conflicting flags must exit non-zero"
    );
}

#[test]
fn sessions_delete_missing_exits_non_zero() {
    let dir = TempDir::new().expect("create temp dir");
    let sandbox = TempDir::new().expect("create sandbox dir");
    let db_path = dir.path().join("sessions.db");

    let missing = common::isolated_ox_cmd(sandbox.path())
        .args(["sessions", "delete", "session-missing", "--session-db"])
        .arg(&db_path)
        .output()
        .expect("run ox sessions delete missing");

    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8(missing.stderr).expect("utf8 stderr");
    assert!(missing_stderr.contains("session not found: session-missing"));
}

#[tokio::test]
async fn complete_and_run_stream_from_mock_server() {
    let server = MockServer::start().await;
    let sse_body = indoc! {r#"
        data: {"type":"response.output_text.delta","delta":"Hello from mock!"}

        data: {"type":"response.completed","response":{"status":"completed"}}

    "#};

    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let config_dir = TempDir::new().expect("create temp config dir");
    let sandbox = TempDir::new().expect("create sandbox dir");
    let config_file = common::write_mock_config(config_dir.path(), "openai", &server.uri(), "");

    let config_path = config_file.clone();
    let sandbox_path = sandbox.path().to_path_buf();
    let complete_output = tokio::task::spawn_blocking(move || {
        common::isolated_ox_cmd(&sandbox_path)
            .args(["complete", "--config"])
            .arg(&config_path)
            .args(["-p", "say hello"])
            .output()
            .expect("run ox complete")
    })
    .await
    .expect("join ox complete task");

    assert!(
        complete_output.status.success(),
        "ox complete failed: {}",
        String::from_utf8_lossy(&complete_output.stderr)
    );
    assert_eq!(
        String::from_utf8(complete_output.stdout).expect("utf8 stdout"),
        "Hello from mock!\n"
    );

    let workdir = TempDir::new().expect("create temp workdir");
    let config_path = config_file;
    let workdir_path = workdir.path().to_path_buf();
    let sandbox_path = sandbox.path().to_path_buf();
    let run_output = tokio::task::spawn_blocking(move || {
        common::isolated_ox_cmd(&sandbox_path)
            .args(["run", "--no-session", "--config"])
            .arg(&config_path)
            .arg("-C")
            .arg(&workdir_path)
            .args(["-p", "say hello"])
            .output()
            .expect("run ox run --no-session")
    })
    .await
    .expect("join ox run task");

    assert!(
        run_output.status.success(),
        "ox run failed: {}",
        String::from_utf8_lossy(&run_output.stderr)
    );
    assert_eq!(
        String::from_utf8(run_output.stdout).expect("utf8 stdout"),
        "Hello from mock!\n"
    );
}
