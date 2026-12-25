//! Live host OS sandbox and `--sandbox-exec` trampoline integration tests.
//!
//! Tests skip gracefully when [`probe_backend`] reports [`SandboxBackend::Unavailable`].

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ox_sys::sandbox::{
    SANDBOX_EXEC_FLAG, SPEC_FD_FLAG, SandboxBackend, build_sandboxed_command, probe_backend,
};
use tempfile::TempDir;
use tokio::process::Command;

#[tokio::test]
async fn sandbox_allows_workdir_writes_and_blocks_outside_writes() {
    if available_backend().is_none() {
        return;
    }
    let ox_bin = ox_bin_path();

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
        linux_backend: LinuxSandboxBackend::Auto,
    };

    let allowed_file = workdir.join("ok.txt");
    let allow_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/bin/sh",
        &[
            "-c",
            &format!("printf hello > '{}'", allowed_file.display()),
        ],
        &workdir,
    )
    .expect("build allow command");
    let allow_out = run_sandboxed_output(allow_cmd, None).await;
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
        ox_bin,
        "/bin/sh",
        &["-c", &format!("printf nope > '{}'", denied_file.display())],
        &workdir,
    )
    .expect("build deny command");
    let deny_out = run_sandboxed_output(deny_cmd, None).await;
    assert!(
        !deny_out.status.success(),
        "writing outside writable_roots must fail"
    );
    assert!(!denied_file.exists(), "outside file must not be created");
}

#[tokio::test]
async fn sandbox_blocks_writes_to_read_only_subpaths_and_ancestor_renames() {
    let Some(backend) = available_backend() else {
        return;
    };
    if matches!(backend, SandboxBackend::LinuxLandlockOnly) {
        return;
    }
    let ox_bin = ox_bin_path();

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let git_dir = canonical_dir(&workdir.join(".git"));
    let hooks_dir = canonical_dir(&git_dir.join("hooks"));

    let spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: vec![hooks_dir.clone()],
        deny_read_paths: Vec::new(),
        allow_network: true,
        enforce_file_tools: true,
        linux_backend: LinuxSandboxBackend::Auto,
    };

    let sibling_file = workdir.join("sibling.txt");
    let sibling_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/bin/sh",
        &["-c", &format!("printf ok > '{}'", sibling_file.display())],
        &workdir,
    )
    .expect("build sibling command");
    let sibling_out = run_sandboxed_output(sibling_cmd, None).await;
    assert!(
        sibling_out.status.success(),
        "writing sibling file in workdir must succeed: stderr={}",
        String::from_utf8_lossy(&sibling_out.stderr)
    );

    let hook_file = hooks_dir.join("pre-commit");
    let hook_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/bin/sh",
        &["-c", &format!("printf evil > '{}'", hook_file.display())],
        &workdir,
    )
    .expect("build ro subpath command");
    let hook_out = run_sandboxed_output(hook_cmd, None).await;
    assert!(
        !hook_out.status.success(),
        "writing inside read_only_subpaths must fail"
    );
    assert!(!hook_file.exists(), "protected hook file must not exist");

    // Positive control: `mv` inside writable workdir must succeed via `/usr/bin/env mv` so the
    // negative `.git` rename test below cannot falsely pass due to a missing binary path.
    let mv_src = workdir.join("mv-src.txt");
    let mv_dst = workdir.join("mv-dst.txt");
    fs::write(&mv_src, "movable").expect("write mv control file");
    let mv_ok_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/usr/bin/env",
        &[
            "mv",
            mv_src.to_str().expect("utf8 mv src"),
            mv_dst.to_str().expect("utf8 mv dst"),
        ],
        &workdir,
    )
    .expect("build positive mv command");
    let mv_ok_out = run_sandboxed_output(mv_ok_cmd, None).await;
    assert!(
        mv_ok_out.status.success(),
        "renaming normal file inside workdir must succeed: stderr={}",
        String::from_utf8_lossy(&mv_ok_out.stderr)
    );
    assert!(!mv_src.exists() && mv_dst.exists());

    let renamed_git = workdir.join(".git-renamed");
    let rename_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/usr/bin/env",
        &[
            "mv",
            git_dir.to_str().expect("utf8 git dir"),
            renamed_git.to_str().expect("utf8 renamed git"),
        ],
        &workdir,
    )
    .expect("build rename command");
    let rename_out = run_sandboxed_output(rename_cmd, None).await;
    assert!(
        !rename_out.status.success(),
        "renaming ancestor directory .git must fail"
    );
    assert!(git_dir.exists(), ".git directory must remain in place");
    assert!(!renamed_git.exists(), ".git must not be renamed");
}

