//! OS-level sandbox backend diagnostics for `ox doctor`.

use std::path::Path;

use ox_core::config::{LinuxSandboxBackend, LoadedConfig, SandboxConfig};
use ox_sys::sandbox::{SandboxBackend, SandboxProbe, probe_backend_for};

use super::{CheckStatus, DiagnosticCheck};

/// Probes the host OS sandbox backend and reports effective `[sandbox]` policy status.
pub(super) fn check_sandbox(
    loaded_config: Option<&LoadedConfig>,
    workdir: &Path,
) -> DiagnosticCheck {
    let default_cfg = SandboxConfig::default();
    let cfg = loaded_config.map_or(&default_cfg, |loaded| &loaded.config.sandbox);
    check_sandbox_with_probe(cfg, workdir, probe_backend_for(cfg.linux_backend))
}

pub(super) fn check_sandbox_with_probe(
    cfg: &SandboxConfig,
    workdir: &Path,
    probe: SandboxProbe,
) -> DiagnosticCheck {
    let spec = cfg.resolve(workdir);
    let network_label = if spec.allow_network {
        "allowed"
    } else {
        "blocked"
    };

    let mut details = vec![
        format!("enabled: {}", cfg.enabled),
        format!("linux_backend: {}", cfg.linux_backend),
        format!("network: {network_label}"),
        format!("enforce_file_tools: {}", spec.enforce_file_tools),
        format!("writable_roots: {}", spec.writable_roots.len()),
        format!("read_only_subpaths: {}", spec.read_only_subpaths.len()),
        format!("deny_read_paths: {}", spec.deny_read_paths.len()),
    ];
    details.extend(probe.details);

    if !cfg.enabled {
        return DiagnosticCheck {
            name: "sandbox".to_owned(),
            status: CheckStatus::Warn,
            summary: "OS sandbox disabled in configuration".to_owned(),
            details,
        };
    }

    let (status, summary) = match probe.backend {
        SandboxBackend::Seatbelt => (
            CheckStatus::Pass,
            "macOS Seatbelt sandbox available".to_owned(),
        ),
        SandboxBackend::LinuxBwrapLandlock => {
            details.push(
                "note: bwrap protects existing read_only_subpaths and masks existing deny_read_paths"
                    .to_owned(),
            );
            (
                CheckStatus::Pass,
                "Linux bwrap and Landlock sandbox available".to_owned(),
            )
        }
        SandboxBackend::LinuxLandlockOnly => {
            details.push(
                "note: without bwrap, read_only_subpaths and deny_read_paths are not enforced"
                    .to_owned(),
            );
            (
                CheckStatus::Warn,
                "Linux Landlock available without bwrap (read_only_subpaths and deny_read_paths degraded)"
                    .to_owned(),
            )
        }
        SandboxBackend::Unavailable { reason } => {
            let status = if cfg.linux_backend == LinuxSandboxBackend::Bwrap {
                CheckStatus::Fail
            } else {
                CheckStatus::Warn
            };
            (status, format!("OS sandbox unavailable ({reason})"))
        }
    };

    DiagnosticCheck {
        name: "sandbox".to_owned(),
        status,
        summary,
        details,
    }
}
