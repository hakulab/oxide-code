//! OS-level subprocess sandboxing backed by macOS Seatbelt and Linux `bwrap` / Landlock /
//! seccomp without any `unsafe` code.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};
use tokio::process::Command;

/// CLI flag that enters the synchronous sandbox exec trampoline before Tokio startup.
pub const SANDBOX_EXEC_FLAG: &str = "--sandbox-exec";

/// CLI flag naming the inherited file descriptor carrying the JSON [`SandboxSpec`].
pub const SPEC_FD_FLAG: &str = "--spec-fd";

/// Maximum serialized [`SandboxSpec`] payload accepted on stdin by [`exec_from_spec_fd`] (1 MiB).
const MAX_SPEC_BYTES: u64 = 1024 * 1024;

/// Active OS-level sandbox backend detected on the current host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxBackend {
    /// macOS Seatbelt (`/usr/bin/sandbox-exec`) enforcement.
    Seatbelt,
    /// Linux hybrid enforcement combining `bwrap` mount isolation with Landlock and seccomp.
    LinuxBwrapLandlock,
    /// Linux Landlock and seccomp enforcement without `bwrap` mount namespace isolation.
    LinuxLandlockOnly,
    /// No supported OS sandbox backend is available on this host.
    Unavailable {
        /// Human-readable reason explaining why sandboxing is unavailable.
        reason: String,
    },
}

impl SandboxBackend {
    /// Returns a concise human-readable label identifying this sandbox backend.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Seatbelt => "macOS Seatbelt",
            Self::LinuxBwrapLandlock => "Linux bwrap + Landlock",
            Self::LinuxLandlockOnly => "Linux Landlock",
            Self::Unavailable { .. } => "unavailable",
        }
    }
}

/// Returns the human-readable label for the active OS sandbox backend on this host.
///
/// On macOS, returns `"macOS Seatbelt"` without spawning `/usr/bin/sandbox-exec`.
pub fn active_backend_label(linux_backend: LinuxSandboxBackend) -> &'static str {
    #[cfg(target_os = "macos")]
    {
        _ = linux_backend;
        SandboxBackend::Seatbelt.label()
    }
    #[cfg(target_os = "linux")]
    {
        probe_backend_for(linux_backend).backend.label()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        _ = linux_backend;
        "unavailable"
    }
}

/// Result of probing the host OS for sandbox backend support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProbe {
    /// Detected sandbox backend or unavailability reason.
    pub backend: SandboxBackend,
    /// Supporting diagnostic lines describing probed capabilities.
    pub details: Vec<String>,
}

/// Probes the current host OS for available sandbox enforcement backends using default Linux
/// backend selection ([`LinuxSandboxBackend::Auto`]).
pub fn probe_backend() -> SandboxProbe {
    probe_backend_for(LinuxSandboxBackend::Auto)
}

/// Probes the current host OS for available sandbox enforcement backends honoring `linux_backend`
/// on Linux hosts.
pub fn probe_backend_for(linux_backend: LinuxSandboxBackend) -> SandboxProbe {
    #[cfg(target_os = "macos")]
    {
        _ = linux_backend;
        macos::probe_backend()
    }
    #[cfg(target_os = "linux")]
    {
        linux::probe_backend_for(linux_backend)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        _ = linux_backend;
        let os = std::env::consts::OS;
        SandboxProbe {
            backend: SandboxBackend::Unavailable {
                reason: format!("unsupported operating system: {os}"),
            },
            details: Vec::new(),
        }
    }
}

/// Builds a [`tokio::process::Command`] that executes `program` with `args` inside the OS sandbox
/// defined by `spec`, using `cwd` as the child working directory.
///
/// This function owns the child's `stdin`. Callers must not override `.stdin(...)` on the returned
/// [`Command`], because Linux passes the serialized [`SandboxSpec`] on fd `0` to the `ox_bin`
/// trampoline (`ox --sandbox-exec --spec-fd 0`), which redirects stdin to `/dev/null` before
/// `exec`ing `program`, and macOS configures `/dev/null` on stdin directly for parity.
pub fn build_sandboxed_command(
    spec: &SandboxSpec,
    ox_bin: &Path,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> io::Result<Command> {
    #[cfg(target_os = "macos")]
    {
        _ = ox_bin;
        Ok(macos::build_sandboxed_command(spec, program, args, cwd))
    }
    #[cfg(target_os = "linux")]
    {
        linux::build_sandboxed_command(spec, ox_bin, program, args, cwd)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        _ = (spec, ox_bin, program, args, cwd);
        let os = std::env::consts::OS;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("OS sandboxing is not supported on {os}"),
        ))
    }
}

/// Reads a JSON-encoded [`SandboxSpec`] from file descriptor `spec_fd` (currently only fd `0` /
/// stdin), redirects stdin to `/dev/null`, applies the host OS sandbox synchronously, and replaces
/// the current process image with `program` and `args`.
pub fn exec_from_spec_fd(
    spec_fd: u32,
    program: impl AsRef<OsStr>,
    args: &[OsString],
) -> io::Result<Infallible> {
    if spec_fd != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("unsupported {SPEC_FD_FLAG} {spec_fd} (only fd 0 is supported)"),
        ));
    }

    let spec = read_spec_from_reader(io::stdin())?;
    let dev_null = File::open("/dev/null")?;
    rustix::stdio::dup2_stdin(&dev_null).map_err(io::Error::from)?;

    let program = program.as_ref();

    #[cfg(target_os = "macos")]
    {
        macos::exec_sandboxed(&spec, program, args)
    }
    #[cfg(target_os = "linux")]
    {
        linux::exec_sandboxed(&spec, program, args)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        _ = (&spec, program, args);
        let os = std::env::consts::OS;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("OS sandboxing is not supported on {os}"),
        ))
    }
}

