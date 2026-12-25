//! Linux hybrid sandbox backend combining `bwrap` mount isolation with Landlock and seccomp.

use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use landlock::{
    ABI, Access as _, AccessFs, CompatLevel, Compatible as _, PathBeneath, PathFd, Ruleset,
    RulesetAttr as _, RulesetCreatedAttr as _, RulesetStatus,
};
use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use tokio::process::Command;

use super::{
    SANDBOX_EXEC_FLAG, SPEC_FD_FLAG, SandboxBackend, SandboxProbe, collect_protected_ancestors,
    exec_command, run_probe_command,
};

const DEV_WRITE_PATHS: &[&str] = &["/dev/null", "/dev/zero", "/dev/tty", "/dev/full"];

/// Linux `EPERM` errno value returned by seccomp when blocking forbidden network sockets.
const LINUX_EPERM: u32 = 1;

/// Linux `AF_UNIX` address family constant (architecture-independent).
const AF_UNIX: u64 = 1;

#[cfg(target_arch = "x86_64")]
const SYS_SOCKET: i64 = 41;
#[cfg(target_arch = "x86_64")]
const SYS_SOCKETPAIR: i64 = 53;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_SOCKET: i64 = 198;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_SOCKETPAIR: i64 = 199;

/// `io_uring_setup` syscall number (425 across `x86_64`, `aarch64`, and `riscv64`).
const SYS_IO_URING_SETUP: i64 = 425;

#[derive(Debug, Clone)]
enum LinuxCapability {
    BwrapLandlock,
    LandlockOnly,
    Unavailable(String),
}

#[derive(Debug, Clone)]
struct LinuxProbe {
    capability: LinuxCapability,
    details: Vec<String>,
}

static CACHED_PROBE: OnceLock<LinuxProbe> = OnceLock::new();

/// Probes the Linux host for Landlock kernel support and `bwrap` availability (cached per process),
/// applying the requested `mode`.
pub(super) fn probe_backend_for(mode: LinuxSandboxBackend) -> SandboxProbe {
    let cached = cached_linux_probe();
    probe_for_capability(mode, &cached.capability, &cached.details)
}

/// Builds a [`Command`] wrapped in `bwrap` (when selected) and the `ox --sandbox-exec` trampoline.
pub(super) fn build_sandboxed_command(
    spec: &SandboxSpec,
    ox_bin: &Path,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> io::Result<Command> {
    let use_bwrap = select_use_bwrap(spec.linux_backend, &cached_linux_probe().capability)?;

    let mut spec_file = tempfile::tempfile()?;
    serde_json::to_writer(&mut spec_file, spec).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("failed to serialize sandbox spec: {err}"),
        )
    })?;
    spec_file.flush()?;
    spec_file.rewind()?;

    let mut cmd = if use_bwrap {
        let mut bwrap = Command::new("bwrap");
        bwrap.args(build_bwrap_argv(spec, ox_bin, program, args, cwd));
        bwrap
    } else {
        let mut trampoline = Command::new(ox_bin);
        trampoline
            .args([SANDBOX_EXEC_FLAG, SPEC_FD_FLAG, "0", "--"])
            .arg(program)
            .args(args)
            .current_dir(cwd);
        trampoline
    };

    cmd.stdin(Stdio::from(spec_file));
    Ok(cmd)
}

fn probe_for_capability(
    mode: LinuxSandboxBackend,
    capability: &LinuxCapability,
    base_details: &[String],
) -> SandboxProbe {
    let mut details = base_details.to_vec();
    let backend = match resolve_backend(mode, capability) {
        Ok(true) => SandboxBackend::LinuxBwrapLandlock,
        Ok(false) => {
            if mode == LinuxSandboxBackend::Landlock {
                details.push("linux_backend: landlock (bwrap disabled by config)".to_owned());
            }
            SandboxBackend::LinuxLandlockOnly
        }
        Err(reason) => SandboxBackend::Unavailable { reason },
    };
    SandboxProbe { backend, details }
}

fn select_use_bwrap(mode: LinuxSandboxBackend, capability: &LinuxCapability) -> io::Result<bool> {
    resolve_backend(mode, capability)
        .map_err(|reason| io::Error::new(ErrorKind::Unsupported, reason))
}

