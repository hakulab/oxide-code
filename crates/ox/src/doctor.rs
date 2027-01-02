//! Offline read-only diagnostics (`ox doctor`).

mod config;
mod daemon;
mod hooks;
mod network;
mod sandbox;
mod storage;
mod workspace;

use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::Args;
use ox_core::config::{Config, LoadedConfig, default_bundled_package_dirs};
use ox_core::hooks::HookConfig;
use ox_core::plugin::PluginConfig;
use ox_core::trust::TrustDecision;
use serde::Serialize;

use self::config::{check_config_with_bundled, check_models_catalog, check_packages};
use self::daemon::check_daemon;
use self::hooks::check_hooks;
use self::network::check_tls_proxy;
use self::sandbox::check_sandbox;
use self::storage::{check_session_storage, check_stats_storage};
use self::workspace::{
    check_instructions, check_plugins, check_prompts, check_skills_from_plugins,
};
use crate::logging;
use crate::runtime::{resolve_default_config_path, resolve_workdir};
use crate::workspace::{
    PluginDiscoveryContext, ProcessPluginDiscoveryEnv, SkillsConfigInjection,
    collect_referenced_auth_plugins, inject_skills_config, merge_inline_plugin_tables,
    resolve_effective_plugins_with_ctx, resolve_workspace_trust,
};

/// CLI flags for `ox doctor`.
#[derive(Debug, Default, Args)]
pub(crate) struct DoctorArgs {
    /// Path to a TOML configuration file (populated from the top-level `--config` flag).
    #[arg(skip)]
    pub(crate) config: Option<PathBuf>,
    /// Working directory to inspect (defaults to current directory).
    #[arg(short = 'C', long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Trust the working directory when inspecting project-local resources.
    #[arg(long)]
    pub(crate) trust: bool,
    /// Override the SQLite session database path.
    #[arg(long)]
    pub(crate) session_db: Option<PathBuf>,
    /// Override the SQLite stats database path.
    #[arg(long)]
    pub(crate) stats_db: Option<PathBuf>,
    /// Emit the diagnostic report as pretty-printed JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Outcome severity for a single diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CheckStatus {
    /// Check passed with no issues.
    Pass,
    /// Check completed with non-fatal warnings.
    Warn,
    /// Check failed and requires attention.
    Fail,
}

impl CheckStatus {
    fn tag(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// Result of a single diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DiagnosticCheck {
    /// Stable identifier for this check.
    pub(crate) name: String,
    /// Overall check status.
    pub(crate) status: CheckStatus,
    /// One-line summary of the check outcome.
    pub(crate) summary: String,
    /// Supporting detail lines (paths, counts, or error messages).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) details: Vec<String>,
}

/// Aggregate pass / warn / fail counts across all diagnostic checks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
struct DoctorSummary {
    /// Number of passing checks.
    pass: usize,
    /// Number of warning checks.
    warn: usize,
    /// Number of failing checks.
    fail: usize,
}

/// Complete diagnostic report produced by `ox doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DoctorReport {
    /// Ordered list of diagnostic check results.
    pub(crate) checks: Vec<DiagnosticCheck>,
    /// Aggregate check counts.
    summary: DoctorSummary,
}

/// Process environment inputs injected into [`collect_report_with_env`] for hermetic testing.
pub(super) struct DoctorEnv {
    pub(super) default_config_path: Option<PathBuf>,
    pub(super) bundled_packages: Vec<PathBuf>,
    pub(super) xdg_config_home: Option<PathBuf>,
    pub(super) path_env: Option<OsString>,
    pub(super) exe_dir: Option<PathBuf>,
    pub(super) stats_db_env: Option<OsString>,
    pub(super) include_global_skill_roots: bool,
    pub(super) lookup_env_vars: bool,
}

impl DoctorEnv {
    fn from_process() -> Self {
        let plugin_env = ProcessPluginDiscoveryEnv::from_process();
        Self {
            default_config_path: resolve_default_config_path(),
            bundled_packages: default_bundled_package_dirs(),
            xdg_config_home: plugin_env.xdg_config_home,
            path_env: plugin_env.path_env,
            exe_dir: plugin_env.exe_dir,
            stats_db_env: env::var_os("OX_STATS_DB"),
            include_global_skill_roots: true,
            lookup_env_vars: true,
        }
    }

