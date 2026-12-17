//! Opt-in live end-to-end CLI tests against a real LLM provider endpoint.

#[expect(
    dead_code,
    reason = "shared helpers are used by sibling integration tests"
)]
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use indoc::indoc;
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

fn run_ox(target: &LiveCliTarget, workdir: &Path, extra_args: &[&str], prompt: &str) -> Output {
    let sandbox = TempDir::new().expect("create sandbox dir");
    let mut cmd = isolated_ox_cmd(sandbox.path());
    cmd.arg("run").arg("--config").arg(&target.config_path);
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