fn resolve_backend(
    mode: LinuxSandboxBackend,
    capability: &LinuxCapability,
) -> Result<bool, String> {
    match (mode, capability) {
        (
            LinuxSandboxBackend::Auto | LinuxSandboxBackend::Bwrap,
            LinuxCapability::BwrapLandlock,
        ) => Ok(true),
        (LinuxSandboxBackend::Auto, LinuxCapability::LandlockOnly)
        | (
            LinuxSandboxBackend::Landlock,
            LinuxCapability::BwrapLandlock | LinuxCapability::LandlockOnly,
        ) => Ok(false),
        (LinuxSandboxBackend::Bwrap, LinuxCapability::LandlockOnly) => Err(
            r#"bwrap is unavailable on this host (required by linux_backend = "bwrap")"#.to_owned(),
        ),
        (_, LinuxCapability::Unavailable(reason)) => Err(reason.clone()),
    }
}

/// Applies Landlock filesystem rules and optional seccomp network restrictions, then `exec`s
/// `program`.
pub(super) fn exec_sandboxed(
    spec: &SandboxSpec,
    program: &OsStr,
    args: &[OsString],
) -> io::Result<Infallible> {
    apply_landlock(spec)?;
    if !spec.allow_network {
        apply_network_seccomp()?;
    }
    Err(exec_command(program, args))
}

fn cached_linux_probe() -> &'static LinuxProbe {
    CACHED_PROBE.get_or_init(run_linux_probe)
}

fn run_linux_probe() -> LinuxProbe {
    let mut details = Vec::new();
    let landlock_ok = match probe_landlock() {
        Ok(()) => {
            details.push("landlock: kernel ruleset creation supported".to_owned());
            true
        }
        Err(reason) => {
            details.push(format!("landlock: unavailable ({reason})"));
            false
        }
    };

    let bwrap_ok = match probe_bwrap() {
        Ok(()) => {
            details.push("bwrap: user-namespace mount isolation available".to_owned());
            true
        }
        Err(reason) => {
            details.push(format!("bwrap: unavailable ({reason})"));
            false
        }
    };

    let capability = match (landlock_ok, bwrap_ok) {
        (true, true) => LinuxCapability::BwrapLandlock,
        (true, false) => LinuxCapability::LandlockOnly,
        (false, _) => {
            LinuxCapability::Unavailable("Landlock LSM is unavailable on this kernel".to_owned())
        }
    };

    LinuxProbe {
        capability,
        details,
    }
}

fn probe_landlock() -> Result<(), String> {
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .map_err(|err| err.to_string())?
        .create()
        .map_err(|err| err.to_string())?;
    drop(ruleset);
    Ok(())
}

fn probe_bwrap() -> Result<(), String> {
    match run_probe_command(
        "bwrap",
        &["--ro-bind", "/", "/", "--", "/usr/bin/env", "true"],
    ) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if stderr.is_empty() {
                Err(format!("probe exited with {}", output.status))
            } else {
                Err(stderr)
            }
        }
        Err(err) => Err(err.to_string()),
    }
}