#[tokio::test]
async fn sandbox_blocks_reads_inside_deny_read_paths() {
    let Some(backend) = available_backend() else {
        return;
    };
    if matches!(backend, SandboxBackend::LinuxLandlockOnly) {
        return;
    }
    let ox_bin = ox_bin_path();

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let normal_file = workdir.join("readme.txt");
    fs::write(&normal_file, "PUBLIC-CONTENT").expect("write normal file");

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
        linux_backend: LinuxSandboxBackend::Auto,
    };

    let read_ok_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/bin/sh",
        &["-c", &format!("cat '{}'", normal_file.display())],
        &workdir,
    )
    .expect("build positive read command");
    let read_ok_out = run_sandboxed_output(read_ok_cmd, None).await;
    assert!(
        read_ok_out.status.success(),
        "reading normal workdir file must succeed"
    );
    assert_eq!(
        String::from_utf8_lossy(&read_ok_out.stdout),
        "PUBLIC-CONTENT"
    );

    let read_deny_cmd = build_sandboxed_command(
        &spec,
        ox_bin,
        "/bin/sh",
        &["-c", &format!("cat '{}'", secret_file.display())],
        &workdir,
    )
    .expect("build deny_read command");
    let read_deny_out = run_sandboxed_output(read_deny_cmd, None).await;
    assert!(
        !read_deny_out.status.success(),
        "reading inside deny_read_paths must fail"
    );
    assert!(
        !String::from_utf8_lossy(&read_deny_out.stdout).contains("PRIVATE-KEY-SENTINEL"),
        "secret contents must not leak to stdout"
    );
}

#[tokio::test]
async fn sandbox_blocks_outbound_tcp_when_network_disabled() {
    if available_backend().is_none() {
        return;
    }
    let ox_bin = ox_bin_path();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    let port = listener.local_addr().expect("listener addr").port();

    let dir = TempDir::new().expect("tempdir");
    let workdir = canonical_dir(&dir.path().join("work"));
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");

    let allow_spec = SandboxSpec {
        workdir: workdir.clone(),
        writable_roots: vec![workdir.clone()],
        read_only_subpaths: Vec::new(),
        deny_read_paths: Vec::new(),
        allow_network: true,
        enforce_file_tools: true,
        linux_backend: LinuxSandboxBackend::Auto,
    };
    let allow_cmd = build_sandboxed_command(
        &allow_spec,
        ox_bin,
        "/usr/bin/env",
        &["bash", "-c", &script],
        &workdir,
    )
    .expect("build allow-network command");
    let allow_out = run_sandboxed_output(allow_cmd, None).await;
    assert!(
        allow_out.status.success(),
        "outbound TCP must succeed when allow_network is true: stderr={}",
        String::from_utf8_lossy(&allow_out.stderr)
    );

    let deny_spec = SandboxSpec {
        allow_network: false,
        ..allow_spec
    };
    let benign_cmd = build_sandboxed_command(
        &deny_spec,
        ox_bin,
        "/bin/sh",
        &["-c", "printf benign"],
        &workdir,
    )
    .expect("build benign no-network command");
    let benign_out = run_sandboxed_output(benign_cmd, None).await;
    assert!(
        benign_out.status.success(),
        "benign command must still succeed with allow_network = false"
    );
    assert_eq!(String::from_utf8_lossy(&benign_out.stdout), "benign");

    let deny_cmd = build_sandboxed_command(
        &deny_spec,
        ox_bin,
        "/usr/bin/env",
        &["bash", "-c", &script],
        &workdir,
    )
    .expect("build no-network command");
    let deny_out = run_sandboxed_output(deny_cmd, None).await;
    drop(listener);
    assert!(
        !deny_out.status.success(),
        "outbound TCP connection must fail when allow_network is false"
    );
}

