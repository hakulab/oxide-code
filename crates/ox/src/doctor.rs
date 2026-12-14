//! Offline read-only diagnostics (`ox doctor`) and hook trace inspection.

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
use ox_core::config::{Config, LoadedConfig};
use ox_core::hooks::{HookConfig, validate_glob};
use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig};
use ox_core::prompt::{AGENTS_FILENAME, SystemPromptBuilder, load_instructions};
use ox_core::session::SessionStore;
use ox_core::skills::SkillRegistry;
use ox_core::sqlite::SqliteInspection;
use ox_core::state::{
    HookTraceEvent, StateStore, default_state_db_path, read_hook_traces_readonly,
};
use ox_core::trust::TrustDecision;
use serde::Serialize;

use crate::logging;
use crate::runtime::{
    ConfigSource, load_model_catalog, resolve_config_source, resolve_default_config_path,
    resolve_workdir, user_catalog_path_from_config,
};
use crate::sessions::resolve_session_db_path;
use crate::workspace::{collect_skill_roots, resolve_effective_plugins, resolve_workspace_trust};

const DEFAULT_TRACE_LIMIT: usize = 20;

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
    /// Override the SQLite state database path.
    #[arg(long)]
    pub(crate) state_db: Option<PathBuf>,
    /// Emit the diagnostic report as pretty-printed JSON.
    #[arg(long)]
    pub(crate) json: bool,
    /// Maximum number of recent hook traces to display.
    #[arg(long, default_value_t = DEFAULT_TRACE_LIMIT)]
    pub(crate) trace_limit: usize,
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
pub(crate) struct DoctorSummary {
    /// Number of passing checks.
    pub(crate) pass: usize,
    /// Number of warning checks.
    pub(crate) warn: usize,
    /// Number of failing checks.
    pub(crate) fail: usize,
}

/// Read-only snapshot of recent hook execution traces from `state.db`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HookTraceSection {
    /// Total number of hook trace rows stored in `state.db`.
    pub(crate) total: usize,
    /// Number of hook trace rows included in `entries`.
    pub(crate) shown: usize,
    /// Most recent hook execution trace entries (newest first).
    pub(crate) entries: Vec<HookTraceEvent>,
}

/// Complete diagnostic report produced by `ox doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DoctorReport {
    /// Ordered list of diagnostic check results.
    pub(crate) checks: Vec<DiagnosticCheck>,
    /// Recent hook execution traces read from `state.db`.
    pub(crate) hook_traces: HookTraceSection,
    /// Aggregate check counts.
    pub(crate) summary: DoctorSummary,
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

/// Collects all diagnostic checks and recent hook traces without writing to stdout.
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

    let (config_check, loaded_config) =
        check_config(args.config.clone(), default_config_path.clone());
    checks.push(config_check);

    let catalog_config_path = args.config.as_deref().or(default_config_path.as_deref());
    checks.push(check_models_catalog(catalog_config_path, project_root));

    checks.push(check_instructions(
        loaded_config.as_ref(),
        default_config_dir.as_deref(),
        &workdir,
        trust,
    ));

    checks.push(check_skills(loaded_config.as_ref(), &workdir, trust));

    checks.push(check_prompts(
        loaded_config.as_ref(),
        default_config_dir.as_deref(),
        &workdir,
        trust,
    ));

    let configured_plugins: &[PluginConfig] = loaded_config
        .as_ref()
        .map_or(&[], |loaded| loaded.config.plugins.as_slice());
    let effective_plugins = resolve_effective_plugins(configured_plugins, &workdir, trust);
    let (plugin_checks, plugin_hook_count) = check_plugins(&effective_plugins).await;
    checks.extend(plugin_checks);

    let configured_hooks: &[HookConfig] = loaded_config
        .as_ref()
        .map_or(&[], |loaded| loaded.config.hooks.as_slice());
    let path_env = env::var_os("PATH");
    checks.push(check_hooks(
        configured_hooks,
        plugin_hook_count,
        &workdir,
        path_env.as_deref(),
    ));

    checks.push(check_session_storage(args.session_db.clone()));
    let (state_check, hook_traces) = check_state_storage(args.state_db.clone(), args.trace_limit);
    checks.push(state_check);

    checks.push(check_tls_proxy(loaded_config.as_ref()));

    let mut summary = DoctorSummary::default();
    for check in &checks {
        match check.status {
            CheckStatus::Pass => summary.pass += 1,
            CheckStatus::Warn => summary.warn += 1,
            CheckStatus::Fail => summary.fail += 1,
        }
    }

    Ok(DoctorReport {
        checks,
        hook_traces,
        summary,
    })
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