fn build_bwrap_argv(
    spec: &SandboxSpec,
    ox_bin: &Path,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> Vec<OsString> {
    let mut bwrap_args: Vec<OsString> = [
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--dev-bind",
        "/dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    for root in &spec.writable_roots {
        if root.exists() {
            bwrap_args.push(OsString::from("--bind"));
            bwrap_args.push(root.as_os_str().to_os_string());
            bwrap_args.push(root.as_os_str().to_os_string());
        }
    }

    let existing_ro_paths: Vec<PathBuf> = spec
        .read_only_subpaths
        .iter()
        .filter(|path| path.exists())
        .cloned()
        .collect();
    let existing_deny_paths: Vec<PathBuf> = spec
        .deny_read_paths
        .iter()
        .filter(|path| path.exists())
        .cloned()
        .collect();
    let protected_paths: Vec<&Path> = existing_ro_paths
        .iter()
        .chain(&existing_deny_paths)
        .map(PathBuf::as_path)
        .collect();
    // Pin ancestor directories between each writable root and its protected subpaths as writable
    // mountpoints so Linux `rename(2)` returns `EBUSY` instead of moving the subtree aside.
    for ancestor in collect_protected_ancestors(
        &spec.writable_roots,
        existing_ro_paths.iter().chain(&existing_deny_paths),
    ) {
        if !protected_paths
            .iter()
            .any(|protected| ancestor.starts_with(protected))
        {
            bwrap_args.push(OsString::from("--bind"));
            bwrap_args.push(ancestor.as_os_str().to_os_string());
            bwrap_args.push(ancestor.as_os_str().to_os_string());
        }
    }
    for ro_path in &existing_ro_paths {
        bwrap_args.push(OsString::from("--ro-bind"));
        bwrap_args.push(ro_path.as_os_str().to_os_string());
        bwrap_args.push(ro_path.as_os_str().to_os_string());
    }
    for deny_path in &existing_deny_paths {
        if deny_path.is_dir() {
            bwrap_args.push(OsString::from("--tmpfs"));
            bwrap_args.push(deny_path.as_os_str().to_os_string());
        } else {
            bwrap_args.push(OsString::from("--ro-bind"));
            bwrap_args.push(OsString::from("/dev/null"));
            bwrap_args.push(deny_path.as_os_str().to_os_string());
        }
    }
    if !spec.allow_network {
        bwrap_args.push(OsString::from("--unshare-net"));
    }

    bwrap_args.push(OsString::from("--chdir"));
    bwrap_args.push(cwd.as_os_str().to_os_string());
    bwrap_args.push(OsString::from("--"));
    bwrap_args.push(ox_bin.as_os_str().to_os_string());
    bwrap_args.push(OsString::from(SANDBOX_EXEC_FLAG));
    bwrap_args.push(OsString::from(SPEC_FD_FLAG));
    bwrap_args.push(OsString::from("0"));
    bwrap_args.push(OsString::from("--"));
    bwrap_args.push(OsString::from(program));
    for arg in args {
        bwrap_args.push(OsString::from(arg));
    }
    bwrap_args
}

/// Applies Landlock allowlist rules for filesystem writes.
///
/// Landlock has no deny rules, so `read_only_subpaths`, ancestor rename protection, and
/// `deny_read_paths` are enforced by `bwrap` mounts rather than Landlock alone.
fn apply_landlock(spec: &SandboxSpec) -> io::Result<()> {
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(ABI::V5))
        .map_err(landlock_err)?
        .create()
        .map_err(landlock_err)?;

    let root_fd = PathFd::new("/").map_err(landlock_err)?;
    ruleset = ruleset
        .add_rule(PathBeneath::new(root_fd, AccessFs::from_read(ABI::V5)))
        .map_err(landlock_err)?;

    for root in &spec.writable_roots {
        if !root.exists() {
            continue;
        }
        let access = if root.is_dir() {
            AccessFs::from_all(ABI::V5)
        } else {
            AccessFs::from_file(ABI::V5)
        };
        if let Ok(fd) = PathFd::new(root) {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, access))
                .map_err(landlock_err)?;
        }
    }

    let dev_write_access = AccessFs::from_write(ABI::V5) & AccessFs::from_file(ABI::V5);
    for dev_path in DEV_WRITE_PATHS {
        if let Ok(fd) = PathFd::new(dev_path) {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, dev_write_access))
                .map_err(landlock_err)?;
        }
    }

    let status = ruleset.restrict_self().map_err(landlock_err)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "Landlock ruleset was not enforced by the running kernel",
        ));
    }
    Ok(())
}

fn apply_network_seccomp() -> io::Result<()> {
    let bpf = build_network_seccomp_filter()?;
    seccompiler::apply_filter(&bpf).map_err(seccomp_err)?;
    Ok(())
}

fn build_network_seccomp_filter() -> io::Result<BpfProgram> {
    let arch: TargetArch = std::env::consts::ARCH.try_into().map_err(|err| {
        io::Error::new(
            ErrorKind::Unsupported,
            format!("unsupported seccomp target architecture: {err:?}"),
        )
    })?;

    let non_unix_socket_rule = SeccompRule::new(vec![
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, AF_UNIX)
            .map_err(seccomp_err)?,
    ])
    .map_err(seccomp_err)?;

    let non_unix_socketpair_rule = SeccompRule::new(vec![
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, AF_UNIX)
            .map_err(seccomp_err)?,
    ])
    .map_err(seccomp_err)?;

    let filter = SeccompFilter::new(
        [
            (SYS_SOCKET, vec![non_unix_socket_rule]),
            (SYS_SOCKETPAIR, vec![non_unix_socketpair_rule]),
            (SYS_IO_URING_SETUP, Vec::new()),
        ]
        .into_iter()
        .collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(LINUX_EPERM),
        arch,
    )
    .map_err(seccomp_err)?;

    filter.try_into().map_err(seccomp_err)
}

