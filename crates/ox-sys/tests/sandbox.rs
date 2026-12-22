//! Live host OS sandbox integration tests.
//!
//! Tests skip gracefully when [`probe_backend`] reports [`SandboxBackend::Unavailable`].

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use ox_protocol::sandbox::SandboxSpec;
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ox_sys::sandbox::{SandboxBackend, build_sandboxed_command, probe_backend};
use tempfile::TempDir;
use tokio::process::Command;

#[tokio::test]
async fn sandbox_allows_workdir_writes_and_blocks_outside_writes() {
    let Some(backend) = available_backend() else {
        return;
    };
    let Some(ox_bin) = resolve_ox_bin(&backend) else {
        return;
    };

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let outside = canonical_dir(&dir.path().join("outside"));

    let spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: Vec::new(),
        deny_read_paths: Vec::new(),
        allow_network: true,
        enforce_file_tools: true,
    };

    let allowed_file = workdir.join("ok.txt");
    let allow_cmd = build_sandboxed_command(
        &spec,
        &ox_bin,
        "/bin/sh",
        &[
            "-c",
            &format!("printf hello > '{}'", allowed_file.display()),
        ],
        &workdir,
    )
    .expect("build allow command");
    let allow_out = run_sandboxed_output(allow_cmd).await;
    assert!(
        allow_out.status.success(),
        "writing inside workdir must succeed: stderr={}",
        String::from_utf8_lossy(&allow_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&allowed_file).expect("read allowed file"),
        "hello"
    );

    let denied_file = outside.join("escape.txt");
    let deny_cmd = build_sandboxed_command(
        &spec,
        &ox_bin,
        "/bin/sh",
        &["-c", &format!("printf nope > '{}'", denied_file.display())],
        &workdir,
    )
    .expect("build deny command");
    let deny_out = run_sandboxed_output(deny_cmd).await;
    assert!(
        !deny_out.status.success(),
        "writing outside writable_roots must fail"
    );
    assert!(!denied_file.exists(), "outside file must not be created");
}

#[tokio::test]
async fn sandbox_blocks_writes_to_read_only_subpaths() {
    let Some(backend) = available_backend() else {
        return;
    };
    if matches!(backend, SandboxBackend::LinuxLandlockOnly) {
        return;
    }
    let Some(ox_bin) = resolve_ox_bin(&backend) else {
        return;
    };

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let hooks_dir = canonical_dir(&workdir.join(".git/hooks"));

    let spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: vec![hooks_dir.clone()],
        deny_read_paths: Vec::new(),
        allow_network: true,
        enforce_file_tools: true,
    };

    let hook_file = hooks_dir.join("pre-commit");
    let cmd = build_sandboxed_command(
        &spec,
        &ox_bin,
        "/bin/sh",
        &["-c", &format!("printf evil > '{}'", hook_file.display())],
        &workdir,
    )
    .expect("build ro subpath command");
    let out = run_sandboxed_output(cmd).await;
    assert!(
        !out.status.success(),
        "writing inside read_only_subpaths must fail"
    );
    assert!(!hook_file.exists(), "protected hook file must not exist");
}

#[tokio::test]
async fn sandbox_blocks_reads_inside_deny_read_paths() {
    let Some(backend) = available_backend() else {
        return;
    };
    if matches!(backend, SandboxBackend::LinuxLandlockOnly) {
        return;
    }
    let Some(ox_bin) = resolve_ox_bin(&backend) else {
        return;
    };

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let secret_dir = canonical_dir(&dir.path().join("secrets"));
    let secret_file = secret_dir.join("id_ed25519");
    fs::write(&secret_file, "PRIVATE-KEY-SENTINEL").expect("write secret file");

    let spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: Vec::new(),
        deny_read_paths: vec![secret_dir],
        allow_network: true,
        enforce_file_tools: true,
    };

    let cmd = build_sandboxed_command(
        &spec,
        &ox_bin,
        "/bin/sh",
        &["-c", &format!("cat '{}'", secret_file.display())],
        &workdir,
    )
    .expect("build deny_read command");
    let out = run_sandboxed_output(cmd).await;
    assert!(
        !out.status.success(),
        "reading inside deny_read_paths must fail"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("PRIVATE-KEY-SENTINEL"),
        "secret contents must not leak to stdout"
    );
}

#[tokio::test]
async fn sandbox_blocks_outbound_tcp_when_network_disabled() {
    let Some(backend) = available_backend() else {
        return;
    };
    let Some(ox_bin) = resolve_ox_bin(&backend) else {
        return;
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    let port = listener.local_addr().expect("listener addr").port();

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));

    let spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: Vec::new(),
        deny_read_paths: Vec::new(),
        allow_network: false,
        enforce_file_tools: true,
    };

    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    let cmd = build_sandboxed_command(&spec, &ox_bin, "/bin/bash", &["-c", &script], &workdir)
        .expect("build no-network command");
    let out = run_sandboxed_output(cmd).await;
    drop(listener);
    assert!(
        !out.status.success(),
        "outbound TCP connection must fail when allow_network is false"
    );
}

async fn run_sandboxed_output(mut cmd: Command) -> Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn sandboxed child");
    match child
        .wait_with_bounded_output(None, Some(Duration::from_secs(10)), None, 64 * 1024)
        .await
        .expect("wait for sandboxed child")
    {
        ProcessOutput::Completed(output) => output,
        other => panic!("unexpected sandboxed child outcome: {other:?}"),
    }
}

fn available_backend() -> Option<SandboxBackend> {
    let probe = probe_backend();
    match probe.backend {
        SandboxBackend::Unavailable { .. } => None,
        backend => Some(backend),
    }
}

fn resolve_ox_bin(backend: &SandboxBackend) -> Option<PathBuf> {
    match backend {
        SandboxBackend::Seatbelt => Some(PathBuf::from("ox")),
        SandboxBackend::LinuxBwrapLandlock | SandboxBackend::LinuxLandlockOnly => {
            option_env!("CARGO_BIN_EXE_ox")
                .map(PathBuf::from)
                .filter(|p| p.is_file())
        }
        SandboxBackend::Unavailable { .. } => None,
    }
}

fn canonical_dir(path: &Path) -> PathBuf {
    fs::create_dir_all(path).expect("create test dir");
    fs::canonicalize(path).expect("canonicalize test dir")
}
