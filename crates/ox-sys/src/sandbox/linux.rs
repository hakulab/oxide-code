//! Linux hybrid sandbox backend combining `bwrap` mount isolation with Landlock and seccomp.

use std::convert::Infallible;
use std::io::{self, ErrorKind, Seek as _, Write as _};
use std::path::Path;
use std::process::Stdio;

use landlock::{
    ABI, Access as _, AccessFs, CompatLevel, Compatible as _, PathBeneath, PathFd, Ruleset,
    RulesetAttr as _, RulesetCreatedAttr as _, RulesetStatus,
};
use ox_protocol::sandbox::SandboxSpec;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use tokio::process::Command;

use super::{SandboxBackend, SandboxProbe, exec_command, run_probe_command};

const DEV_WRITE_PATHS: &[&str] = &["/dev/null", "/dev/zero", "/dev/tty", "/dev/full"];

/// Linux `EPERM` errno value returned by seccomp when blocking forbidden network sockets.
const LINUX_EPERM: u32 = 1;

/// Linux socket address family constants (architecture-independent).
const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const AF_INET6: u64 = 10;
const AF_PACKET: u64 = 17;
const AF_VSOCK: u64 = 40;

#[cfg(target_arch = "x86_64")]
const SYS_SOCKET: i64 = 41;
#[cfg(target_arch = "x86_64")]
const SYS_SOCKETPAIR: i64 = 53;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_SOCKET: i64 = 198;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_SOCKETPAIR: i64 = 199;

/// Probes the Linux host for Landlock kernel support and `bwrap` availability.
pub(super) fn probe_backend() -> SandboxProbe {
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

    let backend = match (landlock_ok, bwrap_ok) {
        (true, true) => SandboxBackend::LinuxBwrapLandlock,
        (true, false) => SandboxBackend::LinuxLandlockOnly,
        (false, _) => SandboxBackend::Unavailable {
            reason: "Landlock LSM is unavailable on this kernel".to_owned(),
        },
    };

    SandboxProbe { backend, details }
}

/// Builds a [`Command`] wrapped in `bwrap` (when available) and the `ox --sandbox-exec` trampoline.
pub(super) fn build_sandboxed_command(
    spec: &SandboxSpec,
    ox_bin: &Path,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> io::Result<Command> {
    let probe = probe_backend();
    let use_bwrap = match probe.backend {
        SandboxBackend::LinuxBwrapLandlock => true,
        SandboxBackend::LinuxLandlockOnly => false,
        SandboxBackend::Seatbelt => {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "unexpected macOS backend on Linux",
            ));
        }
        SandboxBackend::Unavailable { reason } => {
            return Err(io::Error::new(ErrorKind::Unsupported, reason));
        }
    };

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
        bwrap
            .arg("--die-with-parent")
            .args(["--ro-bind", "/", "/"])
            .args(["--dev-bind", "/dev", "/dev"])
            .args(["--proc", "/proc"]);

        for root in &spec.writable_roots {
            if root.exists() {
                bwrap.arg("--bind").arg(root).arg(root);
            }
        }
        for ro_path in &spec.read_only_subpaths {
            if ro_path.exists() {
                bwrap.arg("--ro-bind").arg(ro_path).arg(ro_path);
            }
        }
        for deny_path in &spec.deny_read_paths {
            if deny_path.is_dir() {
                bwrap.arg("--tmpfs").arg(deny_path);
            } else if deny_path.exists() {
                bwrap.arg("--ro-bind").arg("/dev/null").arg(deny_path);
            }
        }
        if !spec.allow_network {
            bwrap.arg("--unshare-net");
        }
        bwrap
            .arg("--chdir")
            .arg(cwd)
            .arg("--")
            .arg(ox_bin)
            .args(["--sandbox-exec", "--spec-fd", "0", "--"])
            .arg(program)
            .args(args);
        bwrap
    } else {
        let mut trampoline = Command::new(ox_bin);
        trampoline
            .args(["--sandbox-exec", "--spec-fd", "0", "--"])
            .arg(program)
            .args(args)
            .current_dir(cwd);
        trampoline
    };

    cmd.stdin(Stdio::from(spec_file));
    Ok(cmd)
}

/// Applies Landlock filesystem rules and optional seccomp network restrictions, then `exec`s
/// `program`.
pub(super) fn exec_sandboxed(
    spec: &SandboxSpec,
    program: &str,
    args: &[String],
) -> io::Result<Infallible> {
    apply_landlock(spec)?;
    if !spec.allow_network {
        apply_network_seccomp()?;
    }
    Err(exec_command(program, args))
}

fn probe_landlock() -> Result<(), String> {
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(ABI::V5))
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
    let arch: TargetArch = std::env::consts::ARCH.try_into().map_err(|err| {
        io::Error::new(
            ErrorKind::Unsupported,
            format!("unsupported seccomp target architecture: {err:?}"),
        )
    })?;

    let socket_rules = [AF_INET, AF_INET6, AF_PACKET, AF_VSOCK]
        .into_iter()
        .map(|family| {
            SeccompRule::new(vec![
                SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, family)
                    .map_err(seccomp_err)?,
            ])
            .map_err(seccomp_err)
        })
        .collect::<io::Result<Vec<_>>>()?;

    let socketpair_rule = SeccompRule::new(vec![
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, AF_UNIX)
            .map_err(seccomp_err)?,
    ])
    .map_err(seccomp_err)?;

    let filter = SeccompFilter::new(
        [
            (SYS_SOCKET, socket_rules),
            (SYS_SOCKETPAIR, vec![socketpair_rule]),
        ]
        .into_iter()
        .collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(LINUX_EPERM),
        arch,
    )
    .map_err(seccomp_err)?;

    let bpf: BpfProgram = filter.try_into().map_err(seccomp_err)?;
    seccompiler::apply_filter(&bpf).map_err(seccomp_err)?;
    Ok(())
}

fn landlock_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("landlock error: {err}"))
}

fn seccomp_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("seccomp error: {err}"))
}
