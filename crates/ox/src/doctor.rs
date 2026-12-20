//! Offline read-only diagnostics (`ox doctor`).

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::Args;
use ox_core::client::validate_ca_cert_file;
use ox_core::config::{
    Config, ConfigError, LoadedConfig, PackageOrigin, ProviderConfig, VersionCompatibility,
    default_bundled_package_dirs,
};
use ox_core::hooks::{HookConfig, validate_glob};
use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig};
use ox_core::prompt::{AGENTS_FILENAME, SystemPromptBuilder, load_instructions};
use ox_core::session::SessionStore;
use ox_core::skills::SkillRegistry;
use ox_core::sqlite::{SqliteInspection, inspect_sqlite};
use ox_core::trust::TrustDecision;
use ox_sys::xdg;
use serde::Serialize;

use crate::logging;
use crate::runtime::{
    ConfigSource, is_empty_dir_fallback, load_model_catalog, project_catalog_path,
    resolve_config_source, resolve_default_config_path, resolve_workdir,
    user_catalog_path_from_config,
};
use crate::sessions::{format_byte_size, resolve_session_db_path};
use crate::workspace::{
    collect_skill_roots, fold_configured_plugins, merge_inline_plugin_tables,
    resolve_effective_plugins, resolve_workspace_trust,
};

const SQLITE_WAL_WARN_BYTES: u64 = 64 * 1024 * 1024;

const PROXY_ENV_VARS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// CLI flags for `ox doctor`.
#[derive(Debug, Default, Args)]
pub(crate) struct DoctorArgs {
    /// Path to a TOML configuration file.
    #[arg(short, long, env = "OX_CONFIG")]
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

/// Runs all offline read-only diagnostic checks, writes the report to `stdout`, and returns an
/// error when one or more checks failed.
pub(crate) async fn run_doctor(args: DoctorArgs, mut stdout: impl Write) -> Result<()> {
    let report = collect_report(&args).await?;
    write_report(&report, args.json, &mut stdout)?;
    if report.summary.fail > 0 {
        bail!("doctor found {} failure(s)", report.summary.fail);
    }
    Ok(())
}

/// Collects all diagnostic checks without writing to stdout.
pub(crate) async fn collect_report(args: &DoctorArgs) -> Result<DoctorReport> {
    let workdir = resolve_workdir(args.cwd.clone())?;
    let trust = resolve_workspace_trust(&workdir, args.trust, false);
    let project_root = (trust == TrustDecision::Allowed).then_some(workdir.as_path());
    let default_config_path = resolve_default_config_path();
    let default_config_dir = default_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);

    let mut checks = Vec::new();
    checks.push(check_environment(&workdir, trust));

    let bundled_packages = default_bundled_package_dirs();
    let (config_check, user_loaded_config) = check_config_with_bundled(
        args.config.clone(),
        default_config_path.clone(),
        &bundled_packages,
        |var| env::var(var).ok(),
    );
    checks.push(config_check);

    let (bundled_loaded, bundled_err) = if user_loaded_config.is_some() {
        (None, None)
    } else {
        match Config::load_bundled_only(&bundled_packages) {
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

    checks.push(check_skills(effective_config, &workdir, trust));

    checks.push(check_prompts(
        effective_config,
        user_loaded_config
            .is_none()
            .then_some(default_config_dir.as_deref())
            .flatten(),
        &workdir,
        trust,
    ));

    let configured_plugins = match effective_config {
        Some(loaded) => match merge_inline_plugin_tables(
            &loaded.config.plugins,
            &loaded.config.mcp,
            &loaded.config.guard,
        ) {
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
    let effective_plugins = resolve_effective_plugins(&configured_plugins, &workdir, trust);
    let (plugin_checks, plugin_hook_count) = check_plugins(&effective_plugins).await;
    checks.extend(plugin_checks);

    let configured_hooks: &[HookConfig] =
        effective_config.map_or(&[], |loaded| loaded.config.hooks.as_slice());
    let path_env = env::var_os("PATH");
    checks.push(check_hooks(
        configured_hooks,
        plugin_hook_count,
        &workdir,
        path_env.as_deref(),
    ));

    checks.push(check_session_storage(args.session_db.clone()));
    checks.push(check_stats_storage(
        args.stats_db.clone(),
        &configured_plugins,
    ));

    checks.push(check_tls_proxy(effective_config));

    let mut summary = DoctorSummary::default();
    for check in &checks {
        match check.status {
            CheckStatus::Pass => summary.pass += 1,
            CheckStatus::Warn => summary.warn += 1,
            CheckStatus::Fail => summary.fail += 1,
        }
    }

    Ok(DoctorReport { checks, summary })
}

fn check_environment(workdir: &Path, trust: TrustDecision) -> DiagnosticCheck {
    let trust_label = match trust {
        TrustDecision::Allowed => "trusted",
        TrustDecision::Untrusted => "untrusted",
    };
    let mut details = vec![
        format!("version: {}", env!("CARGO_PKG_VERSION")),
        format!("platform: {}/{}", env::consts::OS, env::consts::ARCH),
        format!("cwd: {}", workdir.display()),
        format!("workspace trust: {trust_label}"),
    ];
    match logging::default_log_path() {
        Some(path) => details.push(format!("log path: {}", path.display())),
        None => details.push("log path: unresolved (XDG_STATE_HOME / HOME unset)".to_owned()),
    }

    DiagnosticCheck {
        name: "environment".to_owned(),
        status: CheckStatus::Pass,
        summary: format!(
            "ox {} ({}/{}, workspace {trust_label})",
            env!("CARGO_PKG_VERSION"),
            env::consts::OS,
            env::consts::ARCH
        ),
        details,
    }
}

#[cfg(test)]
fn check_config(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> (DiagnosticCheck, Option<LoadedConfig>) {
    check_config_with_bundled(config_path, default_config_path, &[], |_| None)
}

fn check_config_with_bundled(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    bundled_packages: &[PathBuf],
    env_lookup: impl Fn(&str) -> Option<String>,
) -> (DiagnosticCheck, Option<LoadedConfig>) {
    let expected_default = default_config_path.clone();
    let Some(source) = resolve_config_source(config_path, default_config_path) else {
        return (missing_config_check(expected_default), None);
    };

    let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
    let display_path = source.path().to_path_buf();

    let loaded = match source.load_with_bundled(bundled_packages) {
        Ok(loaded) => loaded,
        Err(err) => {
            return (
                DiagnosticCheck {
                    name: "config".to_owned(),
                    status: CheckStatus::Fail,
                    summary: format!("failed to load config from {}", display_path.display()),
                    details: vec![err.to_string()],
                },
                None,
            );
        }
    };

    if is_empty_dir_fallback(is_dir_fallback, &loaded) {
        let expected_path = expected_default.unwrap_or_else(|| display_path.join("config.toml"));
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Warn,
                summary: format!("no configuration file found in {}", display_path.display()),
                details: vec![format!("expected path: {}", expected_path.display())],
            },
            None,
        );
    }

    let cfg = &loaded.config;
    let mut details: Vec<String> = loaded
        .sources
        .iter()
        .map(|src| format!("source: {}", src.display()))
        .collect();
    let errors = validate_config_references(cfg);

    if !errors.is_empty() {
        details.extend(errors);
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Fail,
                summary: format!(
                    "configuration has invalid model / provider references ({})",
                    display_path.display()
                ),
                details,
            },
            Some(loaded),
        );
    }

    let warnings = collect_config_warnings(cfg, &env_lookup);
    let base_summary = format!(
        "loaded {} source(s): {} provider(s), {} model(s), {} profile(s)",
        loaded.sources.len(),
        cfg.providers.len(),
        cfg.models.len(),
        cfg.profiles.len(),
    );
    let (status, summary) = if warnings.is_empty() {
        (CheckStatus::Pass, base_summary)
    } else {
        let warning_count = warnings.len();
        details.extend(warnings);
        (
            CheckStatus::Warn,
            format!("{base_summary} with {warning_count} warning(s)"),
        )
    };
    (
        DiagnosticCheck {
            name: "config".to_owned(),
            status,
            summary,
            details,
        },
        Some(loaded),
    )
}

fn missing_config_check(expected_default: Option<PathBuf>) -> DiagnosticCheck {
    let (summary, details) = match expected_default {
        Some(path) => (
            format!("no configuration file found at {}", path.display()),
            Vec::new(),
        ),
        None => (
            "no configuration file found".to_owned(),
            vec![
                "expected path: ~/.config/ox/config.toml (XDG_CONFIG_HOME / HOME unset)".to_owned(),
            ],
        ),
    };
    DiagnosticCheck {
        name: "config".to_owned(),
        status: CheckStatus::Warn,
        summary,
        details,
    }
}

fn validate_config_references(cfg: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(default_model) = &cfg.default_model
        && !cfg.models.contains_key(default_model)
    {
        errors.push(format!(
            "default_model `{default_model}` is not defined in [models]"
        ));
    }
    for (model_key, model_cfg) in &cfg.models {
        if !cfg.providers.contains_key(&model_cfg.provider) {
            errors.push(format!(
                "model `{model_key}` references unknown provider `{}`",
                model_cfg.provider
            ));
        }
    }
    errors
}

fn collect_config_warnings(
    cfg: &Config,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (provider_name, provider) in &cfg.providers {
        if !provider_has_credential_source(provider, env_lookup) {
            let env_var = provider.wire.fallback_env_var();
            warnings.push(format!(
                "provider `{provider_name}` has no credential source configured \
                 (set `api_key`, `api_key_file`, `auth_command`, an auth header, \
                 or `{env_var}`, or pass `--api-key`)"
            ));
        }
    }
    warnings
}

fn provider_has_credential_source(
    provider: &ProviderConfig,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    if provider
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return true;
    }
    if provider.api_key_file.is_some() {
        return true;
    }
    if provider
        .auth_command
        .as_ref()
        .is_some_and(|cmd| cmd.first().is_some_and(|prog| !prog.trim().is_empty()))
    {
        return true;
    }
    if provider.extra_headers.iter().any(|(name, value)| {
        !value.trim().is_empty()
            && provider
                .wire
                .auth_header_names()
                .iter()
                .any(|auth| name.eq_ignore_ascii_case(auth))
    }) {
        return true;
    }
    env_lookup(provider.wire.fallback_env_var()).is_some_and(|val| !val.trim().is_empty())
}

