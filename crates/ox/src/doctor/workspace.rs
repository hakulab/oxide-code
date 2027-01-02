//! Workspace instructions, skills, prompts, and plugin diagnostics.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use futures_util::{StreamExt as _, stream};
use ox_core::config::LoadedConfig;
use ox_core::plugin::{
    NoopHostCallback, PluginClient, PluginConfig, PluginDiagnostic, PluginDiagnosticStatus,
    PluginHookSubscription, PluginServiceState, PluginServiceStatus,
};
use ox_core::prompt::{AGENTS_FILENAME, SystemPromptBuilder, load_instructions};
use ox_core::trust::TrustDecision;

use super::{CheckStatus, DiagnosticCheck};

pub(super) const MAX_DOCTOR_PLUGIN_PROBES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PluginProbeStatus {
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PluginProbeResult {
    pub(super) config_name: String,
    pub(super) manifest_name: Option<String>,
    pub(super) permission_classifier: bool,
    pub(super) hooks: Vec<PluginHookSubscription>,
    pub(super) services: Vec<PluginServiceStatus>,
    pub(super) status: PluginProbeStatus,
}

pub(super) fn check_instructions(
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

pub(super) fn check_skills_from_plugins(probes: &[PluginProbeResult]) -> DiagnosticCheck {
    let Some(probe) = probes.iter().find(|probe| {
        probe.config_name == "skills" || probe.manifest_name.as_deref() == Some("skills")
    }) else {
        return DiagnosticCheck {
            name: "skills".to_owned(),
            status: CheckStatus::Pass,
            summary: "0 skill(s) discovered (skills plugin not enabled)".to_owned(),
            details: Vec::new(),
        };
    };

    if let PluginProbeStatus::Failed(reason) = &probe.status {
        return DiagnosticCheck {
            name: "skills".to_owned(),
            status: CheckStatus::Warn,
            summary: "skills plugin failed to initialize".to_owned(),
            details: vec![reason.clone()],
        };
    }

    let Some(service) = probe
        .services
        .iter()
        .find(|service| service.name == "skills")
    else {
        return DiagnosticCheck {
            name: "skills".to_owned(),
            status: CheckStatus::Pass,
            summary: "0 skill(s) discovered".to_owned(),
            details: Vec::new(),
        };
    };

    let status = match service.state {
        PluginServiceState::Ready => CheckStatus::Pass,
        PluginServiceState::Degraded
        | PluginServiceState::AuthRequired
        | PluginServiceState::Unknown => CheckStatus::Warn,
        PluginServiceState::Failed => CheckStatus::Fail,
    };
    let summary = service
        .summary
        .clone()
        .unwrap_or_else(|| "0 skill(s) discovered".to_owned());
    let details = service
        .error
        .as_deref()
        .map(|err| {
            err.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    DiagnosticCheck {
        name: "skills".to_owned(),
        status,
        summary,
        details,
    }
}

pub(super) fn check_prompts(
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

pub(super) async fn check_plugins(
    plugins: &[PluginConfig],
    workdir: &Path,
) -> (Vec<DiagnosticCheck>, Vec<PluginProbeResult>) {
    let callback = Arc::new(NoopHostCallback);
    let probe_futures: Vec<_> = plugins
        .iter()
        .filter(|cfg| cfg.is_enabled())
        .map(|cfg| probe_plugin(cfg, workdir, Arc::clone(&callback)))
        .collect();
    let results: Vec<(Vec<DiagnosticCheck>, PluginProbeResult)> = stream::iter(probe_futures)
        .buffered(MAX_DOCTOR_PLUGIN_PROBES)
        .collect()
        .await;
    let mut checks = Vec::new();
    let mut probes = Vec::new();
    for (plugin_checks, probe) in results {
        checks.extend(plugin_checks);
        probes.push(probe);
    }
    (checks, probes)
}

async fn probe_plugin(
    cfg: &PluginConfig,
    workdir: &Path,
    callback: Arc<NoopHostCallback>,
) -> (Vec<DiagnosticCheck>, PluginProbeResult) {
    let check_name = format!("plugin:{}", cfg.name);
    if cfg.command.is_empty() {
        let reason = "plugin command is empty".to_owned();
        return (
            vec![DiagnosticCheck {
                name: check_name,
                status: CheckStatus::Fail,
                summary: reason.clone(),
                details: Vec::new(),
            }],
            PluginProbeResult {
                config_name: cfg.name.clone(),
                manifest_name: None,
                permission_classifier: false,
                hooks: Vec::new(),
                services: Vec::new(),
                status: PluginProbeStatus::Failed(reason),
            },
        );
    }

    let command_detail = format!(
        "command: {}",
        format_plugin_command_for_diagnostics(&cfg.command)
    );
    match PluginClient::spawn_in_dir(cfg, Some(workdir), callback).await {
        Ok(client) => {
            let manifest = client.manifest();
            let tool_count = manifest.tools.len();
            let hook_count = manifest.hooks.len();
            let version = manifest.version.clone();
            let manifest_name = manifest.name.clone();
            let permission_classifier = manifest.capabilities.permission_classifier;
            let hooks = manifest.hooks.clone();
            let services = manifest.services.clone();
            let mut checks = Vec::with_capacity(1 + manifest.diagnostics.len());
            checks.push(DiagnosticCheck {
                name: check_name,
                status: CheckStatus::Pass,
                summary: format!(
                    "{manifest_name} v{version} ({tool_count} tool(s), {hook_count} hook(s))"
                ),
                details: vec![command_detail],
            });
            checks.extend(project_plugin_diagnostics(&cfg.name, &manifest.diagnostics));
            _ = client.shutdown().await;

            (
                checks,
                PluginProbeResult {
                    config_name: cfg.name.clone(),
                    manifest_name: Some(manifest_name),
                    permission_classifier,
                    hooks,
                    services,
                    status: PluginProbeStatus::Ready,
                },
            )
        }

        Err(err) => {
            let reason = err.to_string();
            (
                vec![DiagnosticCheck {
                    name: check_name,
                    status: CheckStatus::Fail,
                    summary: "failed to start or initialize plugin".to_owned(),
                    details: vec![command_detail, reason.clone()],
                }],
                PluginProbeResult {
                    config_name: cfg.name.clone(),
                    manifest_name: None,
                    permission_classifier: false,
                    hooks: Vec::new(),
                    services: Vec::new(),
                    status: PluginProbeStatus::Failed(reason),
                },
            )
        }
    }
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

fn project_plugin_diagnostics(
    plugin_name: &str,
    diagnostics: &[PluginDiagnostic],
) -> Vec<DiagnosticCheck> {
    let mut suffix_counts: HashMap<&str, usize> = HashMap::new();
    diagnostics
        .iter()
        .map(|diag| {
            let trimmed = diag.name.trim();
            let suffix = if trimmed.is_empty() {
                "diagnostic"
            } else {
                trimmed
            };
            let count = suffix_counts.entry(suffix).or_insert(0);
            *count += 1;
            let name = if *count == 1 {
                format!("plugin:{plugin_name}:{suffix}")
            } else {
                format!("plugin:{plugin_name}:{suffix}#{count}")
            };
            let status = match diag.status {
                PluginDiagnosticStatus::Pass => CheckStatus::Pass,
                PluginDiagnosticStatus::Warn | PluginDiagnosticStatus::Unknown => CheckStatus::Warn,
                PluginDiagnosticStatus::Fail => CheckStatus::Fail,
            };
            DiagnosticCheck {
                name,
                status,
                summary: diag.summary.clone(),
                details: diag.details.clone(),
            }
        })
        .collect()
}
