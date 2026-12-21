//! Workspace instructions, skills, prompts, plugins, and hooks diagnostics.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use ox_core::config::LoadedConfig;
use ox_core::hooks::{HookConfig, validate_glob};
use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig};
use ox_core::prompt::{AGENTS_FILENAME, SystemPromptBuilder, load_instructions};
use ox_core::skills::SkillRegistry;
use ox_core::trust::TrustDecision;

use super::{CheckStatus, DiagnosticCheck};
use crate::workspace::collect_skill_roots;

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

pub(super) fn check_skills(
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

pub(super) async fn check_plugins(plugins: &[PluginConfig]) -> (Vec<DiagnosticCheck>, usize) {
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

        let command_detail = format!(
            "command: {}",
            format_plugin_command_for_diagnostics(&cfg.command)
        );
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
                    details: vec![command_detail],
                });
            }
            Err(err) => {
                checks.push(DiagnosticCheck {
                    name: check_name,
                    status: CheckStatus::Fail,
                    summary: "failed to start or initialize plugin".to_owned(),
                    details: vec![command_detail, err.to_string()],
                });
            }
        }
    }

    (checks, total_plugin_hooks)
}

pub(super) fn check_hooks(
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