fn landlock_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("landlock error: {err}"))
}

fn seccomp_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("seccomp error: {err}"))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;

    use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
    use tempfile::TempDir;

    use super::{
        LinuxCapability, SandboxBackend, build_bwrap_argv, build_network_seccomp_filter,
        probe_for_capability, select_use_bwrap,
    };

    #[test]
    fn build_bwrap_argv_maps_existing_paths_masks_secrets_and_toggles_network() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        let git_dir = workdir.join(".git");
        let hooks = git_dir.join("hooks");
        let secret_dir = dir.path().join("ssh");
        let secret_file = dir.path().join("netrc");
        let missing = dir.path().join("does-not-exist");

        fs::create_dir_all(&hooks).expect("create hooks");
        fs::create_dir_all(&secret_dir).expect("create secret dir");
        fs::write(&secret_file, "secret").expect("write secret file");

        let spec = SandboxSpec {
            workdir: workdir.clone(),
            writable_roots: vec![workdir.clone(), missing.clone()],
            read_only_subpaths: vec![hooks.clone(), missing.clone()],
            deny_read_paths: vec![secret_dir.clone(), secret_file.clone(), missing.clone()],
            allow_network: false,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };

        let argv = build_bwrap_argv(
            &spec,
            Path::new("/usr/bin/ox"),
            "/bin/sh",
            &["-c", "true"],
            &workdir,
        );
        let contains_pair = |flag: &str, path: &Path| {
            argv.windows(2)
                .any(|w| w[0] == flag && w[1] == path.as_os_str())
        };
        let triple_pos = |flag: &str, src: &Path, dst: &Path| {
            argv.windows(3)
                .position(|w| w[0] == flag && w[1] == src.as_os_str() && w[2] == dst.as_os_str())
        };

        let workdir_pos = triple_pos("--bind", &workdir, &workdir).expect("workdir bind");
        let git_pos = triple_pos("--bind", &git_dir, &git_dir).expect("ancestor bind");
        let hooks_pos = triple_pos("--ro-bind", &hooks, &hooks).expect("hooks ro-bind");
        assert!(workdir_pos < git_pos);
        assert!(git_pos < hooks_pos);
        assert!(contains_pair("--tmpfs", &secret_dir));
        assert!(triple_pos("--ro-bind", Path::new("/dev/null"), &secret_file).is_some());
        assert!(!argv.iter().any(|arg| arg == missing.as_os_str()));
        assert!(argv.contains(&OsString::from("--unshare-net")));

        let allow_net_spec = SandboxSpec {
            allow_network: true,
            ..spec
        };
        let allow_net_argv = build_bwrap_argv(
            &allow_net_spec,
            Path::new("/usr/bin/ox"),
            "/bin/sh",
            &["-c", "true"],
            &workdir,
        );
        assert!(!allow_net_argv.contains(&OsString::from("--unshare-net")));
    }

    #[test]
    fn build_bwrap_argv_pins_ancestors_for_deny_read_paths_without_reopening_protected_subtrees() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        let nested_dir = workdir.join("nested");
        let secrets_dir = nested_dir.join("secrets");
        let token_file = secrets_dir.join("token");
        let ro_root = workdir.join(".git");
        let ro_sub = ro_root.join("sub");
        let ro_secret = ro_sub.join("secret");
        let deny_dir = workdir.join("vault");
        let deny_inner = deny_dir.join("inner");
        let deny_key = deny_inner.join("key");

        fs::create_dir_all(&secrets_dir).expect("create secrets dir");
        fs::write(&token_file, "tok").expect("write token");
        fs::create_dir_all(&ro_sub).expect("create ro sub");
        fs::write(&ro_secret, "sec").expect("write ro secret");
        fs::create_dir_all(&deny_inner).expect("create deny inner");
        fs::write(&deny_key, "key").expect("write deny key");

        let spec = SandboxSpec {
            workdir: workdir.clone(),
            writable_roots: vec![workdir.clone()],
            read_only_subpaths: vec![ro_root.clone()],
            deny_read_paths: vec![
                token_file.clone(),
                ro_secret.clone(),
                deny_dir.clone(),
                deny_key.clone(),
            ],
            allow_network: true,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };

        let argv = build_bwrap_argv(
            &spec,
            Path::new("/usr/bin/ox"),
            "/bin/sh",
            &["-c", "true"],
            &workdir,
        );
        let triple_pos = |flag: &str, src: &Path, dst: &Path| {
            argv.windows(3)
                .position(|w| w[0] == flag && w[1] == src.as_os_str() && w[2] == dst.as_os_str())
        };

        let workdir_pos = triple_pos("--bind", &workdir, &workdir).expect("workdir bind");
        let nested_pos = triple_pos("--bind", &nested_dir, &nested_dir).expect("nested bind");
        let secrets_pos = triple_pos("--bind", &secrets_dir, &secrets_dir).expect("secrets bind");
        let token_pos =
            triple_pos("--ro-bind", Path::new("/dev/null"), &token_file).expect("token mask");
        assert!(workdir_pos < nested_pos);
        assert!(nested_pos < secrets_pos);
        assert!(secrets_pos < token_pos);

        assert!(
            triple_pos("--bind", &ro_root, &ro_root).is_none(),
            "read-only root must not receive writable --bind"
        );
        assert!(
            triple_pos("--bind", &ro_sub, &ro_sub).is_none(),
            "ancestor beneath read-only root must not receive writable --bind"
        );
        assert!(
            triple_pos("--bind", &deny_dir, &deny_dir).is_none(),
            "denied directory must not receive writable --bind"
        );
        assert!(
            triple_pos("--bind", &deny_inner, &deny_inner).is_none(),
            "ancestor beneath denied directory must not receive writable --bind"
        );
    }

    #[test]
    fn build_network_seccomp_filter_compiles_bpf_program() {
        let bpf = build_network_seccomp_filter().expect("compile seccomp BPF filter");
        assert_ne!(bpf, [] as [seccompiler::sock_filter; 0]);
    }

    #[test]
    fn probe_and_select_honor_linux_backend_modes() {
        let both = LinuxCapability::BwrapLandlock;
        let ll_only = LinuxCapability::LandlockOnly;
        let none = LinuxCapability::Unavailable("no landlock".to_owned());

        let cases = [
            (
                LinuxSandboxBackend::Auto,
                &both,
                Some(true),
                Some(SandboxBackend::LinuxBwrapLandlock),
                false,
            ),
            (
                LinuxSandboxBackend::Auto,
                &ll_only,
                Some(false),
                Some(SandboxBackend::LinuxLandlockOnly),
                false,
            ),
            (LinuxSandboxBackend::Auto, &none, None, None, false),
            (
                LinuxSandboxBackend::Landlock,
                &both,
                Some(false),
                Some(SandboxBackend::LinuxLandlockOnly),
                true,
            ),
            (
                LinuxSandboxBackend::Landlock,
                &ll_only,
                Some(false),
                Some(SandboxBackend::LinuxLandlockOnly),
                true,
            ),
            (LinuxSandboxBackend::Landlock, &none, None, None, false),
            (
                LinuxSandboxBackend::Bwrap,
                &both,
                Some(true),
                Some(SandboxBackend::LinuxBwrapLandlock),
                false,
            ),
            (LinuxSandboxBackend::Bwrap, &ll_only, None, None, false),
            (LinuxSandboxBackend::Bwrap, &none, None, None, false),
        ];

        for (mode, cap, expected_bwrap, expected_backend, expect_disabled_detail) in cases {
            let probe = probe_for_capability(mode, cap, &[]);
            match expected_backend {
                Some(expected) => assert_eq!(probe.backend, expected),
                None => assert!(matches!(probe.backend, SandboxBackend::Unavailable { .. })),
            }
            assert_eq!(
                probe
                    .details
                    .iter()
                    .any(|d| d == "linux_backend: landlock (bwrap disabled by config)"),
                expect_disabled_detail
            );
            match expected_bwrap {
                Some(flag) => assert_eq!(select_use_bwrap(mode, cap).expect("select"), flag),
                None => assert_eq!(
                    select_use_bwrap(mode, cap)
                        .expect_err("must fail closed")
                        .kind(),
                    std::io::ErrorKind::Unsupported
                ),
            }
        }
    }
}