    pub(super) fn env_var(&self, var: &str) -> Option<String> {
        self.lookup_env_vars.then(|| env::var(var).ok()).flatten()
    }

    #[cfg(test)]
    pub(super) fn isolated() -> Self {
        Self {
            default_config_path: None,
            bundled_packages: Vec::new(),
            xdg_config_home: None,
            path_env: None,
            exe_dir: None,
            stats_db_env: None,
            include_global_skill_roots: false,
            lookup_env_vars: false,
        }
    }
}

/// Runs all offline read-only diagnostic checks, writes the report to `stdout`, and returns an
/// error when one or more checks failed.
pub(crate) async fn run_doctor(args: DoctorArgs, stdout: impl Write) -> Result<()> {
    run_doctor_with_env(args, &DoctorEnv::from_process(), stdout).await
}

pub(super) async fn run_doctor_with_env(
    args: DoctorArgs,
    doctor_env: &DoctorEnv,
    mut stdout: impl Write,
) -> Result<()> {
    let report = collect_report_with_env(&args, doctor_env).await?;
    write_report(&report, args.json, &mut stdout)?;
    if report.summary.fail > 0 {
        let failures = report.summary.fail;
        bail!("doctor found {failures} failure(s)");
    }
    Ok(())
}

/// Collects all diagnostic checks without writing to stdout.
pub(crate) async fn collect_report(args: &DoctorArgs) -> Result<DoctorReport> {
    collect_report_with_env(args, &DoctorEnv::from_process()).await
}

pub(super) async fn collect_report_with_env(
    args: &DoctorArgs,
    doctor_env: &DoctorEnv,
) -> Result<DoctorReport> {
    let workdir = resolve_workdir(args.cwd.clone())?;
    let trust = resolve_workspace_trust(&workdir, args.trust);
    let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());
    let default_config_path = doctor_env.default_config_path.clone();
    let default_config_dir = default_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);

    let mut checks = Vec::new();
    checks.push(check_environment(&workdir, trust));

    let (config_check, user_loaded_config) = check_config_with_bundled(
        args.config.clone(),
        default_config_path.clone(),
        &doctor_env.bundled_packages,
        |var| doctor_env.env_var(var),
    );
    checks.push(config_check);

    let (bundled_loaded, bundled_err) = if user_loaded_config.is_some() {
        (None, None)
    } else {
        match Config::load_bundled_only(&doctor_env.bundled_packages) {
            Ok(loaded) => (Some(loaded), None),
            Err(err) => (None, Some(err)),
        }
    };
    let effective_config = user_loaded_config.as_ref().or(bundled_loaded.as_ref());

    checks.push(check_packages(effective_config, bundled_err.as_ref()));

    checks.push(check_models_catalog(
        user_loaded_config.as_ref(),
        default_config_path.as_deref(),
        project_root,
    ));

    checks.push(check_instructions(
        effective_config,
        user_loaded_config
            .is_none()
            .then_some(default_config_dir.as_deref())
            .flatten(),
        &workdir,
        trust,
    ));

    checks.push(check_prompts(
        effective_config,
        user_loaded_config
            .is_none()
            .then_some(default_config_dir.as_deref())
            .flatten(),
        &workdir,
        trust,
    ));

    let configured_plugins =
        collect_plugin_and_hook_checks(&mut checks, effective_config, &workdir, trust, doctor_env)
            .await;

    checks.push(check_session_storage(args.session_db.clone()));
    checks.push(check_stats_storage(
        args.stats_db.clone(),
        &configured_plugins,
        doctor_env.stats_db_env.as_deref(),
    ));

    checks.push(check_tls_proxy(effective_config, |var| {
        doctor_env.env_var(var)
    }));
    checks.push(check_sandbox(effective_config, &workdir));
    checks.push(check_daemon(effective_config, doctor_env).await);

    let summary = summarize_checks(&checks);
    Ok(DoctorReport { checks, summary })
}

