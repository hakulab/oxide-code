//! macOS Seatbelt (`/usr/bin/sandbox-exec`) sandbox backend using parameterized SBPL profiles.

use std::convert::Infallible;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use ox_protocol::sandbox::SandboxSpec;
use tokio::process::Command;

use super::{SandboxBackend, SandboxProbe, exec_command, run_probe_command};

const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

/// Probes whether `/usr/bin/sandbox-exec` exists and can execute a minimal SBPL profile.
pub(super) fn probe_backend() -> SandboxProbe {
    if !Path::new(SANDBOX_EXEC_PATH).is_file() {
        return SandboxProbe {
            backend: SandboxBackend::Unavailable {
                reason: format!("{SANDBOX_EXEC_PATH} not found"),
            },
            details: Vec::new(),
        };
    }

    match run_probe_command(
        SANDBOX_EXEC_PATH,
        &["-p", "(version 1)(allow default)", "/usr/bin/true"],
    ) {
        Ok(output) if output.status.success() => SandboxProbe {
            backend: SandboxBackend::Seatbelt,
            details: vec![format!("seatbelt: {SANDBOX_EXEC_PATH} available")],
        },
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let reason = if stderr.is_empty() {
                format!("{SANDBOX_EXEC_PATH} probe exited with {}", output.status)
            } else {
                format!("{SANDBOX_EXEC_PATH} probe failed: {stderr}")
            };
            SandboxProbe {
                backend: SandboxBackend::Unavailable { reason },
                details: Vec::new(),
            }
        }
        Err(err) => SandboxProbe {
            backend: SandboxBackend::Unavailable {
                reason: format!("failed to execute {SANDBOX_EXEC_PATH}: {err}"),
            },
            details: Vec::new(),
        },
    }
}

/// Builds a [`Command`] that invokes `/usr/bin/sandbox-exec` with a parameterized SBPL profile.
pub(super) fn build_sandboxed_command(
    spec: &SandboxSpec,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> Command {
    let mut cmd = Command::new(SANDBOX_EXEC_PATH);
    for arg in build_seatbelt_argv(spec, program, args) {
        cmd.arg(arg);
    }
    cmd.current_dir(cwd);
    cmd
}

/// Synchronously replaces the current process with `/usr/bin/sandbox-exec` enforcing `spec`.
pub(super) fn exec_sandboxed(
    spec: &SandboxSpec,
    program: &str,
    args: &[String],
) -> io::Result<Infallible> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let exec_args = build_seatbelt_argv(spec, program, &arg_refs);
    Err(exec_command(SANDBOX_EXEC_PATH, &exec_args))
}

fn build_seatbelt_argv(spec: &SandboxSpec, program: &str, args: &[&str]) -> Vec<OsString> {
    let (profile, params) = build_seatbelt_profile(spec);
    let mut exec_args = Vec::with_capacity(2 + params.len() * 2 + 1 + args.len());
    exec_args.push(OsString::from("-p"));
    exec_args.push(OsString::from(profile));
    for (key, value) in params {
        exec_args.push(OsString::from("-D"));
        let mut binding = OsString::from(key);
        binding.push("=");
        binding.push(value);
        exec_args.push(binding);
    }
    exec_args.push(OsString::from(program));
    for arg in args {
        exec_args.push(OsString::from(arg));
    }
    exec_args
}

