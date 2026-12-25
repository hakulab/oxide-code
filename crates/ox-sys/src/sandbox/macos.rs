//! macOS Seatbelt (`/usr/bin/sandbox-exec`) sandbox backend using parameterized SBPL profiles.

use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::process::Stdio;

use indoc::{indoc, writedoc};
use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use tokio::process::Command;

use super::{
    SandboxBackend, SandboxProbe, collect_protected_ancestors, exec_command, run_probe_command,
};

const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

const BASE_SBPL_PROFILE: &str = indoc! {r#"
    (version 1)
    (deny default)
    (allow process-exec*)
    (allow process-fork)
    (allow process-info* (target same-sandbox))
    (allow signal (target same-sandbox))
    (allow sysctl-read)
    (allow mach-lookup)
    (allow ipc-posix-shm*)
    (allow pseudo-tty)
    (allow file-read-metadata)
    (allow file-ioctl
      (literal "/dev/null")
      (literal "/dev/zero")
      (literal "/dev/tty")
      (literal "/dev/dtracehelper"))
    (allow file-read*)
    (allow file-write*
      (literal "/dev/null")
      (literal "/dev/zero")
      (literal "/dev/tty")
      (literal "/dev/dtracehelper"))
"#};

const ALLOW_NETWORK_RULES: &str = indoc! {"
    (allow network*)
    (allow system-socket)
"};

const LOCAL_UNIX_NETWORK_RULES: &str = indoc! {"
    (allow network-outbound (local unix-socket))
    (allow network-inbound (local unix-socket))
    (allow network-bind (local unix-socket))
"};

/// Probes whether `/usr/bin/sandbox-exec` exists and can execute a minimal SBPL profile.
pub(super) fn probe_backend_for(_: LinuxSandboxBackend) -> SandboxProbe {
    probe_backend()
}

fn probe_backend() -> SandboxProbe {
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
    for arg in build_seatbelt_argv(spec, OsStr::new(program), args) {
        cmd.arg(arg);
    }
    cmd.current_dir(cwd);
    cmd.stdin(Stdio::null());
    cmd
}

/// Synchronously replaces the current process with `/usr/bin/sandbox-exec` enforcing `spec`.
pub(super) fn exec_sandboxed(
    spec: &SandboxSpec,
    program: &OsStr,
    args: &[OsString],
) -> io::Result<Infallible> {
    let exec_args = build_seatbelt_argv(spec, program, args);
    Err(exec_command(SANDBOX_EXEC_PATH, &exec_args))
}

fn build_seatbelt_argv<S: AsRef<OsStr>>(
    spec: &SandboxSpec,
    program: &OsStr,
    args: &[S],
) -> Vec<OsString> {
    let (profile, params) = build_seatbelt_profile(spec);
    let mut exec_args = Vec::with_capacity(2 + params.len() * 2 + 2 + args.len());
    exec_args.push(OsString::from("-p"));
    exec_args.push(OsString::from(profile));
    for (key, value) in params {
        exec_args.push(OsString::from("-D"));
        let mut binding = OsString::from(key);
        binding.push("=");
        binding.push(value);
        exec_args.push(binding);
    }
    exec_args.push(OsString::from("--"));
    exec_args.push(program.to_os_string());
    for arg in args {
        exec_args.push(arg.as_ref().to_os_string());
    }
    exec_args
}

/// Generates a parameterized Seatbelt SBPL profile and its `-D KEY=VALUE` parameter bindings.
///
/// Every path from `spec` is passed via `-D` parameters rather than interpolated into the profile
/// text so paths containing quotes, parentheses, or newlines cannot inject SBPL rules.
fn build_seatbelt_profile(spec: &SandboxSpec) -> (String, Vec<(String, OsString)>) {
    let mut profile = String::from(BASE_SBPL_PROFILE);

    let mut params = Vec::new();
    let mut ro_keys = Vec::with_capacity(spec.read_only_subpaths.len());
    for (idx, ro_path) in spec.read_only_subpaths.iter().enumerate() {
        let key = format!("RO_SUBPATH_{idx}");
        params.push((key.clone(), ro_path.as_os_str().to_os_string()));
        ro_keys.push(key);
    }

    let ro_clauses = ro_keys
        .iter()
        .map(|ro_key| format!(r#"    (require-not (subpath (param "{ro_key}")))"#))
        .collect::<Vec<_>>()
        .join("\n");

    for (idx, root) in spec.writable_roots.iter().enumerate() {
        let key = format!("WRITABLE_ROOT_{idx}");
        params.push((key.clone(), root.as_os_str().to_os_string()));
        if ro_keys.is_empty() {
            _ = writeln!(profile, r#"(allow file-write* (subpath (param "{key}")))"#);
        } else {
            _ = writedoc!(
                profile,
                r#"
                    (allow file-write*
                      (require-all
                        (subpath (param "{key}"))
                    {ro_clauses}
                      ))
                "#
            );
        }
    }

    for ro_key in &ro_keys {
        _ = writeln!(
            profile,
            r#"(deny file-write* (subpath (param "{ro_key}")))"#
        );
    }

    let ancestors = collect_protected_ancestors(
        &spec.writable_roots,
        spec.read_only_subpaths.iter().chain(&spec.deny_read_paths),
    );
    for (idx, ancestor) in ancestors.iter().enumerate() {
        let key = format!("PROTECTED_ANCESTOR_{idx}");
        params.push((key.clone(), ancestor.as_os_str().to_os_string()));
        _ = writeln!(
            profile,
            r#"(deny file-write-unlink (literal (param "{key}")))"#
        );
    }

    for (idx, deny_path) in spec.deny_read_paths.iter().enumerate() {
        let key = format!("DENY_READ_{idx}");
        params.push((key.clone(), deny_path.as_os_str().to_os_string()));
        _ = writedoc!(
            profile,
            r#"
                (deny file-read* (subpath (param "{key}")))
                (deny file-write* (subpath (param "{key}")))
            "#
        );
    }

    profile.push_str(if spec.allow_network {
        ALLOW_NETWORK_RULES
    } else {
        LOCAL_UNIX_NETWORK_RULES
    });

    (profile, params)
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    use indoc::indoc;
    use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};

    use super::{build_seatbelt_argv, build_seatbelt_profile};

    #[test]
    fn seatbelt_profile_parameterizes_paths_protects_ancestors_and_toggles_network() {
        let tricky_path = PathBuf::from(r#"/tmp/work "quoted" (paren)"#);
        let spec = SandboxSpec {
            workdir: tricky_path.clone(),
            writable_roots: vec![tricky_path.clone()],
            read_only_subpaths: vec![
                tricky_path.join(".git/hooks"),
                tricky_path.join(".git/config"),
            ],
            deny_read_paths: vec![PathBuf::from("/Users/test/.ssh")],
            allow_network: false,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };

        let (profile, params) = build_seatbelt_profile(&spec);
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains(indoc! {r#"
            (allow file-write*
              (require-all
                (subpath (param "WRITABLE_ROOT_0"))
                (require-not (subpath (param "RO_SUBPATH_0")))
                (require-not (subpath (param "RO_SUBPATH_1")))
              ))
        "#}));
        assert!(profile.contains(r#"(deny file-write* (subpath (param "RO_SUBPATH_0")))"#));
        assert!(profile.contains(r#"(deny file-write* (subpath (param "RO_SUBPATH_1")))"#));
        assert!(
            profile
                .contains(r#"(deny file-write-unlink (literal (param "PROTECTED_ANCESTOR_0")))"#)
        );
        let allow_root_pos = profile
            .find(r#"(subpath (param "WRITABLE_ROOT_0"))"#)
            .expect("writable root rule");
        let ancestor_pos = profile
            .find(r#"(deny file-write-unlink (literal (param "PROTECTED_ANCESTOR_0")))"#)
            .expect("protected ancestor rule");
        assert!(
            ancestor_pos > allow_root_pos,
            "ancestor unlink deny must appear after writable root allow rule"
        );
        assert!(profile.contains(indoc! {r#"
            (deny file-read* (subpath (param "DENY_READ_0")))
            (deny file-write* (subpath (param "DENY_READ_0")))
        "#}));
        assert!(!profile.contains("quoted"));
        assert!(!profile.contains("(allow network*)"));
        assert!(profile.contains("(allow network-outbound (local unix-socket))"));

        assert_eq!(
            params,
            vec![
                (
                    "RO_SUBPATH_0".to_owned(),
                    OsString::from(r#"/tmp/work "quoted" (paren)/.git/hooks"#)
                ),
                (
                    "RO_SUBPATH_1".to_owned(),
                    OsString::from(r#"/tmp/work "quoted" (paren)/.git/config"#)
                ),
                (
                    "WRITABLE_ROOT_0".to_owned(),
                    OsString::from(r#"/tmp/work "quoted" (paren)"#)
                ),
                (
                    "PROTECTED_ANCESTOR_0".to_owned(),
                    OsString::from(r#"/tmp/work "quoted" (paren)/.git"#)
                ),
                ("DENY_READ_0".to_owned(), OsString::from("/Users/test/.ssh")),
            ]
        );

        let argv = build_seatbelt_argv(&spec, OsStr::new("-D"), &["hi"]);
        assert_eq!(argv[0], OsString::from("-p"));
        assert!(argv.contains(&OsString::from("-D")));
        assert_eq!(argv[argv.len() - 3], OsString::from("--"));
        assert_eq!(argv[argv.len() - 2], OsString::from("-D"));
        assert_eq!(argv[argv.len() - 1], OsString::from("hi"));
    }

    #[test]
    fn seatbelt_profile_protects_ancestors_of_deny_read_paths_inside_writable_roots() {
        let root = PathBuf::from("/tmp/work");
        let spec = SandboxSpec {
            workdir: root.clone(),
            writable_roots: vec![root.clone()],
            read_only_subpaths: Vec::new(),
            deny_read_paths: vec![
                root.join("nested/secrets/token"),
                PathBuf::from("/Users/test/.ssh"),
            ],
            allow_network: false,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };

        let (profile, params) = build_seatbelt_profile(&spec);

        let allow_root = r#"(allow file-write* (subpath (param "WRITABLE_ROOT_0")))"#;
        let ancestor_0 = r#"(deny file-write-unlink (literal (param "PROTECTED_ANCESTOR_0")))"#;
        let ancestor_1 = r#"(deny file-write-unlink (literal (param "PROTECTED_ANCESTOR_1")))"#;
        let allow_root_pos = profile.find(allow_root).expect("writable root allow rule");
        let ancestor_0_pos = profile.find(ancestor_0).expect("first protected ancestor");
        let ancestor_1_pos = profile.find(ancestor_1).expect("second protected ancestor");
        assert!(
            ancestor_0_pos > allow_root_pos && ancestor_1_pos > allow_root_pos,
            "PROTECTED_ANCESTOR rules must appear after writable root allow rule"
        );
        assert_eq!(
            params,
            vec![
                ("WRITABLE_ROOT_0".to_owned(), OsString::from("/tmp/work")),
                (
                    "PROTECTED_ANCESTOR_0".to_owned(),
                    OsString::from("/tmp/work/nested")
                ),
                (
                    "PROTECTED_ANCESTOR_1".to_owned(),
                    OsString::from("/tmp/work/nested/secrets")
                ),
                (
                    "DENY_READ_0".to_owned(),
                    OsString::from("/tmp/work/nested/secrets/token")
                ),
                ("DENY_READ_1".to_owned(), OsString::from("/Users/test/.ssh")),
            ]
        );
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
            linux_backend: LinuxSandboxBackend::Auto,
        };

        let (profile, _) = build_seatbelt_profile(&spec);
        assert!(profile.contains("(allow network*)"));
        assert!(profile.contains("(allow system-socket)"));
        assert!(!profile.contains("(require-not"));
        assert!(!profile.contains("file-write-unlink"));
    }
}