fn check_environment(workdir: &Path, trust: TrustDecision) -> DiagnosticCheck {
    let trust_label = match trust {
        TrustDecision::Allowed => "trusted",
        TrustDecision::Untrusted => "untrusted",
    };
    let version = env!("CARGO_PKG_VERSION");
    let os = env::consts::OS;
    let arch = env::consts::ARCH;
    let workdir_display = workdir.display();
    let mut details = vec![
        format!("version: {version}"),
        format!("platform: {os}/{arch}"),
        format!("cwd: {workdir_display}"),
        format!("workspace trust: {trust_label}"),
    ];
    match logging::default_log_path() {
        Some(path) => {
            let path_display = path.display();
            details.push(format!("log path: {path_display}"));
        }
        None => details.push("log path: unresolved (XDG_STATE_HOME / HOME unset)".to_owned()),
    }

    DiagnosticCheck {
        name: "environment".to_owned(),
        status: CheckStatus::Pass,
        summary: format!("ox {version} ({os}/{arch}, workspace {trust_label})"),
        details,
    }
}

async fn collect_plugin_and_hook_checks(
    checks: &mut Vec<DiagnosticCheck>,
    effective_config: Option<&LoadedConfig>,
    workdir: &Path,
    trust: TrustDecision,
    doctor_env: &DoctorEnv,
) -> Vec<PluginConfig> {
    let configured_plugins = match effective_config {
        Some(loaded) => match merge_inline_plugin_tables(&loaded.config) {
            Ok(plugins) => plugins,
            Err(err) => {
                checks.push(DiagnosticCheck {
                    name: "plugins:inline".to_owned(),
                    status: CheckStatus::Fail,
                    summary: "invalid inline plugin table configuration".to_owned(),
                    details: vec![err.to_string()],
                });
                loaded.config.plugins.clone()
            }
        },
        None => Vec::new(),
    };
    let referenced_auth_plugins = effective_config.map_or_else(Vec::new, |loaded| {
        collect_referenced_auth_plugins(&loaded.config.providers)
    });
    let discovery_ctx = PluginDiscoveryContext {
        workdir,
        trust,
        exe_dir: doctor_env.exe_dir.as_deref(),
        path_env: doctor_env.path_env.as_deref(),
        xdg_config_home: doctor_env.xdg_config_home.as_deref(),
        referenced_auth_plugins: &referenced_auth_plugins,
    };
    let mut effective_plugins =
        resolve_effective_plugins_with_ctx(&configured_plugins, &discovery_ctx);
    let user_skills_dir = effective_config.and_then(|loaded| loaded.skills_dir.as_deref());
    let package_skill_dirs = effective_config
        .map(LoadedConfig::package_skill_dirs)
        .unwrap_or_default();
    let inline_trigger = effective_config
        .and_then(|loaded| crate::runtime::extract_skill_inline_trigger(&loaded.config.tui));
    _ = inject_skills_config(
        &mut effective_plugins,
        &SkillsConfigInjection {
            workdir,
            trust,
            user_skills_dir,
            package_skill_dirs: &package_skill_dirs,
            include_global_roots: Some(doctor_env.include_global_skill_roots),
            inline_trigger,
        },
    );
    let (plugin_checks, plugin_probes) = check_plugins(&effective_plugins, workdir).await;
    checks.push(check_skills_from_plugins(&plugin_probes));
    checks.extend(plugin_checks);

    let configured_hooks: &[HookConfig] =
        effective_config.map_or(&[], |loaded| loaded.config.hooks.as_slice());
    checks.push(check_hooks(
        configured_hooks,
        &plugin_probes,
        workdir,
        doctor_env.path_env.as_deref(),
    ));

    configured_plugins
}

fn summarize_checks(checks: &[DiagnosticCheck]) -> DoctorSummary {
    let mut summary = DoctorSummary::default();
    for check in checks {
        match check.status {
            CheckStatus::Pass => summary.pass += 1,
            CheckStatus::Warn => summary.warn += 1,
            CheckStatus::Fail => summary.fail += 1,
        }
    }
    summary
}

fn write_report(report: &DoctorReport, json: bool, mut out: impl Write) -> Result<()> {
    if json {
        let serialized = serde_json::to_string_pretty(report)?;
        writeln!(out, "{serialized}")?;
        return Ok(());
    }

    for check in &report.checks {
        let tag = check.status.tag();
        let name = &check.name;
        let summary = &check.summary;
        writeln!(out, "[{tag}] {name}: {summary}")?;
        for detail in &check.details {
            writeln!(out, "  - {detail}")?;
        }
    }

    let pass = report.summary.pass;
    let warn = report.summary.warn;
    let fail = report.summary.fail;
    writeln!(
        out,
        "\nSummary: {pass} passed, {warn} warning(s), {fail} failed"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