fn check_packages(
    loaded_config: Option<&LoadedConfig>,
    bundled_err: Option<&ConfigError>,
) -> DiagnosticCheck {
    if let Some(err) = bundled_err {
        return DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Fail,
            summary: "failed to load bundled resource packages".to_owned(),
            details: vec![err.to_string()],
        };
    }

    let packages = loaded_config.map_or(&[][..], |loaded| loaded.package_roots.as_slice());
    let mut details = Vec::new();
    let mut warnings = 0usize;

    for pkg in packages {
        let origin = match pkg.origin {
            PackageOrigin::Bundled => "bundled",
            PackageOrigin::Explicit => "package_root",
        };
        let version = pkg
            .manifest
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| format!(" v{v}"))
            .unwrap_or_default();
        details.push(format!(
            "{origin}: {}{version} ({})",
            pkg.name,
            pkg.root.display()
        ));

        match pkg.manifest.check_min_ox_version(env!("CARGO_PKG_VERSION")) {
            VersionCompatibility::Compatible => {}
            VersionCompatibility::TooOld { required, current } => {
                warnings += 1;
                details.push(format!(
                    "warning: package `{}` requires ox >= {required} (running {current})",
                    pkg.name
                ));
            }
            VersionCompatibility::InvalidRequirement(raw) => {
                warnings += 1;
                details.push(format!(
                    "warning: package `{}` has invalid min_ox_version `{raw}`",
                    pkg.name
                ));
            }
        }
    }

    if warnings == 0 {
        DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Pass,
            summary: format!("{} package(s) discovered", packages.len()),
            details,
        }
    } else {
        DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "{} package(s) discovered with {warnings} warning(s)",
                packages.len()
            ),
            details,
        }
    }
}

fn check_models_catalog(
    loaded_config: Option<&LoadedConfig>,
    config_path: Option<&Path>,
    project_root: Option<&Path>,
) -> DiagnosticCheck {
    let user_path = user_catalog_path_from_config(config_path);
    match load_model_catalog(user_path.as_deref(), project_root) {
        Ok(catalog) => {
            if let Some(loaded) = loaded_config
                && let Err(err) = catalog.validate_model_configs(&loaded.config.models)
            {
                return DiagnosticCheck {
                    name: "models_catalog".to_owned(),
                    status: CheckStatus::Fail,
                    summary: "invalid model extends reference".to_owned(),
                    details: vec![err.to_string()],
                };
            }
            let mut details = Vec::new();
            if let Some(path) = user_path.filter(|p| p.is_file()) {
                details.push(format!("user catalog: {}", path.display()));
            }
            if let Some(project_path) = project_catalog_path(project_root).filter(|p| p.is_file()) {
                details.push(format!("project catalog: {}", project_path.display()));
            }
            DiagnosticCheck {
                name: "models_catalog".to_owned(),
                status: CheckStatus::Pass,
                summary: format!("{} model(s) available", catalog.models().count()),
                details,
            }
        }
        Err(err) => DiagnosticCheck {
            name: "models_catalog".to_owned(),
            status: CheckStatus::Fail,
            summary: "failed to load model catalog".to_owned(),
            details: vec![err.to_string()],
        },
    }
}

fn check_instructions(
    loaded_config: Option<&LoadedConfig>,
    fallback_config_dir: Option<&Path>,
    workdir: &Path,
    trust: TrustDecision,
) -> DiagnosticCheck {
    let mut paths = loaded_config
        .map(LoadedConfig::instruction_files)
        .unwrap_or_default();
    if let Some(dir) = fallback_config_dir {
        paths.push(dir.join(AGENTS_FILENAME));
    }
    if trust == TrustDecision::Allowed {
        paths.push(workdir.join(AGENTS_FILENAME));
    }

    let loaded = load_instructions(&paths);
    let mut details: Vec<String> = loaded
        .loaded_paths
        .iter()
        .map(|path| format!("loaded: {}", path.display()))
        .collect();
    details.extend(loaded.errors.iter().map(ToString::to_string));

    if loaded.errors.is_empty() {
        DiagnosticCheck {
            name: "instructions".to_owned(),
            status: CheckStatus::Pass,
            summary: format!("{} instruction file(s) loaded", loaded.loaded_paths.len()),
            details,
        }
    } else {
        DiagnosticCheck {
            name: "instructions".to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "{} instruction file(s) loaded with {} error(s)",
                loaded.loaded_paths.len(),
                loaded.errors.len()
            ),
            details,
        }
    }
}

fn check_skills(
    loaded_config: Option<&LoadedConfig>,
    workdir: &Path,
    trust: TrustDecision,
) -> DiagnosticCheck {
    let user_skills_dir = loaded_config.and_then(|loaded| loaded.skills_dir.as_deref());
    let package_skill_dirs = loaded_config
        .map(LoadedConfig::package_skill_dirs)
        .unwrap_or_default();

    let roots = collect_skill_roots(workdir, trust, user_skills_dir, &package_skill_dirs);
    let discovery = SkillRegistry::discover_with_diagnostics(&roots);
    let details: Vec<String> = discovery
        .diagnostics
        .iter()
        .map(ToString::to_string)
        .collect();

    if discovery.diagnostics.is_empty() {
        DiagnosticCheck {
            name: "skills".to_owned(),
            status: CheckStatus::Pass,
            summary: format!("{} skill(s) discovered", discovery.registry.len()),
            details,
        }
    } else {
        DiagnosticCheck {
            name: "skills".to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "{} skill(s) discovered with {} error(s)",
                discovery.registry.len(),
                discovery.diagnostics.len()
            ),
            details,
        }
    }
}

