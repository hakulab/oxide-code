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
    assert!(stdout.contains("models"));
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

#[tokio::test]
async fn models_cli_sync_list_info_and_project_trust() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(sample_models_dev_payload()))
        .mount(&server)
        .await;

    let sandbox = TempDir::new().expect("create sandbox dir");
    let workdir = TempDir::new().expect("create project workdir");
    let project_catalog = workdir.path().join(".ox/models.toml");
    std::fs::create_dir_all(project_catalog.parent().expect("project .ox dir"))
        .expect("create .ox dir");
    std::fs::write(
        &project_catalog,
        indoc! {r#"
            [[models]]
            id = "local-project-model"
            name = "Local Project Model"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
        "#},
    )
    .expect("write project models.toml");

    let url = format!("{}/api.json", server.uri());
    let mut sync_cmd = common::isolated_ox_cmd(sandbox.path());
    sync_cmd
        .env("OX_MODELS_DEV_URL", &url)
        .args(["models", "sync"]);
    let sync_out = common::run_blocking_output(sync_cmd, "run ox models sync").await;
    assert!(
        sync_out.status.success(),
        "ox models sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    let sync_stdout = String::from_utf8(sync_out.stdout).expect("utf8 stdout");
    assert!(sync_stdout.contains("Synced 3 models"), "{sync_stdout}");

    // Untrusted workdir: synced model is visible, project-local .ox/models.toml is ignored.
    let mut untrusted_list = common::isolated_ox_cmd(sandbox.path());
    untrusted_list
        .current_dir(workdir.path())
        .args(["models", "list", "cli-1"]);
    let list_out = common::run_blocking_output(untrusted_list, "run ox models list").await;
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8(list_out.stdout).expect("utf8 stdout");
    assert!(list_stdout.contains("acme-cli-1"), "{list_stdout}");

    let mut untrusted_info = common::isolated_ox_cmd(sandbox.path());
    untrusted_info
        .current_dir(workdir.path())
        .args(["models", "info", "local-project-model"]);
    let untrusted_info_out =
        common::run_blocking_output(untrusted_info, "run ox models info untrusted").await;
    assert!(
        !untrusted_info_out.status.success(),
        "untrusted project model should not load"
    );

    // Trusted workdir: project-local .ox/models.toml is merged.
    let trusted_path = sandbox.path().join("xdg_state/ox/trusted.toml");
    let mut trust_store =
        ox_core::trust::TrustStore::load(&trusted_path).expect("load trust store");
    trust_store
        .trust(workdir.path())
        .expect("canonicalize workdir for trust store");
    trust_store.save().expect("save trusted.toml");

    let mut trusted_info = common::isolated_ox_cmd(sandbox.path());
    trusted_info
        .current_dir(workdir.path())
        .args(["models", "info", "local-project-model"]);
    let trusted_info_out =
        common::run_blocking_output(trusted_info, "run ox models info trusted").await;
    assert!(
        trusted_info_out.status.success(),
        "trusted project model failed: {}",
        String::from_utf8_lossy(&trusted_info_out.stderr)
    );
    let info_stdout = String::from_utf8(trusted_info_out.stdout).expect("utf8 stdout");
    assert!(
        info_stdout.contains("Name: Local Project Model"),
        "{info_stdout}"
    );
}

#[tokio::test]
async fn models_cli_uses_xdg_user_catalog_under_config_override() {
    let sandbox = TempDir::new().expect("create sandbox");
    let workdir = TempDir::new().expect("create workdir");

    let user_catalog = sandbox.path().join("xdg_config/ox/models.toml");
    std::fs::create_dir_all(user_catalog.parent().expect("user catalog parent"))
        .expect("create user config dir");
    std::fs::write(
        &user_catalog,
        indoc! {r#"
            [[models]]
            id = "xdg-user-model"
            name = "XDG User Model"
            provider_wire = "openai"
            context_window = 32000
            max_output_tokens = 4096
        "#},
    )
    .expect("write user models.toml");

    let custom_cfg_dir = sandbox.path().join("custom_cfg");
    std::fs::create_dir_all(&custom_cfg_dir).expect("create custom config dir");
    let custom_cfg_path = custom_cfg_dir.join("config.toml");
    std::fs::write(&custom_cfg_path, "").expect("write custom config.toml");
    std::fs::write(
        custom_cfg_dir.join("models.toml"),
        indoc! {r#"
            [[models]]
            id = "custom-sibling-model"
            name = "Custom Sibling Model"
            provider_wire = "openai"
            context_window = 16000
            max_output_tokens = 2048
        "#},
    )
    .expect("write custom sibling models.toml");

    let mut xdg_user_info = common::isolated_ox_cmd(sandbox.path());
    xdg_user_info
        .current_dir(workdir.path())
        .arg("--config")
        .arg(&custom_cfg_path)
        .args(["models", "info", "xdg-user-model"]);
    let xdg_user_out =
        common::run_blocking_output(xdg_user_info, "run ox --config models info xdg-user-model")
            .await;
    let xdg_stderr = String::from_utf8_lossy(&xdg_user_out.stderr);
    assert!(
        xdg_user_out.status.success(),
        "expected XDG user catalog model under --config: {xdg_stderr}"
    );
    let xdg_stdout = String::from_utf8(xdg_user_out.stdout).expect("utf8 stdout");
    assert!(xdg_stdout.contains("Name: XDG User Model"), "{xdg_stdout}");

    let mut sibling_info = common::isolated_ox_cmd(sandbox.path());
    sibling_info
        .current_dir(workdir.path())
        .arg("--config")
        .arg(&custom_cfg_path)
        .args(["models", "info", "custom-sibling-model"]);
    let sibling_out = common::run_blocking_output(
        sibling_info,
        "run ox --config models info custom-sibling-model",
    )
    .await;
    let sibling_stderr = String::from_utf8_lossy(&sibling_out.stderr);
    assert!(
        !sibling_out.status.success(),
        "sibling models.toml next to --config should not override $XDG_CONFIG_HOME/ox/models.toml"
    );
    assert!(
        sibling_stderr.contains("not found in catalog"),
        "expected missing-model error for sibling catalog entry, got: {sibling_stderr}"
    );
}

fn sample_models_dev_payload() -> serde_json::Value {
    serde_json::json!({
        "anthropic": {
            "models": {
                "acme-cli-1": {
                    "id": "acme-cli-1",
                    "name": "Acme CLI 1",
                    "reasoning": true,
                    "reasoning_options": [
                        { "type": "effort", "values": ["low", "high"] }
                    ],
                    "limit": { "context": 200_000, "output": 32_000 },
                    "modalities": { "input": ["text", "image"], "output": ["text"] },
                    "cost": { "input": 3.0, "output": 15.0 }
                }
            }
        },
        "openai": {
            "models": {
                "nova-cli-1": {
                    "id": "nova-cli-1",
                    "name": "Nova CLI 1",
                    "limit": { "context": 128_000, "output": 16_384 }
                }
            }
        },
        "google": {
            "models": {
                "orion-cli-1": {
                    "id": "orion-cli-1",
                    "name": "Orion CLI 1",
                    "limit": { "context": 1_000_000, "output": 65_536 }
                }
            }
        }
    })
}
