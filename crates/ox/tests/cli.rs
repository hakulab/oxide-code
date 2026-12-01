//! End-to-end CLI integration tests exercising the compiled `ox` binary.

use std::process::Command;

use indoc::indoc;
use tempfile::{NamedTempFile, TempDir};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use ox_core::session::SessionStore;

fn ox_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ox"))
}

#[test]
fn help_lists_subcommands() {
    let output = ox_bin().arg("--help").output().expect("run ox --help");

    assert!(output.status.success(), "expected exit 0");
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    assert!(stdout.contains("chat"));
    assert!(stdout.contains("complete"));
    assert!(stdout.contains("run"));
    assert!(stdout.contains("sessions"));
}

#[test]
fn invalid_cli_arguments_return_non_zero() {
    let output = ox_bin()
        .arg("--unknown-flag-for-test")
        .output()
        .expect("run ox with unknown flag");

    assert!(!output.status.success(), "expected non-zero exit status");
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(stderr.contains("unexpected argument"));

    let conflict = ox_bin()
        .args(["run", "-p", "hi", "--continue", "--no-session"])
        .output()
        .expect("run ox with conflicting flags");

    assert!(
        !conflict.status.success(),
        "conflicting flags must exit non-zero"
    );
}

#[test]
fn sessions_list_and_delete_round_trip() {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("sessions.db");

    // Empty database reports no sessions.
    let empty = ox_bin()
        .args(["sessions", "list", "--session-db"])
        .arg(&db_path)
        .output()
        .expect("run ox sessions list");
    assert!(empty.status.success());
    assert_eq!(
        String::from_utf8(empty.stdout).expect("utf8 stdout"),
        "No sessions found.\n"
    );

    // Seed a session, then list and delete it via the binary.
    let store = SessionStore::open(&db_path).expect("open session store");
    store
        .create_session("session-e2e", "Binary CLI test", "gpt-6.2", "/tmp")
        .expect("create session");
    drop(store);

    let listed = ox_bin()
        .args(["sessions", "list", "--session-db"])
        .arg(&db_path)
        .output()
        .expect("run ox sessions list");
    assert!(listed.status.success());
    let listed_stdout = String::from_utf8(listed.stdout).expect("utf8 stdout");
    assert!(listed_stdout.contains("session-e2e"));
    assert!(listed_stdout.contains("gpt-6.2"));
    assert!(listed_stdout.contains("Binary CLI test"));

    let deleted = ox_bin()
        .args(["sessions", "delete", "session-e2e", "--session-db"])
        .arg(&db_path)
        .output()
        .expect("run ox sessions delete");
    assert!(deleted.status.success());
    assert_eq!(
        String::from_utf8(deleted.stdout).expect("utf8 stdout"),
        "Deleted session session-e2e\n"
    );

    // Deleting a missing session exits non-zero and prints an error.
    let missing = ox_bin()
        .args(["sessions", "delete", "session-e2e", "--session-db"])
        .arg(&db_path)
        .output()
        .expect("run ox sessions delete missing");
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8(missing.stderr).expect("utf8 stderr");
    assert!(missing_stderr.contains("session not found: session-e2e"));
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

    let config_file = NamedTempFile::new().expect("create temp config");
    let config_toml = format!(
        indoc! {r#"
            default_model = "mock"

            [providers.openai_mock]
            wire = "openai"
            base_url = "{uri}"
            api_key = "test-key"
            no_proxy = true

            [models.mock]
            provider = "openai_mock"
            model = "gpt-6.2"
        "#},
        uri = server.uri(),
    );
    tokio::fs::write(config_file.path(), config_toml)
        .await
        .expect("write temp config");

    let config_path = config_file.path().to_path_buf();
    let complete_output = tokio::task::spawn_blocking(move || {
        ox_bin()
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
    let config_path = config_file.path().to_path_buf();
    let workdir_path = workdir.path().to_path_buf();
    let run_output = tokio::task::spawn_blocking(move || {
        ox_bin()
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