fn check_prompts(
    loaded_config: Option<&LoadedConfig>,
    fallback_config_dir: Option<&Path>,
    workdir: &Path,
    trust: TrustDecision,
) -> DiagnosticCheck {
    let mut prompt_dirs = loaded_config
        .map(LoadedConfig::prompt_dirs)
        .unwrap_or_default();
    if let Some(dir) = fallback_config_dir {
        prompt_dirs.push(dir.join("prompts"));
    }
    if trust == TrustDecision::Allowed {
        prompt_dirs.push(workdir.join(".ox").join("prompts"));
    }

    let mut builder = SystemPromptBuilder::new();
    let mut seen = BTreeSet::new();
    let mut total_applied = 0usize;
    let mut details = Vec::new();
    let mut error_count = 0usize;
    let cwd_str = workdir.to_string_lossy();
    let vars = [("cwd", cwd_str.as_ref())];

    for dir in prompt_dirs {
        let canonical = match std::fs::canonicalize(&dir) {
            Ok(canonical) => canonical,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&dir).is_ok() {
                    error_count += 1;
                    details.push(format!(
                        "dangling prompt directory symlink: {}",
                        dir.display()
                    ));
                }
                continue;
            }
            Err(err) => {
                error_count += 1;
                details.push(format!(
                    "failed to resolve prompt directory {}: {err}",
                    dir.display()
                ));
                continue;
            }
        };
        if !seen.insert(canonical) {
            continue;
        }
        let result = builder.apply_overrides_from_dir_fault_isolated(&dir, &vars);
        total_applied += result.applied;
        for err in result.errors {
            error_count += 1;
            details.push(err.to_string());
        }
    }

    if error_count == 0 {
        DiagnosticCheck {
            name: "prompts".to_owned(),
            status: CheckStatus::Pass,
            summary: format!("{total_applied} prompt override(s) valid"),
            details,
        }
    } else {
        DiagnosticCheck {
            name: "prompts".to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "{total_applied} prompt override(s) valid with {error_count} error(s)"
            ),
            details,
        }
    }
}

async fn check_plugins(plugins: &[PluginConfig]) -> (Vec<DiagnosticCheck>, usize) {
    let mut checks = Vec::new();
    let mut total_plugin_hooks = 0usize;
    let callback = Arc::new(NoopHostCallback);

    for cfg in plugins {
        if !cfg.is_enabled() {
            continue;
        }
        let check_name = format!("plugin:{}", cfg.name);
        if cfg.command.is_empty() {
            checks.push(DiagnosticCheck {
                name: check_name,
                status: CheckStatus::Fail,
                summary: "plugin command is empty".to_owned(),
                details: Vec::new(),
            });
            continue;
        }

        match PluginClient::spawn(cfg, callback.clone()).await {
            Ok(client) => {
                let manifest = client.manifest();
                let tool_count = manifest.tools.len();
                let hook_count = manifest.hooks.len();
                let version = manifest.version.clone();
                let manifest_name = manifest.name.clone();
                total_plugin_hooks += hook_count;
                _ = client.shutdown().await;

                checks.push(DiagnosticCheck {
                    name: check_name,
                    status: CheckStatus::Pass,
                    summary: format!(
                        "{manifest_name} v{version} ({tool_count} tool(s), {hook_count} hook(s))"
                    ),
                    details: vec![format!(
                        "command: {}",
                        format_plugin_command_for_diagnostics(&cfg.command)
                    )],
                });
            }
            Err(err) => {
                checks.push(DiagnosticCheck {
                    name: check_name,
                    status: CheckStatus::Fail,
                    summary: "failed to start or initialize plugin".to_owned(),
                    details: vec![
                        format!(
                            "command: {}",
                            format_plugin_command_for_diagnostics(&cfg.command)
                        ),
                        err.to_string(),
                    ],
                });
            }
        }
    }

    (checks, total_plugin_hooks)
}

fn format_plugin_command_for_diagnostics(command: &[String]) -> String {
    let Some((program, args)) = command.split_first() else {
        return String::new();
    };
    if args.is_empty() {
        program.clone()
    } else {
        format!("{program} ({} arg(s) redacted)", args.len())
    }
}

fn check_hooks(
    hooks: &[HookConfig],
    plugin_hook_count: usize,
    workdir: &Path,
    path_env: Option<&OsStr>,
) -> DiagnosticCheck {
    let mut has_fail = false;
    let mut has_warn = false;
    let mut details = Vec::new();

    for (idx, hook) in hooks.iter().enumerate() {
        let label = format!("hook #{} ({:?})", idx + 1, hook.event);
        match hook.command.first() {
            None => {
                has_fail = true;
                details.push(format!("{label}: command is empty"));
            }
            Some(program) if program.trim().is_empty() => {
                has_fail = true;
                details.push(format!("{label}: executable name is empty"));
            }
            Some(program) => {
                if !executable_exists(program, workdir, path_env) {
                    has_warn = true;
                    let reason = if is_path_qualified(program) {
                        "not found or not executable"
                    } else {
                        "not found on PATH"
                    };
                    details.push(format!("{label}: executable `{program}` {reason}"));
                }
            }
        }

        for matcher in &hook.matchers {
            if let Err(err) = validate_glob(matcher) {
                has_fail = true;
                details.push(format!("{label}: invalid matcher glob `{matcher}`: {err}"));
            }
        }
    }

    let status = if has_fail {
        CheckStatus::Fail
    } else if has_warn {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    DiagnosticCheck {
        name: "hooks".to_owned(),
        status,
        summary: format!(
            "{} command hook(s), {plugin_hook_count} plugin hook subscription(s)",
            hooks.len()
        ),
        details,
    }
}

fn executable_exists(program: &str, workdir: &Path, path_env: Option<&OsStr>) -> bool {
    let candidate = Path::new(program);
    if is_path_qualified(program) {
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            workdir.join(candidate)
        };
        return is_executable_file(&resolved);
    }

    let Some(paths) = path_env else {
        return false;
    };
    for dir in env::split_paths(paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if is_executable_file(&dir.join(program)) {
            return true;
        }
    }
    false
}

fn is_path_qualified(program: &str) -> bool {
    let candidate = Path::new(program);
    candidate.is_absolute() || candidate.components().count() > 1
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

fn check_session_storage(override_path: Option<PathBuf>) -> DiagnosticCheck {
    let path = match resolve_session_db_path(override_path) {
        Ok(path) => path,
        Err(err) => {
            return DiagnosticCheck {
                name: "storage:sessions.db".to_owned(),
                status: CheckStatus::Warn,
                summary: "could not resolve sessions.db path".to_owned(),
                details: vec![err.to_string()],
            };
        }
    };
    let inspection = SessionStore::inspect(&path);
    storage_check_from_inspection_with_wal_threshold(
        "storage:sessions.db",
        &inspection,
        SQLITE_WAL_WARN_BYTES,
        Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
    )
}

fn check_stats_storage(
    override_path: Option<PathBuf>,
    configured_plugins: &[PluginConfig],
) -> DiagnosticCheck {
    let env_path = env::var_os("OX_STATS_DB");
    let Some(path) = resolve_stats_db_path(override_path, configured_plugins, env_path.as_deref())
    else {
        return DiagnosticCheck {
            name: "storage:stats.db".to_owned(),
            status: CheckStatus::Warn,
            summary: "could not resolve stats.db path".to_owned(),
            details: vec!["neither XDG_STATE_HOME nor HOME is set".to_owned()],
        };
    };

    let inspection = inspect_sqlite(&path, 1);
    storage_check_from_inspection_with_wal_threshold(
        "storage:stats.db",
        &inspection,
        SQLITE_WAL_WARN_BYTES,
        Some("checkpoint the WAL sidecar (`PRAGMA wal_checkpoint(TRUNCATE)`)"),
    )
}

fn resolve_stats_db_path(
    override_path: Option<PathBuf>,
    configured_plugins: &[PluginConfig],
    env_path: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(path);
    }

    let stats_plugin = fold_configured_plugins(configured_plugins)
        .into_iter()
        .find(|plugin| plugin.name == "stats" && plugin.is_enabled());

    if let Some(config_path) = stats_plugin
        .as_ref()
        .and_then(|plugin| plugin.config.get("db_path"))
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty())
    {
        return Some(PathBuf::from(config_path));
    }

    let effective_env = stats_plugin
        .as_ref()
        .and_then(|plugin| plugin.env.get("OX_STATS_DB").map(OsStr::new))
        .or(env_path);
    if let Some(path) = effective_env.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(path));
    }

    default_stats_db_path()
}

