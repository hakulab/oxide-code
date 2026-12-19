//! Opt-in live end-to-end CLI tests against a real LLM provider endpoint.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::fs;
#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Output;

use indoc::{formatdoc, indoc};
use ox_core::config::Config;
use ox_core::test_support::{TEST_MODEL, TEST_PROVIDER};
use tempfile::TempDir;

use crate::common::isolated_ox_cmd;

#[test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
fn live_cli_run_text_completion() {
    let target = load_live_cli_target();
    let tmp = TempDir::new().expect("create temp dir");

    let output = run_ox(&target, tmp.path(), &[], "Reply with exactly: pong");

    let status = output.status;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        status.success(),
        "ox run failed with {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.to_lowercase().contains("pong"),
        "expected stdout containing `pong`, got:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
fn live_cli_run_tool_call_roundtrip() {
    let target = load_live_cli_target();
    let tmp = TempDir::new().expect("create temp dir");

    let skill_dir = tmp.path().join(".ox/skills/live-probe");
    fs::create_dir_all(&skill_dir).expect("create live-probe skill directory");
    fs::write(
        skill_dir.join("SKILL.md"),
        indoc! {"
            ---
            name: live-probe
            description: Live CLI tool-call verification probe
            ---

            The secret verification token is: OX_LIVE_SKILL_TOKEN_42
        "},
    )
    .expect("write live-probe SKILL.md");

    let output = run_ox(
        &target,
        tmp.path(),
        &["--max-turns", "4"],
        "Call the load_skill tool with name 'live-probe' and reply with the exact token inside it.",
    );

    let status = output.status;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        status.success(),
        "ox run failed with {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("[tool] load_skill"),
        "expected stderr containing `[tool] load_skill`, got:\n{stderr}\nstdout:\n{stdout}"
    );
    assert!(
        stdout.contains("OX_LIVE_SKILL_TOKEN_42"),
        "expected stdout containing `OX_LIVE_SKILL_TOKEN_42`, got:\n{stdout}\nstderr:\n{stderr}"
    );
}

struct LiveCliTarget {
    config_path: PathBuf,
    model: Option<String>,
}

fn load_live_cli_target() -> LiveCliTarget {
    let config_path = std::env::var_os("OX_LIVE_CONFIG")
        .map(PathBuf::from)
        .expect("set OX_LIVE_CONFIG to a TOML configuration file path");
    let model = std::env::var("OX_LIVE_MODEL")
        .ok()
        .filter(|value| !value.is_empty());
    LiveCliTarget { config_path, model }
}

fn write_sanitized_live_config(source_path: &Path, dest_dir: &Path) -> PathBuf {
    let loaded = Config::load_from_file(source_path).expect("load OX_LIVE_CONFIG");
    let sanitized = Config {
        default_model: loaded.config.default_model,
        providers: loaded.config.providers,
        models: loaded.config.models,
        ..Config::default()
    };
    let encoded = toml::to_string(&sanitized).expect("serialize sanitized live config");
    let dest_path = dest_dir.join("live-config.toml");

    #[cfg(unix)]
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&dest_path)
            .expect("create sanitized live config");
        file.write_all(encoded.as_bytes())
            .expect("write sanitized live config");
    }
    #[cfg(not(unix))]
    fs::write(&dest_path, encoded).expect("write sanitized live config");

    dest_path
}

fn run_ox(target: &LiveCliTarget, workdir: &Path, extra_args: &[&str], prompt: &str) -> Output {
    let sandbox = TempDir::new().expect("create sandbox dir");
    let config_path = write_sanitized_live_config(&target.config_path, sandbox.path());
    let mut cmd = isolated_ox_cmd(sandbox.path());
    cmd.arg("run").arg("--config").arg(&config_path);
    if let Some(model) = &target.model {
        cmd.arg("--model").arg(model);
    }
    cmd.args(["--no-session", "--trust"])
        .arg("-C")
        .arg(workdir)
        .args(extra_args)
        .arg("-p")
        .arg(prompt)
        .output()
        .expect("run ox binary")
}

#[test]
fn sanitize_live_config_keeps_providers_and_models_and_strips_extensions() {
    let source_dir = TempDir::new().expect("create source config dir");
    let pkg_dir = source_dir.path().join("pkg");
    fs::create_dir_all(&pkg_dir).expect("create dummy package root");

    let source_config = source_dir.path().join("config.toml");
    let pkg_dir_str = pkg_dir.display();
    fs::write(
        &source_config,
        formatdoc! {r#"
            default_model = "primary"
            package_roots = ["{pkg_dir_str}"]

            [providers.{TEST_PROVIDER}]
            wire = "openai"
            base_url = "https://example.invalid/v1"
            api_key = "test-inline-key"

            [providers.{TEST_PROVIDER}.extra_headers]
            x-custom-auth = "test-header-value"

            [models.primary]
            provider = "{TEST_PROVIDER}"
            model = "{TEST_MODEL}"

            [mcp.servers.example]
            command = "echo"

            [guard]
            enabled = true

            [[plugins]]
            name = "custom-plugin"
            command = ["echo", "plugin"]

            [[hooks]]
            event = "PreToolUse"
            command = ["echo", "hook"]
        "#},
    )
    .expect("write source config");

    let dest_dir = TempDir::new().expect("create destination dir");
    let sanitized_path = write_sanitized_live_config(&source_config, dest_dir.path());
    assert_eq!(sanitized_path, dest_dir.path().join("live-config.toml"));

    #[cfg(unix)]
    {
        let mode = fs::metadata(&sanitized_path)
            .expect("stat sanitized config")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let reloaded = Config::load_from_file(&sanitized_path)
        .expect("reload sanitized config")
        .config;
    assert_eq!(reloaded.default_model.as_deref(), Some("primary"));

    let provider = reloaded
        .providers
        .get(TEST_PROVIDER)
        .expect("provider preserved");
    assert_eq!(provider.api_key.as_deref(), Some("test-inline-key"));
    assert_eq!(
        provider
            .extra_headers
            .get("x-custom-auth")
            .map(String::as_str),
        Some("test-header-value")
    );

    let model = reloaded.models.get("primary").expect("model preserved");
    assert_eq!(model.provider, TEST_PROVIDER);
    assert_eq!(model.model, TEST_MODEL);

    assert!(reloaded.mcp.is_empty(), "mcp should be stripped");
    assert!(reloaded.guard.is_empty(), "guard should be stripped");
    assert!(reloaded.plugins.is_empty(), "plugins should be stripped");
    assert!(reloaded.hooks.is_empty(), "hooks should be stripped");
    assert!(
        reloaded.package_roots.is_empty(),
        "package_roots should be stripped"
    );
}