#[tokio::test]
async fn sandbox_exec_trampoline_reads_spec_redirects_stdin_and_reports_errors() {
    if available_backend().is_none() {
        return;
    }
    let ox_bin = ox_bin_path();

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
        linux_backend: LinuxSandboxBackend::Auto,
    };
    let spec_json = serde_json::to_vec(&spec).expect("serialize spec");

    let mut stdin_cmd = Command::new(ox_bin);
    stdin_cmd
        .args([
            SANDBOX_EXEC_FLAG,
            SPEC_FD_FLAG,
            "0",
            "--",
            "/usr/bin/env",
            "cat",
        ])
        .current_dir(&workdir)
        .stdin(Stdio::piped());
    let stdin_out = run_sandboxed_output(stdin_cmd, Some(&spec_json)).await;
    assert!(
        stdin_out.status.success(),
        "trampoline must succeed with valid spec JSON: stderr={}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    assert_eq!(
        stdin_out.stdout,
        Vec::<u8>::new(),
        "trampoline must redirect child stdin to /dev/null"
    );

    let denied_file = outside.join("trampoline-escape.txt");
    let mut enforce_cmd = Command::new(ox_bin);
    enforce_cmd
        .args([
            SANDBOX_EXEC_FLAG,
            SPEC_FD_FLAG,
            "0",
            "--",
            "/bin/sh",
            "-c",
            &format!("printf nope > '{}'", denied_file.display()),
        ])
        .current_dir(&workdir)
        .stdin(Stdio::piped());
    let enforce_out = run_sandboxed_output(enforce_cmd, Some(&spec_json)).await;
    assert!(
        !enforce_out.status.success(),
        "trampoline must enforce sandbox boundaries"
    );
    assert!(!denied_file.exists());

    let mut bad_fd_cmd = Command::new(ox_bin);
    bad_fd_cmd
        .args([
            SANDBOX_EXEC_FLAG,
            SPEC_FD_FLAG,
            "9",
            "--",
            "/usr/bin/env",
            "true",
        ])
        .stdin(Stdio::null());
    let bad_fd_out = run_sandboxed_output(bad_fd_cmd, None).await;
    assert!(
        !bad_fd_out.status.success(),
        "non-zero --spec-fd must exit non-zero"
    );

    let mut missing_flag_cmd = Command::new(ox_bin);
    missing_flag_cmd
        .args([SANDBOX_EXEC_FLAG, "--", "/usr/bin/env", "true"])
        .stdin(Stdio::null());
    let missing_flag_out = run_sandboxed_output(missing_flag_cmd, None).await;
    assert!(
        !missing_flag_out.status.success(),
        "missing --spec-fd flag must exit non-zero"
    );
}

fn available_backend() -> Option<SandboxBackend> {
    let probe = probe_backend();
    match probe.backend {
        SandboxBackend::Unavailable { .. } => None,
        backend => Some(backend),
    }
}

fn ox_bin_path() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_ox"))
}

fn canonical_dir(path: &Path) -> PathBuf {
    fs::create_dir_all(path).expect("create test dir");
    fs::canonicalize(path).expect("canonicalize test dir")
}

async fn run_sandboxed_output(mut cmd: Command, stdin_bytes: Option<&[u8]>) -> Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ProcessGroupChild::spawn(&mut cmd).expect("spawn sandboxed child");
    match child
        .wait_with_bounded_output(stdin_bytes, Some(Duration::from_secs(10)), None, 64 * 1024)
        .await
        .expect("wait for sandboxed child")
    {
        ProcessOutput::Completed(output) => output,
        other => panic!("unexpected sandboxed child outcome: {other:?}"),
    }
}