fn default_stats_db_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("stats.db"))
}

#[cfg(test)]
fn storage_check_from_inspection(name: &str, inspection: &SqliteInspection) -> DiagnosticCheck {
    storage_check_from_inspection_with_wal_threshold(name, inspection, SQLITE_WAL_WARN_BYTES, None)
}

fn storage_check_from_inspection_with_wal_threshold(
    name: &str,
    inspection: &SqliteInspection,
    wal_warn_threshold_bytes: u64,
    remediation_hint: Option<&str>,
) -> DiagnosticCheck {
    let mut details = vec![format!("path: {}", inspection.path.display())];

    if !inspection.exists && inspection.error.is_none() {
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Pass,
            summary: "not yet created".to_owned(),
            details,
        };
    }

    if let Some(err) = &inspection.error {
        details.push(err.clone());
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: "database inspection failed".to_owned(),
            details,
        };
    }

    if !inspection.integrity_ok {
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: "SQLite integrity check failed".to_owned(),
            details,
        };
    }

    if let Some(version) = inspection.schema_version
        && version > inspection.max_supported_version
    {
        details.push(format!(
            "schema version {version} exceeds max supported {}",
            inspection.max_supported_version
        ));
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: format!("unsupported schema version v{version}"),
            details,
        };
    }

    let version_label = inspection
        .schema_version
        .map_or_else(|| "unknown".to_owned(), |v| format!("v{v}"));
    if inspection.wal_size_bytes >= wal_warn_threshold_bytes {
        let wal_label = format_byte_size(inspection.wal_size_bytes);
        let threshold_label = format_byte_size(wal_warn_threshold_bytes);
        details.push(format!(
            "WAL sidecar size {wal_label} exceeds threshold {threshold_label}"
        ));
        if let Some(hint) = remediation_hint {
            details.push(format!("hint: {hint}"));
        }
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "large WAL sidecar (schema {version_label}, {} bytes, wal {} bytes; wal threshold {threshold_label})",
                inspection.size_bytes, inspection.wal_size_bytes
            ),
            details,
        };
    }

    DiagnosticCheck {
        name: name.to_owned(),
        status: CheckStatus::Pass,
        summary: format!(
            "ok (schema {version_label}, {} bytes, wal {} bytes)",
            inspection.size_bytes, inspection.wal_size_bytes
        ),
        details,
    }
}

fn check_tls_proxy(loaded_config: Option<&LoadedConfig>) -> DiagnosticCheck {
    let mut has_fail = false;
    let mut has_warn = false;
    let mut details = Vec::new();
    let mut cert_count = 0usize;

    for var in PROXY_ENV_VARS {
        if let Ok(val) = env::var(var)
            && !val.trim().is_empty()
        {
            let display = if var.eq_ignore_ascii_case("NO_PROXY") {
                val
            } else {
                redact_proxy_url(&val)
            };
            details.push(format!("env {var}={display}"));
        }
    }

    if let Some(loaded) = loaded_config {
        for (provider_name, provider) in &loaded.config.providers {
            for cert_path in &provider.extra_ca_certs {
                match validate_ca_cert_file(cert_path) {
                    Ok(count) => {
                        cert_count += count;
                        details.push(format!(
                            "provider `{provider_name}` CA bundle {}: {count} cert(s)",
                            cert_path.display()
                        ));
                    }
                    Err(err) => {
                        has_fail = true;
                        details.push(format!("provider `{provider_name}`: {err}"));
                    }
                }
            }

            if let Some(key_file) = &provider.api_key_file {
                match std::fs::read_to_string(key_file) {
                    Ok(content) if content.trim().is_empty() => {
                        has_warn = true;
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is empty",
                            key_file.display()
                        ));
                    }
                    Ok(_) => {
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is readable",
                            key_file.display()
                        ));
                    }
                    Err(err) => {
                        has_fail = true;
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is unreadable: {err}",
                            key_file.display()
                        ));
                    }
                }
            }

            if provider.auth_command.is_some() {
                details.push(format!(
                    "provider `{provider_name}` auth_command configured (not executed offline)"
                ));
            }
        }
    }

    let status = if has_fail {
        CheckStatus::Fail
    } else if has_warn {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    let summary = if has_fail {
        "TLS or credential file validation failed".to_owned()
    } else if has_warn {
        "TLS and proxy configuration has warnings".to_owned()
    } else if cert_count > 0 {
        format!("{cert_count} extra CA certificate(s) validated")
    } else {
        "default TLS roots and proxy settings ok".to_owned()
    };

    DiagnosticCheck {
        name: "tls_proxy".to_owned(),
        status,
        summary,
        details,
    }
}

/// Redacts embedded `user:pass@` authority credentials in a proxy URL to `[REDACTED]@`.
fn redact_proxy_url(raw: &str) -> String {
    let (prefix, rest) = match raw.find("://") {
        Some(idx) => (&raw[..idx + 3], &raw[idx + 3..]),
        None => ("", raw),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];

    match authority.rfind('@') {
        Some(at_idx) => format!("{prefix}[REDACTED]@{}{suffix}", &authority[at_idx + 1..]),
        None => raw.to_owned(),
    }
}