fn read_spec_from_reader(reader: impl Read) -> io::Result<SandboxSpec> {
    let mut buf = Vec::new();
    let max_bytes = usize::try_from(MAX_SPEC_BYTES).unwrap_or(usize::MAX);
    reader.take(MAX_SPEC_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("sandbox spec exceeds {MAX_SPEC_BYTES} byte limit"),
        ));
    }
    serde_json::from_slice(&buf).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid sandbox spec JSON: {err}"),
        )
    })
}

/// Collects ancestor directories strictly between any writable root and a protected subpath so
/// backends can block renaming or unlinking them (such as `mv .git .git-tmp`).
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn collect_protected_ancestors<P: AsRef<Path>>(
    writable_roots: &[PathBuf],
    protected_subpaths: impl IntoIterator<Item = P>,
) -> Vec<PathBuf> {
    let mut ancestors = BTreeSet::new();
    for protected_path in protected_subpaths {
        let protected_path = protected_path.as_ref();
        for root in writable_roots {
            if !protected_path.starts_with(root) || protected_path == root {
                continue;
            }
            let mut cursor = protected_path.parent();
            while let Some(dir) = cursor {
                if dir == root || !dir.starts_with(root) {
                    break;
                }
                ancestors.insert(dir.to_path_buf());
                cursor = dir.parent();
            }
        }
    }
    ancestors.into_iter().collect()
}

/// Synchronous `exec` boundary used after applying OS sandbox restrictions.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn exec_command<S: AsRef<OsStr>>(program: impl AsRef<OsStr>, args: &[S]) -> io::Error {
    // ast-grep-ignore: ox-no-std-command
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    cmd.exec()
}

/// Synchronous probe helper used by [`probe_backend`] to verify OS sandbox binaries.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn run_probe_command(program: impl AsRef<OsStr>, args: &[&str]) -> io::Result<Output> {
    // ast-grep-ignore: ox-no-std-command
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    cmd.output()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::PathBuf;

    use ox_protocol::sandbox::{LinuxSandboxBackend, SandboxSpec};

    use super::{
        MAX_SPEC_BYTES, collect_protected_ancestors, exec_from_spec_fd, read_spec_from_reader,
    };

    #[test]
    fn exec_from_spec_fd_rejects_non_zero_fd() {
        let err = exec_from_spec_fd(3, "/usr/bin/true", &[]).expect_err("non-zero fd fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_spec_from_reader_parses_valid_json() {
        let spec = SandboxSpec {
            workdir: PathBuf::from("/tmp/work"),
            writable_roots: vec![PathBuf::from("/tmp/work")],
            read_only_subpaths: vec![PathBuf::from("/tmp/work/.git/hooks")],
            deny_read_paths: vec![PathBuf::from("/home/user/.ssh")],
            allow_network: false,
            enforce_file_tools: true,
            linux_backend: LinuxSandboxBackend::Auto,
        };
        let encoded = serde_json::to_vec(&spec).expect("serialize spec");
        let decoded = read_spec_from_reader(Cursor::new(encoded)).expect("parse spec");
        assert_eq!(decoded, spec);
    }

    #[test]
    fn read_spec_from_reader_rejects_oversized_and_invalid_payloads() {
        let oversized = vec![b' '; usize::try_from(MAX_SPEC_BYTES).expect("u64 fits") + 1];
        let err = read_spec_from_reader(Cursor::new(oversized)).expect_err("oversized fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let err = read_spec_from_reader(Cursor::new(b"{not-json}")).expect_err("invalid json");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn collect_protected_ancestors_covers_boundaries_nesting_and_deduplication() {
        struct Case {
            label: &'static str,
            roots: &'static [&'static str],
            subpaths: &'static [&'static str],
            expected: &'static [&'static str],
        }

        let cases = [
            Case {
                label: "multi-level nesting",
                roots: &["/work"],
                subpaths: &["/work/a/b/c/secret"],
                expected: &["/work/a", "/work/a/b", "/work/a/b/c"],
            },
            Case {
                label: "deduplication across overlapping roots and subpaths",
                roots: &["/work", "/work/a"],
                subpaths: &["/work/a/b/c", "/work/a/b/d"],
                expected: &["/work/a", "/work/a/b"],
            },
            Case {
                label: "path equals root",
                roots: &["/work"],
                subpaths: &["/work"],
                expected: &[],
            },
            Case {
                label: "direct child of root",
                roots: &["/work"],
                subpaths: &["/work/secret"],
                expected: &[],
            },
            Case {
                label: "path outside writable roots",
                roots: &["/work"],
                subpaths: &["/etc/passwd"],
                expected: &[],
            },
            Case {
                label: "sibling prefix sharing characters",
                roots: &["/work"],
                subpaths: &["/workspace/a/secret"],
                expected: &[],
            },
        ];

        for case in cases {
            let roots: Vec<PathBuf> = case.roots.iter().map(PathBuf::from).collect();
            let subpaths: Vec<PathBuf> = case.subpaths.iter().map(PathBuf::from).collect();
            let expected: Vec<PathBuf> = case.expected.iter().map(PathBuf::from).collect();

            let actual = collect_protected_ancestors(&roots, &subpaths);

            let label = case.label;
            assert_eq!(actual, expected, "case `{label}`");
        }
    }
}