fn check_config(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> (DiagnosticCheck, Option<LoadedConfig>) {
    let Some(source) = resolve_config_source(config_path, default_config_path) else {
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Warn,
                summary: "no configuration file found".to_owned(),
                details: Vec::new(),
            },
            None,
        );
    };

    let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
    let display_path = match &source {
        ConfigSource::File(path) | ConfigSource::Dir(path) => path.clone(),
    };

    let loaded = match source {
        ConfigSource::File(file) => Config::load_from_file(&file),
        ConfigSource::Dir(dir) => Config::load_from_dir(&dir),
    };

    let loaded = match loaded {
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

    if is_dir_fallback
        && loaded.sources.is_empty()
        && loaded.package_roots.is_empty()
        && loaded.themes.is_empty()
        && loaded.tui_presets.is_empty()
    {
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Warn,
                summary: format!("no configuration file found in {}", display_path.display()),
                details: Vec::new(),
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

    let summary = format!(
        "loaded {} source(s): {} provider(s), {} model(s), {} profile(s)",
        loaded.sources.len(),
        cfg.providers.len(),
        cfg.models.len(),
        cfg.profiles.len(),
    );
    (
        DiagnosticCheck {
            name: "config".to_owned(),
            status: CheckStatus::Pass,
            summary,
            details,
        },
        Some(loaded),
    )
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

fn check_models_catalog(
    config_path: Option<&Path>,
    project_root: Option<&Path>,
) -> DiagnosticCheck {
    let user_path = user_catalog_path_from_config(config_path);
    match load_model_catalog(user_path.as_deref(), project_root) {
        Ok(catalog) => {
            let mut details = Vec::new();
            if let Some(path) = user_path.filter(|p| p.is_file()) {
                details.push(format!("user catalog: {}", path.display()));
            }
            if let Some(root) = project_root {
                let project_path = root.join(".ox").join("models.toml");
                if project_path.is_file() {
                    details.push(format!("project catalog: {}", project_path.display()));
                }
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
    default_config_dir: Option<&Path>,
    workdir: &Path,
    trust: TrustDecision,
) -> DiagnosticCheck {
    let mut paths = match loaded_config {
        Some(loaded) => loaded.instruction_files(),
        None => default_config_dir
            .map(|dir| vec![dir.join(AGENTS_FILENAME)])
            .unwrap_or_default(),
    };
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
    let package_skill_dirs: Vec<PathBuf> = loaded_config
        .map(|loaded| {
            loaded
                .package_roots
                .iter()
                .filter_map(|pkg| pkg.skills_dir.clone())
                .collect()
        })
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
    default_config_dir: Option<&Path>,
    workdir: &Path,
    trust: TrustDecision,
) -> DiagnosticCheck {
    let mut prompt_dirs = match loaded_config {
        Some(loaded) => loaded.prompt_dirs(),
        None => default_config_dir
            .map(|dir| vec![dir.join("prompts")])
            .unwrap_or_default(),
    };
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

        match PluginClient::spawn(cfg, callback.clone(), None).await {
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
                    details: vec![format!("command: {}", cfg.command.join(" "))],
                });
            }
            Err(err) => {
                checks.push(DiagnosticCheck {
                    name: check_name,
                    status: CheckStatus::Fail,
                    summary: "failed to start or initialize plugin".to_owned(),
                    details: vec![
                        format!("command: {}", cfg.command.join(" ")),
                        err.to_string(),
                    ],
                });
            }
        }
    }

    (checks, total_plugin_hooks)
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
    storage_check_from_inspection("storage:sessions.db", &inspection)
}

fn check_state_storage(
    override_path: Option<PathBuf>,
    trace_limit: usize,
) -> (DiagnosticCheck, HookTraceSection) {
    let Some(path) = override_path.or_else(default_state_db_path) else {
        return (
            DiagnosticCheck {
                name: "storage:state.db".to_owned(),
                status: CheckStatus::Warn,
                summary: "could not resolve state.db path".to_owned(),
                details: vec!["neither XDG_STATE_HOME nor HOME is set".to_owned()],
            },
            HookTraceSection::default(),
        );
    };

    let inspection = StateStore::inspect(&path);
    let mut check = storage_check_from_inspection("storage:state.db", &inspection);
    let hook_traces = if check.status == CheckStatus::Pass && inspection.exists {
        match read_hook_traces_readonly(&path, trace_limit) {
            Ok((total, entries)) => HookTraceSection {
                total,
                shown: entries.len(),
                entries,
            },
            Err(err) => {
                check.status = CheckStatus::Warn;
                check
                    .details
                    .push(format!("failed to read hook traces: {err}"));
                HookTraceSection::default()
            }
        }
    } else {
        HookTraceSection::default()
    };

    (check, hook_traces)
}

fn storage_check_from_inspection(name: &str, inspection: &SqliteInspection) -> DiagnosticCheck {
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
pub(crate) fn redact_proxy_url(raw: &str) -> String {
    let (prefix, rest) = match raw.find("://") {
        Some(idx) => (&raw[..idx + 3], &raw[idx + 3..]),
        None => ("", raw),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];

    match authority.rfind('@') {
        Some(at_idx) => format!("{prefix}[REDACTED]@{}", &authority[at_idx + 1..]) + suffix,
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

    if report.hook_traces.total == 0 {
        writeln!(out, "\nHook traces: none recorded")?;
    } else {
        writeln!(
            out,
            "\nHook traces (showing {} of {}):",
            report.hook_traces.shown, report.hook_traces.total
        )?;
        for trace in &report.hook_traces.entries {
            write!(
                out,
                "  - [{}] {} ({}: {}) {}ms",
                trace.decision, trace.event, trace.source_kind, trace.source, trace.duration_ms
            )?;
            if let Some(tool) = &trace.tool_name {
                write!(out, " tool={tool}")?;
            }
            if let Some(code) = trace.exit_code {
                write!(out, " exit={code}")?;
            }
            if let Some(err) = &trace.error {
                write!(out, " error={err}")?;
            }
            writeln!(out)?;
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
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use indoc::{formatdoc, indoc};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
    use ox_core::sqlite::SqliteInspection;
    use ox_core::state::{HookTraceEvent, StateStore};
    use ox_core::test_support::{TEST_MODEL, execute_state_sql};
    use tempfile::TempDir;

    use super::{
        CheckStatus, DoctorArgs, check_hooks, check_state_storage, collect_report,
        redact_proxy_url, run_doctor, storage_check_from_inspection,
    };
    use crate::test_support::mock_plugin_script;

    const DISABLE_OFFICIAL_PLUGINS_TOML: &str = indoc! {r#"
        [[plugins]]
        name = "compaction"
        enabled = false

        [[plugins]]
        name = "memory"
        enabled = false

        [[plugins]]
        name = "stats"
        enabled = false

        [[plugins]]
        name = "tools"
        enabled = false

        [[plugins]]
        name = "guard"
        enabled = false

        [[plugins]]
        name = "mcp"
        enabled = false
    "#};

    const NOOP_HOOK_SCRIPT: &str = indoc! {"
        #!/bin/sh
        exit 0
    "};

    #[tokio::test]
    async fn run_doctor_reports_plugin_hook_traces_and_json_without_creating_missing_session_db() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("create workdir");

        let key_file = dir.path().join("api.key");
        std::fs::write(&key_file, "super-secret-token-value\n").expect("write key file");

        let state_db = dir.path().join("state.db");
        let session_db = dir.path().join("missing-sessions.db");
        {
            let store = StateStore::open(&state_db).expect("open state store");
            store
                .record_hook_trace(&HookTraceEvent {
                    ts_ms: 10_000,
                    session_id: Some("s-1".into()),
                    event: "PreToolUse".into(),
                    tool_name: Some("bash".into()),
                    matcher: Some("bash".into()),
                    source_kind: "command".into(),
                    source: "sh -c exit 0".into(),
                    exit_code: Some(0),
                    error: None,
                    duration_ms: 12,
                    on_error: "allow".into(),
                    decision: "allow".into(),
                })
                .expect("record trace");
        }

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
            state_db: Some(state_db.clone()),
            json: false,
            trace_limit: 5,
        };

        let mut human_out = Vec::new();
        run_doctor(args, &mut human_out)
            .await
            .expect("doctor should pass");
        let human = String::from_utf8(human_out).expect("utf8");
        assert!(human.contains("[PASS] environment:"));
        assert!(human.contains("[PASS] config:"));
        assert!(human.contains("[PASS] plugin:demo:"));
        assert!(human.contains("[PASS] storage:sessions.db: not yet created"));
        assert!(human.contains("[PASS] storage:state.db: ok"));
        assert!(human.contains("Hook traces (showing 1 of 1):"));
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
                state_db: Some(state_db),
                json: true,
                trace_limit: 5,
            },
            &mut json_out,
        )
        .await
        .expect("json doctor should pass");
        let parsed: serde_json::Value =
            serde_json::from_slice(&json_out).expect("valid json report");
        assert_eq!(parsed["summary"]["fail"], 0);
        assert_eq!(parsed["hook_traces"]["total"], 1);
        assert_eq!(parsed["hook_traces"]["shown"], 1);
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
        let state_db = dir.path().join("state.db");
        let report = collect_report(&DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: false,
            session_db: Some(session_db.clone()),
            state_db: Some(state_db.clone()),
            json: false,
            trace_limit: 5,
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
            !state_db.exists(),
            "doctor must not create missing state.db"
        );

        let mut out = Vec::new();
        let err = run_doctor(
            DoctorArgs {
                config: Some(config_path),
                cwd: Some(workdir),
                trust: false,
                session_db: Some(session_db),
                state_db: Some(state_db),
                json: false,
                trace_limit: 5,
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
        std::fs::create_dir_all(&workdir).expect("create workdir");

        std::fs::write(dir.path().join("models.toml"), "not = [valid toml")
            .expect("write malformed models.toml");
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
                command = ["sh", "-c", "exit 1"]

                {DISABLE_OFFICIAL_PLUGINS_TOML}
            "#},
        )
        .expect("write config");

        let session_db = dir.path().join("missing-sessions.db");
        let state_db = dir.path().join("missing-state.db");
        let report = collect_report(&DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: false,
            session_db: Some(session_db.clone()),
            state_db: Some(state_db.clone()),
            json: false,
            trace_limit: 5,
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
            !state_db.exists(),
            "doctor must not create missing state.db"
        );

        let mut out = Vec::new();
        let err = run_doctor(
            DoctorArgs {
                config: Some(config_path),
                cwd: Some(workdir),
                trust: false,
                session_db: Some(session_db),
                state_db: Some(state_db),
                json: false,
                trace_limit: 5,
            },
            &mut out,
        )
        .await
        .expect_err("doctor should fail on broken plugin and malformed models.toml");
        assert!(err.to_string().contains("failure(s)"));
    }

    #[test]
    fn check_hooks_flags_empty_command_invalid_glob_and_missing_executable() {
        let dir = TempDir::new().expect("tempdir");
        let workdir = dir.path().join("repo");
        let scripts_dir = workdir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");

        let bin = dir.path().join("my-hook");
        std::fs::write(&bin, NOOP_HOOK_SCRIPT).expect("write bin");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let rel_hook = scripts_dir.join("local-hook.sh");
        std::fs::write(&rel_hook, NOOP_HOOK_SCRIPT).expect("write rel hook");
        std::fs::set_permissions(&rel_hook, std::fs::Permissions::from_mode(0o755))
            .expect("chmod rel hook");

        let valid = check_hooks(
            &[
                HookConfig {
                    event: HookEvent::PreToolUse,
                    matchers: vec!["bash".into(), "mcp__*".into()],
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
    fn check_state_storage_downgrades_to_warn_when_hook_traces_query_fails() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("broken-traces.db");
        let store = StateStore::open(&db_path).expect("open state store");
        execute_state_sql(
            &store,
            "DROP TABLE hook_traces; CREATE TABLE hook_traces (wrong_col TEXT);",
        );
        drop(store);

        let (check, traces) = check_state_storage(Some(db_path), 10);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(traces.total, 0);
        assert_eq!(traces.entries, Vec::new());
        assert!(
            check
                .details
                .iter()
                .any(|d| d.contains("failed to read hook traces"))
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
            storage_check_from_inspection("storage:state.db", &missing).status,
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
        let ok_check = storage_check_from_inspection("storage:state.db", &ok);
        assert_eq!(ok_check.status, CheckStatus::Pass);
        assert!(ok_check.summary.contains("v1"));

        let future = SqliteInspection {
            schema_version: Some(99),
            ..ok.clone()
        };
        assert_eq!(
            storage_check_from_inspection("storage:state.db", &future).status,
            CheckStatus::Fail
        );

        let corrupt = SqliteInspection {
            integrity_ok: false,
            error: Some("file is not a database".into()),
            ..ok
        };
        assert_eq!(
            storage_check_from_inspection("storage:state.db", &corrupt).status,
            CheckStatus::Fail
        );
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
}