/// Generates a parameterized Seatbelt SBPL profile and its `-D KEY=VALUE` parameter bindings.
///
/// Every path from `spec` is passed via `-D` parameters rather than interpolated into the profile
/// text so paths containing quotes, parentheses, or newlines cannot inject SBPL rules.
fn build_seatbelt_profile(spec: &SandboxSpec) -> (String, Vec<(String, OsString)>) {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec*)\n\
         (allow process-fork)\n\
         (allow process-info* (target same-sandbox))\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow ipc-posix-shm*)\n\
         (allow pseudo-tty)\n\
         (allow file-read-metadata)\n\
         (allow file-ioctl\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/zero\")\n\
           (literal \"/dev/tty\")\n\
           (literal \"/dev/dtracehelper\"))\n\
         (allow file-read*)\n\
         (allow file-write*\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/zero\")\n\
           (literal \"/dev/tty\")\n\
           (literal \"/dev/dtracehelper\"))\n",
    );

    let mut params = Vec::new();
    let mut ro_keys = Vec::with_capacity(spec.read_only_subpaths.len());
    for (idx, ro_path) in spec.read_only_subpaths.iter().enumerate() {
        let key = format!("RO_SUBPATH_{idx}");
        params.push((key.clone(), ro_path.as_os_str().to_os_string()));
        ro_keys.push(key);
    }

    for (idx, root) in spec.writable_roots.iter().enumerate() {
        let key = format!("WRITABLE_ROOT_{idx}");
        params.push((key.clone(), root.as_os_str().to_os_string()));
        if ro_keys.is_empty() {
            _ = writeln!(profile, "(allow file-write* (subpath (param \"{key}\")))");
        } else {
            _ = writeln!(profile, "(allow file-write*");
            _ = writeln!(profile, "  (require-all");
            _ = writeln!(profile, "    (subpath (param \"{key}\"))");
            for ro_key in &ro_keys {
                _ = writeln!(profile, "    (require-not (subpath (param \"{ro_key}\")))");
            }
            _ = writeln!(profile, "  ))");
        }
    }

    for ro_key in &ro_keys {
        _ = writeln!(profile, "(deny file-write* (subpath (param \"{ro_key}\")))");
    }

    for (idx, deny_path) in spec.deny_read_paths.iter().enumerate() {
        let key = format!("DENY_READ_{idx}");
        params.push((key.clone(), deny_path.as_os_str().to_os_string()));
        _ = writeln!(profile, "(deny file-read* (subpath (param \"{key}\")))");
        _ = writeln!(profile, "(deny file-write* (subpath (param \"{key}\")))");
    }

    if spec.allow_network {
        profile.push_str("(allow network*)\n(allow system-socket)\n");
    } else {
        profile.push_str(
            "(allow network-outbound (local unix-socket))\n\
             (allow network-inbound (local unix-socket))\n\
             (allow network-bind (local unix-socket))\n",
        );
    }

    (profile, params)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use ox_protocol::sandbox::SandboxSpec;

    use super::{build_seatbelt_argv, build_seatbelt_profile};

    #[test]
    fn seatbelt_profile_parameterizes_paths_and_toggles_network() {
        let tricky_path = PathBuf::from("/tmp/work \"quoted\" (paren)");
        let spec = SandboxSpec {
            workdir: tricky_path.clone(),
            writable_roots: vec![tricky_path.clone()],
            read_only_subpaths: vec![tricky_path.join(".git/hooks")],
            deny_read_paths: vec![PathBuf::from("/Users/test/.ssh")],
            allow_network: false,
            enforce_file_tools: true,
        };

        let (profile, params) = build_seatbelt_profile(&spec);
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(subpath (param \"WRITABLE_ROOT_0\"))"));
        assert!(profile.contains("(require-not (subpath (param \"RO_SUBPATH_0\")))"));
        assert!(profile.contains("(deny file-write* (subpath (param \"RO_SUBPATH_0\")))"));
        assert!(profile.contains("(deny file-read* (subpath (param \"DENY_READ_0\")))"));
        assert!(profile.contains("(deny file-write* (subpath (param \"DENY_READ_0\")))"));
        assert!(!profile.contains("quoted"));
        assert!(!profile.contains("(allow network*)"));
        assert!(profile.contains("(allow network-outbound (local unix-socket))"));

        assert_eq!(
            params,
            vec![
                (
                    "RO_SUBPATH_0".to_owned(),
                    OsString::from("/tmp/work \"quoted\" (paren)/.git/hooks")
                ),
                (
                    "WRITABLE_ROOT_0".to_owned(),
                    OsString::from("/tmp/work \"quoted\" (paren)")
                ),
                ("DENY_READ_0".to_owned(), OsString::from("/Users/test/.ssh")),
            ]
        );

        let argv = build_seatbelt_argv(&spec, "/bin/echo", &["hi"]);
        assert_eq!(argv[0], OsString::from("-p"));
        assert!(argv.contains(&OsString::from("-D")));
        assert_eq!(argv[argv.len() - 2], OsString::from("/bin/echo"));
        assert_eq!(argv[argv.len() - 1], OsString::from("hi"));
    }

    #[test]
    fn seatbelt_profile_allows_network_when_enabled() {
        let spec = SandboxSpec {
            workdir: PathBuf::from("/tmp/work"),
            writable_roots: vec![PathBuf::from("/tmp/work")],
            read_only_subpaths: Vec::new(),
            deny_read_paths: Vec::new(),
            allow_network: true,
            enforce_file_tools: true,
        };

        let (profile, _) = build_seatbelt_profile(&spec);
        assert!(profile.contains("(allow network*)"));
        assert!(profile.contains("(allow system-socket)"));
        assert!(!profile.contains("(require-not"));
    }
}