fn write_report(report: &DoctorReport, json: bool, mut out: impl Write) -> Result<()> {
    if json {
        let serialized = serde_json::to_string_pretty(report)?;
        writeln!(out, "{serialized}")?;
        return Ok(());
    }

    for check in &report.checks {
        writeln!(
            out,
            "[{}] {}: {}",
            check.status.tag(),
            check.name,
            check.summary
        )?;
        for detail in &check.details {
            writeln!(out, "  - {detail}")?;
        }
    }

    writeln!(
        out,
        "\nSummary: {} passed, {} warning(s), {} failed",
        report.summary.pass, report.summary.warn, report.summary.fail
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use indoc::{formatdoc, indoc};
    use ox_core::config::Config;
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
    use ox_core::plugin::PluginConfig;
    use ox_core::sqlite::SqliteInspection;
    use ox_core::test_support::TEST_MODEL;
    use ox_core::trust::TrustDecision;
    use ox_plugin_stats::StatsStore;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        CheckStatus, DoctorArgs, check_config, check_config_with_bundled, check_hooks,
        check_models_catalog, check_packages, check_prompts, check_tls_proxy, collect_report,
        default_stats_db_path, redact_proxy_url, resolve_stats_db_path, run_doctor,
        storage_check_from_inspection,
    };
    use crate::test_support::{DISABLE_OFFICIAL_PLUGINS_TOML, mock_plugin_script};

    #[tokio::test]
    async fn run_doctor_reports_checks_and_json_without_creating_missing_session_db() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");

        let key_file = dir.path().join("api.key");
        std::fs::write(&key_file, "super-secret-token-value\n").expect("write key file");

        let stats_db = dir.path().join("stats.db");
        let session_db = dir.path().join("missing-sessions.db");
        let _store = StatsStore::open(&stats_db).expect("open stats store");

        let shutdown_marker = dir.path().join("doctor-shutdown");
        let config_path = dir.path().join("config.toml");
        let plugin_script = mock_plugin_script();
        let key_file = key_file.display();
        let plugin_script = plugin_script.display();
        let shutdown_marker_path = shutdown_marker.display();
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key_file = "{key_file}"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                [[plugins]]
                name = "demo"
                command = ["sh", "{plugin_script}", "echo_shutdown", "{shutdown_marker_path}"]

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .expect("write config");

        let args = DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: Some(stats_db.clone()),
            json: false,
        };

        let mut human_out = Vec::new();
        run_doctor(args, &mut human_out)
            .await
            .expect("doctor should pass");
        let human = String::from_utf8(human_out).expect("utf8");
        assert!(human.contains("[PASS] environment:"));
        assert!(human.contains("log path:"));
        assert!(human.contains("[PASS] config:"));
        assert!(human.contains("[PASS] plugin:demo:"));
        assert!(human.contains("[PASS] hooks:"));
        assert!(human.contains("[PASS] storage:sessions.db: not yet created"));
        assert!(human.contains("[PASS] storage:stats.db: ok"));
        assert!(!human.contains("super-secret-token-value"));
        assert!(
            !session_db.exists(),
            "doctor must not create missing sessions.db"
        );
        assert!(
            shutdown_marker.exists(),
            "doctor should shut down initialized plugin"
        );

        let mut json_out = Vec::new();
        run_doctor(
            DoctorArgs {
                config: Some(config_path),
                cwd: Some(workdir),
                trust: true,
                session_db: Some(session_db),
                stats_db: Some(stats_db),
                json: true,
            },
            &mut json_out,
        )
        .await
        .expect("json doctor should pass");
        let parsed: serde_json::Value =
            serde_json::from_slice(&json_out).expect("valid json report");
        assert_eq!(parsed["summary"]["fail"], 0);
    }

    #[tokio::test]
    async fn run_doctor_fails_on_invalid_ca_cert_bundle() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");
        let bad_ca = dir.path().join("bad-ca.pem");
        std::fs::write(&bad_ca, "not a valid pem certificate\n").expect("write bad ca");

        let config_path = dir.path().join("config.toml");
        let bad_ca = bad_ca.display();
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"
                extra_ca_certs = ["{bad_ca}"]

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .expect("write config");

        let session_db = dir.path().join("sessions.db");
        let stats_db = dir.path().join("stats.db");
        let report = collect_report(&DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: Some(stats_db.clone()),
            json: false,
        })
        .await
        .expect("collect report");
        assert!(report.summary.fail >= 1);
        let tls_check = report
            .checks
            .iter()
            .find(|c| c.name == "tls_proxy")
            .expect("tls_proxy check");
        assert_eq!(tls_check.status, CheckStatus::Fail);
        assert!(
            !session_db.exists(),
            "doctor must not create missing sessions.db"
        );
        assert!(
            !stats_db.exists(),
            "doctor must not create missing stats.db"
        );

        let mut out = Vec::new();
        let err = run_doctor(
            DoctorArgs {
                config: Some(config_path),
                cwd: Some(workdir),
                trust: true,
                session_db: Some(session_db),
                stats_db: Some(stats_db),
                json: false,
            },
            &mut out,
        )
        .await
        .expect_err("doctor should fail when a check fails");
        assert!(err.to_string().contains("failure(s)"));
    }

    #[tokio::test]
    async fn run_doctor_fails_on_broken_plugin_and_malformed_models_catalog() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        let project_ox = workdir.join(".ox");
        std::fs::create_dir_all(&project_ox).expect("create workdir .ox");

        std::fs::write(project_ox.join("models.toml"), "not = [valid toml")
            .expect("write malformed project models.toml");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                [[plugins]]
                name = "broken"
                command = ["false"]

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .expect("write config");

        let session_db = dir.path().join("missing-sessions.db");
        let stats_db = dir.path().join("missing-stats.db");
        let report = collect_report(&DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: Some(stats_db.clone()),
            json: false,
        })
        .await
        .expect("collect report");

        let models_check = report
            .checks
            .iter()
            .find(|c| c.name == "models_catalog")
            .expect("models_catalog check");
        assert_eq!(models_check.status, CheckStatus::Fail);

        let plugin_check = report
            .checks
            .iter()
            .find(|c| c.name == "plugin:broken")
            .expect("plugin:broken check");
        assert_eq!(plugin_check.status, CheckStatus::Fail);
        assert!(report.summary.fail >= 2);
        assert!(
            !session_db.exists(),
            "doctor must not create missing sessions.db"
        );
        assert!(
            !stats_db.exists(),
            "doctor must not create missing stats.db"
        );

        let mut out = Vec::new();
        let err = run_doctor(
            DoctorArgs {
                config: Some(config_path),
                cwd: Some(workdir),
                trust: true,
                session_db: Some(session_db),
                stats_db: Some(stats_db),
                json: false,
            },
            &mut out,
        )
        .await
        .expect_err("doctor should fail on broken plugin and malformed models.toml");
        assert!(err.to_string().contains("failure(s)"));
    }

    #[tokio::test]
    async fn run_doctor_honors_stats_plugin_config_db_path_and_cli_override() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");

        let configured_stats_db = dir.path().join("configured-stats.db");
        let _store = StatsStore::open(&configured_stats_db).expect("open configured stats store");
        let cli_stats_db = dir.path().join("cli-stats.db");
        let session_db = dir.path().join("missing-sessions.db");

        let config_path = dir.path().join("config.toml");
        let configured_stats_db_display = configured_stats_db.display();
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                {DISABLE_OFFICIAL_PLUGINS_TOML}

                [[plugins]]
                name = "stats"
                enabled = true
                config = {{ db_path = "{configured_stats_db_display}" }}
            "#},
        )
        .expect("write config");

        let from_config = collect_report(&DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: None,
            json: false,
        })
        .await
        .expect("collect report with configured stats db");
        let stats_check = from_config
            .checks
            .iter()
            .find(|c| c.name == "storage:stats.db")
            .expect("storage:stats.db check");
        assert_eq!(stats_check.status, CheckStatus::Pass);
        assert!(stats_check.summary.contains("ok"));
        assert!(
            stats_check
                .details
                .contains(&format!("path: {}", configured_stats_db.display()))
        );

        let from_cli = collect_report(&DoctorArgs {
            config: Some(config_path),
            cwd: Some(workdir),
            trust: true,
            session_db: Some(session_db),
            stats_db: Some(cli_stats_db.clone()),
            json: false,
        })
        .await
        .expect("collect report with --stats-db override");
        let stats_check = from_cli
            .checks
            .iter()
            .find(|c| c.name == "storage:stats.db")
            .expect("storage:stats.db check");
        assert_eq!(stats_check.status, CheckStatus::Pass);
        assert_eq!(stats_check.summary, "not yet created");
        assert!(
            stats_check
                .details
                .contains(&format!("path: {}", cli_stats_db.display()))
        );
        assert!(
            !cli_stats_db.exists(),
            "doctor must not create missing stats.db"
        );
    }

    #[tokio::test]
    async fn collect_report_flags_invalid_inline_plugin_table() {
        let dir = TempDir::new().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            indoc! {r#"
                [mcp]
                enabled = "yes"
            "#},
        )
        .expect("write config");

        let report = collect_report(&DoctorArgs {
            config: Some(cfg_path),
            cwd: Some(dir.path().to_path_buf()),
            session_db: Some(dir.path().join("sessions.db")),
            stats_db: Some(dir.path().join("stats.db")),
            ..DoctorArgs::default()
        })
        .await
        .expect("collect report");

        let inline_check = report
            .checks
            .iter()
            .find(|check| check.name == "plugins:inline")
            .expect("plugins:inline check");
        assert_eq!(inline_check.status, CheckStatus::Fail);
        assert!(
            inline_check
                .details
                .iter()
                .any(|line| line.contains("[mcp].enabled must be a boolean"))
        );
    }

    #[test]
    fn check_config_classifies_valid_unreadable_invalid_and_schema_errors() {
        let dir = TempDir::new().expect("tempdir");

        let valid_path = dir.path().join("valid.toml");
        std::fs::write(
            &valid_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"
            "#},
        )
        .expect("write valid config");

        let invalid_toml_path = dir.path().join("invalid.toml");
        std::fs::write(&invalid_toml_path, "default_model = [unclosed")
            .expect("write invalid toml");

        let bad_refs_path = dir.path().join("bad-refs.toml");
        std::fs::write(
            &bad_refs_path,
            formatdoc! {r#"
                default_model = "ghost"

                [models.fast]
                provider = "missing-provider"
                model = "{TEST_MODEL}"
            "#},
        )
        .expect("write bad-refs config");

        let cases = [
            (
                "valid",
                Some(valid_path),
                CheckStatus::Pass,
                "1 provider(s), 1 model(s)",
                true,
            ),
            (
                "unreadable explicit path",
                Some(dir.path().join("does-not-exist.toml")),
                CheckStatus::Fail,
                "failed to load config",
                false,
            ),
            (
                "invalid toml syntax",
                Some(invalid_toml_path),
                CheckStatus::Fail,
                "failed to load config",
                false,
            ),
            (
                "schema reference errors",
                Some(bad_refs_path),
                CheckStatus::Fail,
                "invalid model / provider references",
                true,
            ),
        ];

        for (label, explicit, expected_status, expected_summary, expect_loaded) in cases {
            let (check, loaded) = check_config(explicit, None);
            assert_eq!(check.status, expected_status, "case `{label}` status");
            assert!(
                check.summary.contains(expected_summary),
                "case `{label}` summary `{}` did not contain `{expected_summary}`",
                check.summary
            );
            assert_eq!(loaded.is_some(), expect_loaded, "case `{label}` loaded");
        }
    }

    #[test]
    fn check_config_reports_expected_path_when_missing() {
        let dir = TempDir::new().expect("tempdir");

        let (unresolved_check, unresolved_loaded) = check_config(None, None);
        assert_eq!(unresolved_check.status, CheckStatus::Warn);
        assert_eq!(unresolved_check.summary, "no configuration file found");
        assert!(
            unresolved_check
                .details
                .iter()
                .any(|line| line.contains("expected path: ~/.config/ox/config.toml"))
        );
        assert!(unresolved_loaded.is_none());

        let missing_default_path = dir.path().join("missing-dir").join("config.toml");
        let (missing_check, missing_loaded) =
            check_config(None, Some(missing_default_path.clone()));
        assert_eq!(missing_check.status, CheckStatus::Warn);
        assert_eq!(
            missing_check.summary,
            format!(
                "no configuration file found at {}",
                missing_default_path.display()
            )
        );
        assert!(missing_loaded.is_none());

        let empty_dir = dir.path().join("empty-config-dir");
        std::fs::create_dir_all(&empty_dir).expect("create empty config dir");
        let expected_empty_config = empty_dir.join("config.toml");
        let (empty_check, empty_loaded) = check_config(None, Some(expected_empty_config.clone()));
        assert_eq!(empty_check.status, CheckStatus::Warn);
        assert_eq!(
            empty_check.summary,
            format!("no configuration file found in {}", empty_dir.display())
        );
        assert_eq!(
            empty_check.details,
            vec![format!(
                "expected path: {}",
                expected_empty_config.display()
            )]
        );
        assert!(empty_loaded.is_none());
    }

    #[test]
    fn check_config_warns_on_missing_provider_credentials_outside_tls_proxy() {
        let dir = TempDir::new().expect("tempdir");

        let missing_credentials_path = dir.path().join("missing-credentials.toml");
        std::fs::write(
            &missing_credentials_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "   "

                [providers.custom]
                wire = "google"
                extra_headers = {{ X-Custom = "value" }}

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"
            "#},
        )
        .expect("write missing credentials config");

        let (warn_check, loaded) = check_config(Some(missing_credentials_path.clone()), None);
        assert_eq!(warn_check.status, CheckStatus::Warn);
        assert!(warn_check.summary.contains("2 warning(s)"));
        assert!(warn_check.details.iter().any(|line| {
            line.contains("provider `openai` has no credential source configured")
                && line.contains("OPENAI_API_KEY")
        }));
        assert!(warn_check.details.iter().any(|line| {
            line.contains("provider `custom` has no credential source configured")
                && line.contains("GEMINI_API_KEY")
        }));

        let tls_check = check_tls_proxy(loaded.as_ref());
        assert_eq!(tls_check.status, CheckStatus::Pass);

        let (env_pass_check, _) =
            check_config_with_bundled(Some(missing_credentials_path.clone()), None, &[], |var| {
                match var {
                    "OPENAI_API_KEY" | "GEMINI_API_KEY" => Some("env-token".to_owned()),
                    _ => None,
                }
            });
        assert_eq!(env_pass_check.status, CheckStatus::Pass);

        let (blank_env_check, _) =
            check_config_with_bundled(Some(missing_credentials_path), None, &[], |var| match var {
                "OPENAI_API_KEY" => Some("   ".to_owned()),
                "GEMINI_API_KEY" => Some("env-token".to_owned()),
                _ => None,
            });
        assert_eq!(blank_env_check.status, CheckStatus::Warn);
        assert!(blank_env_check.summary.contains("1 warning(s)"));

        let key_file = dir.path().join("api.key");
        std::fs::write(&key_file, "secret\n").expect("write key file");
        let key_file_display = key_file.display();

        let all_credentials_path = dir.path().join("all-credentials.toml");
        std::fs::write(
            &all_credentials_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai_header]
                wire = "openai"
                extra_headers = {{ Authorization = "Bearer token" }}

                [providers.anthropic_header]
                wire = "anthropic"
                extra_headers = {{ x-api-key = "key" }}

                [providers.google_header]
                wire = "google"
                extra_headers = {{ x-goog-api-key = "key" }}

                [providers.file_based]
                wire = "openai"
                api_key_file = "{key_file_display}"

                [providers.cmd_based]
                wire = "anthropic"
                auth_command = ["echo", "token"]

                [models.fast]
                provider = "openai_header"
                model = "{TEST_MODEL}"
            "#},
        )
        .expect("write all credentials config");

        let (pass_check, _) = check_config(Some(all_credentials_path), None);
        assert_eq!(pass_check.status, CheckStatus::Pass);
    }

    #[test]
    fn check_packages_reports_metadata_and_min_ox_version_warnings() {
        let dir = TempDir::new().expect("tempdir");
        let bundled = dir.path().join("bundled");
        let future_pkg = dir.path().join("future-pkg");
        let user_root = dir.path().join("user");

        std::fs::create_dir_all(&bundled).expect("create bundled");
        std::fs::write(
            bundled.join("package.toml"),
            formatdoc! {r#"
                name = "default"
                version = "{}"
                min_ox_version = "{}"
            "#, env!("CARGO_PKG_VERSION"), env!("CARGO_PKG_VERSION")},
        )
        .expect("write bundled manifest");

        std::fs::create_dir_all(&future_pkg).expect("create future pkg");
        std::fs::write(
            future_pkg.join("package.toml"),
            indoc! {r#"
                name = "future"
                version = "9.0.0"
                min_ox_version = "99.0.0"
            "#},
        )
        .expect("write future manifest");

        std::fs::create_dir_all(&user_root).expect("create user root");
        std::fs::write(
            user_root.join("config.toml"),
            format!(r#"package_roots = ["{}"]"#, future_pkg.display()),
        )
        .expect("write user config");

        let ok_loaded =
            Config::load_bundled_only(std::slice::from_ref(&bundled)).expect("load bundled only");
        let ok_check = check_packages(Some(&ok_loaded), None);
        assert_eq!(ok_check.status, CheckStatus::Pass);
        assert_eq!(ok_check.summary, "1 package(s) discovered");
        assert!(ok_check.details[0].contains("bundled: default v"));

        let warn_loaded = Config::load_from_dir_with_bundled(&user_root, &[bundled])
            .expect("load with future pkg");
        let warn_check = check_packages(Some(&warn_loaded), None);
        assert_eq!(warn_check.status, CheckStatus::Warn);
        assert_eq!(
            warn_check.summary,
            "2 package(s) discovered with 1 warning(s)"
        );
        assert!(
            warn_check
                .details
                .iter()
                .any(|line| line.contains("package_root: future v9.0.0"))
        );
        assert!(
            warn_check
                .details
                .iter()
                .any(|line| line.contains("requires ox >= 99.0.0"))
        );
    }

    #[test]
    fn check_models_catalog_fails_on_unknown_extends_target() {
        let dir = TempDir::new().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            indoc! {r#"
                [providers.relay]
                wire = "openai"

                [models.broken]
                provider = "relay"
                model = "custom-deployment"
                extends = "nonexistent-base"
            "#},
        )
        .expect("write config");
        let loaded = Config::load_from_file(&config_path).expect("load config");

        let check = check_models_catalog(Some(&loaded), Some(&config_path), None);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.details.iter().any(|d| d.contains("nonexistent-base")));
    }

    #[test]
    fn check_prompts_deduplicates_duplicate_roots_and_warns_on_dangling_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let project_prompts = workdir.join(".ox").join("prompts");
        std::fs::create_dir_all(&project_prompts).expect("create project prompts");
        std::fs::write(project_prompts.join("instructions.md"), "Override {{cwd}}")
            .expect("write prompt override");

        let user_cfg = dir.path().join("user-cfg");
        std::fs::create_dir_all(&user_cfg).expect("create user cfg");
        std::os::unix::fs::symlink(&project_prompts, user_cfg.join("prompts"))
            .expect("symlink duplicate prompts dir");

        let dedup = check_prompts(None, Some(&user_cfg), &workdir, TrustDecision::Allowed);
        assert_eq!(dedup.status, CheckStatus::Pass);
        assert_eq!(dedup.summary, "1 prompt override(s) valid");

        let dangling_cfg = dir.path().join("dangling-cfg");
        std::fs::create_dir_all(&dangling_cfg).expect("create dangling cfg");
        std::os::unix::fs::symlink(
            dir.path().join("missing-prompts"),
            dangling_cfg.join("prompts"),
        )
        .expect("create dangling prompts symlink");

        let dangling = check_prompts(
            None,
            Some(&dangling_cfg),
            &workdir,
            TrustDecision::Untrusted,
        );
        assert_eq!(dangling.status, CheckStatus::Warn);
        assert!(
            dangling
                .details
                .iter()
                .any(|d| d.contains("dangling prompt directory symlink")),
            "expected dangling symlink detail, got {:?}",
            dangling.details
        );
    }

    #[test]
    fn check_hooks_flags_empty_command_invalid_glob_and_missing_executable() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let scripts_dir = workdir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");

        for hook in [
            dir.path().join("my-hook"),
            scripts_dir.join("local-hook.sh"),
        ] {
            std::fs::write(&hook, "").expect("create hook");
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }

        let valid = check_hooks(
            &[
                HookConfig {
                    event: HookEvent::PreToolUse,
                    matchers: vec!["bash".into(), "github__*".into()],
                    command: vec!["my-hook".into()],
                    timeout_ms: None,
                    on_error: HookErrorPolicy::Allow,
                },
                HookConfig {
                    event: HookEvent::PostToolUse,
                    matchers: Vec::new(),
                    command: vec!["./scripts/local-hook.sh".into()],
                    timeout_ms: None,
                    on_error: HookErrorPolicy::Allow,
                },
            ],
            2,
            &workdir,
            Some(OsStr::new(dir.path())),
        );
        assert_eq!(valid.status, CheckStatus::Pass);
        assert!(valid.summary.contains("2 command hook(s), 2 plugin hook"));

        let missing_bin = check_hooks(
            &[HookConfig {
                event: HookEvent::PreToolUse,
                matchers: Vec::new(),
                command: vec!["nonexistent-hook-bin".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            }],
            0,
            &workdir,
            Some(OsStr::new(dir.path())),
        );
        assert_eq!(missing_bin.status, CheckStatus::Warn);
        assert!(
            missing_bin
                .details
                .iter()
                .any(|d| d.contains("not found on PATH"))
        );

        let missing_rel = check_hooks(
            &[HookConfig {
                event: HookEvent::PreToolUse,
                matchers: Vec::new(),
                command: vec!["./scripts/missing.sh".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            }],
            0,
            &workdir,
            Some(OsStr::new(dir.path())),
        );
        assert_eq!(missing_rel.status, CheckStatus::Warn);
        assert!(
            missing_rel
                .details
                .iter()
                .any(|d| d.contains("not found or not executable"))
        );

        let bad_glob = check_hooks(
            &[HookConfig {
                event: HookEvent::PreToolUse,
                matchers: vec!["[unclosed".into()],
                command: vec!["my-hook".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            }],
            0,
            &workdir,
            Some(OsStr::new(dir.path())),
        );
        assert_eq!(bad_glob.status, CheckStatus::Fail);

        let empty_cmd = check_hooks(
            &[HookConfig {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                command: Vec::new(),
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            }],
            0,
            &workdir,
            None,
        );
        assert_eq!(empty_cmd.status, CheckStatus::Fail);
    }

    #[test]
    fn resolve_stats_db_path_matches_plugin_precedence() {
        let stats_plugin = |config: serde_json::Value| PluginConfig {
            name: "stats".to_owned(),
            command: Vec::new(),
            enabled: None,
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config,
        };

        let cli_path = PathBuf::from("/cli/stats.db");
        let config_path = PathBuf::from("/config/stats.db");
        let env_path = OsStr::new("/env/stats.db");
        let configured = [stats_plugin(json!({ "db_path": config_path }))];

        assert_eq!(
            resolve_stats_db_path(Some(cli_path.clone()), &configured, Some(env_path)),
            Some(cli_path)
        );
        assert_eq!(
            resolve_stats_db_path(None, &configured, Some(env_path)),
            Some(config_path.clone())
        );
        assert_eq!(
            resolve_stats_db_path(None, &[], Some(env_path)),
            Some(PathBuf::from("/env/stats.db"))
        );
        assert_eq!(
            resolve_stats_db_path(None, &[], Some(OsStr::new(""))),
            default_stats_db_path()
        );

        let preserved_across_null = [
            stats_plugin(json!({ "db_path": config_path })),
            stats_plugin(serde_json::Value::Null),
        ];
        assert_eq!(
            resolve_stats_db_path(None, &preserved_across_null, Some(env_path)),
            Some(config_path)
        );

        let cleared_by_empty_object = [
            stats_plugin(json!({ "db_path": "/first/stats.db" })),
            stats_plugin(json!({})),
        ];
        assert_eq!(
            resolve_stats_db_path(None, &cleared_by_empty_object, Some(env_path)),
            Some(PathBuf::from("/env/stats.db"))
        );

        let overridden_with_empty = [
            stats_plugin(json!({ "db_path": "/first/stats.db" })),
            stats_plugin(json!({ "db_path": "" })),
        ];
        assert_eq!(
            resolve_stats_db_path(None, &overridden_with_empty, Some(env_path)),
            Some(PathBuf::from("/env/stats.db"))
        );

        let plugin_env_override = [PluginConfig {
            env: BTreeMap::from([("OX_STATS_DB".to_owned(), "/plugin-env/stats.db".to_owned())]),
            ..stats_plugin(serde_json::Value::Null)
        }];
        assert_eq!(
            resolve_stats_db_path(None, &plugin_env_override, Some(env_path)),
            Some(PathBuf::from("/plugin-env/stats.db"))
        );

        let plugin_env_clears_host = [PluginConfig {
            env: BTreeMap::from([("OX_STATS_DB".to_owned(), String::new())]),
            ..stats_plugin(serde_json::Value::Null)
        }];
        assert_eq!(
            resolve_stats_db_path(None, &plugin_env_clears_host, Some(env_path)),
            default_stats_db_path()
        );

        let disabled = [PluginConfig {
            enabled: Some(false),
            env: BTreeMap::from([("OX_STATS_DB".to_owned(), "/plugin-env/stats.db".to_owned())]),
            ..stats_plugin(json!({ "db_path": "/disabled/stats.db" }))
        }];
        assert_eq!(
            resolve_stats_db_path(None, &disabled, Some(env_path)),
            Some(PathBuf::from("/env/stats.db"))
        );
    }

    #[test]
    fn storage_check_from_inspection_classifies_missing_ok_corrupt_and_future_schema() {
        let missing = SqliteInspection {
            path: PathBuf::from("/tmp/missing.db"),
            exists: false,
            size_bytes: 0,
            wal_size_bytes: 0,
            schema_version: None,
            max_supported_version: 1,
            integrity_ok: false,
            error: None,
        };
        assert_eq!(
            storage_check_from_inspection("storage:stats.db", &missing).status,
            CheckStatus::Pass
        );

        let ok = SqliteInspection {
            exists: true,
            size_bytes: 4096,
            wal_size_bytes: 512,
            schema_version: Some(1),
            integrity_ok: true,
            ..missing.clone()
        };
        let ok_check = storage_check_from_inspection("storage:stats.db", &ok);
        assert_eq!(ok_check.status, CheckStatus::Pass);
        assert!(ok_check.summary.contains("v1"));

        let future = SqliteInspection {
            schema_version: Some(99),
            ..ok.clone()
        };
        assert_eq!(
            storage_check_from_inspection("storage:stats.db", &future).status,
            CheckStatus::Fail
        );

        let corrupt = SqliteInspection {
            integrity_ok: false,
            error: Some("file is not a database".into()),
            ..ok
        };
        assert_eq!(
            storage_check_from_inspection("storage:stats.db", &corrupt).status,
            CheckStatus::Fail
        );
    }

    #[test]
    fn storage_check_from_inspection_warns_only_when_wal_exceeds_threshold() {
        let large_main_db = SqliteInspection {
            path: PathBuf::from("/tmp/sessions.db"),
            exists: true,
            size_bytes: 512 * 1024 * 1024,
            wal_size_bytes: 1024,
            schema_version: Some(1),
            max_supported_version: 1,
            integrity_ok: true,
            error: None,
        };
        let pass_check = super::storage_check_from_inspection_with_wal_threshold(
            "storage:sessions.db",
            &large_main_db,
            super::SQLITE_WAL_WARN_BYTES,
            Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
        );
        assert_eq!(pass_check.status, CheckStatus::Pass);
        assert!(pass_check.summary.contains("536870912 bytes"));

        let large_wal = SqliteInspection {
            wal_size_bytes: super::SQLITE_WAL_WARN_BYTES,
            ..large_main_db
        };
        let warn_check = super::storage_check_from_inspection_with_wal_threshold(
            "storage:sessions.db",
            &large_wal,
            super::SQLITE_WAL_WARN_BYTES,
            Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
        );
        assert_eq!(warn_check.status, CheckStatus::Warn);
        assert!(warn_check.summary.contains("large WAL sidecar"));
        assert!(
            warn_check
                .details
                .iter()
                .any(|d| d.contains("ox sessions vacuum"))
        );
        assert!(!warn_check.details.iter().any(|d| d.contains("prune")));
    }

    #[test]
    fn redact_proxy_url_masks_credentials_and_preserves_plain_urls() {
        assert_eq!(
            redact_proxy_url("http://user:s3cr3t@proxy.example.com:8080/path"),
            "http://[REDACTED]@proxy.example.com:8080/path"
        );
        assert_eq!(
            redact_proxy_url("https://user:p@ss@proxy.example.com:8443"),
            "https://[REDACTED]@proxy.example.com:8443"
        );
        assert_eq!(
            redact_proxy_url("http://proxy.example.com:8080"),
            "http://proxy.example.com:8080"
        );
        assert_eq!(
            redact_proxy_url("socks5://user@127.0.0.1:1080"),
            "socks5://[REDACTED]@127.0.0.1:1080"
        );
    }

    #[tokio::test]
    async fn run_doctor_redacts_inline_credentials_from_malformed_toml_in_text_and_json() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");
        let secret = "sk-synthetic-doctor-toml-secret-12345";
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                [providers.openai]
                wire = "openai"
                api_key = "{secret}" trailing_syntax_error
            "#},
        )
        .expect("write malformed config");

        let session_db = dir.path().join("missing-sessions.db");
        let stats_db = dir.path().join("missing-stats.db");

        for json in [false, true] {
            let mut out = Vec::new();
            let _err = run_doctor(
                DoctorArgs {
                    config: Some(config_path.clone()),
                    cwd: Some(workdir.clone()),
                    trust: false,
                    session_db: Some(session_db.clone()),
                    stats_db: Some(stats_db.clone()),
                    json,
                },
                &mut out,
            )
            .await
            .expect_err("malformed config must fail doctor");

            let rendered = String::from_utf8(out).expect("utf-8 doctor output");
            assert!(
                rendered.contains("line 3, column "),
                "expected redacted line/column location (json={json}): {rendered}"
            );
            assert!(
                !rendered.contains(secret),
                "doctor output leaked inline TOML credential (json={json}): {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn run_doctor_redacts_plugin_command_arguments_in_diagnostics() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");
        let secret_arg = "sk-synthetic-plugin-arg-secret-67890";
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            formatdoc! {r#"
                default_model = "fast"

                [providers.openai]
                wire = "openai"
                api_key = "test-key"

                [models.fast]
                provider = "openai"
                model = "{TEST_MODEL}"

                [[plugins]]
                name = "secret-args"
                command = ["false", "--api-key", "{secret_arg}"]

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .expect("write config");

        let session_db = dir.path().join("missing-sessions.db");
        let stats_db = dir.path().join("missing-stats.db");

        for json in [false, true] {
            let mut out = Vec::new();
            let _err = run_doctor(
                DoctorArgs {
                    config: Some(config_path.clone()),
                    cwd: Some(workdir.clone()),
                    trust: false,
                    session_db: Some(session_db.clone()),
                    stats_db: Some(stats_db.clone()),
                    json,
                },
                &mut out,
            )
            .await
            .expect_err("broken plugin must fail doctor");

            let rendered = String::from_utf8(out).expect("utf-8 doctor output");
            assert!(
                rendered.contains("command: false (2 arg(s) redacted)"),
                "expected redacted plugin command line (json={json}): {rendered}"
            );
            assert!(
                !rendered.contains("--api-key") && !rendered.contains(secret_arg),
                "doctor output leaked plugin command arguments (json={json}): {rendered}"
            );
        }
    }
}
