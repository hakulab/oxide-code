//! Structured hook inventory for `ox doctor`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, validate_glob};

use super::workspace::{PluginProbeResult, PluginProbeStatus};
use super::{CheckStatus, DiagnosticCheck};

/// Origin of a hook subscription reported by `ox doctor`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum HookSource {
    CommandHook,
    Plugin(String),
}

impl HookSource {
    fn display_label(&self) -> String {
        match self {
            Self::CommandHook => "command hook".to_owned(),
            Self::Plugin(name) => format!("plugin:{name}"),
        }
    }
}

/// Validation status for a hook inventory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HookEntryStatus {
    Active,
    Warning(Vec<String>),
    Error(Vec<String>),
}

/// Deduplicated hook subscription entry reported by `ox doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HookInventoryEntry {
    pub(super) source: HookSource,
    pub(super) event: HookEvent,
    pub(super) matchers: Vec<String>,
    pub(super) on_error: HookErrorPolicy,
    pub(super) status: HookEntryStatus,
    pub(super) duplicate_count: usize,
}

pub(super) fn check_hooks(
    hooks: &[HookConfig],
    plugin_probes: &[PluginProbeResult],
    workdir: &Path,
    path_env: Option<&OsStr>,
) -> DiagnosticCheck {
    let (entries, plugin_hook_count, classifier_sources) =
        build_hook_inventory(hooks, plugin_probes, workdir, path_env);

    let mut has_fail = false;
    let mut has_warn = false;
    let mut details = Vec::new();

    if classifier_sources.is_empty() {
        details.push(
            "Auto permission classifier: unavailable (no PermissionRequest command hook or permission_classifier plugin active)"
                .to_owned(),
        );
    } else {
        let sources = classifier_sources.join(", ");
        details.push(format!("Auto permission classifier: active ({sources})"));
    }

    let mut diagnostics = Vec::new();
    for entry in &entries {
        match &entry.status {
            HookEntryStatus::Active => {}
            HookEntryStatus::Warning(messages) => {
                has_warn = true;
                diagnostics.extend(messages.iter().cloned());
            }
            HookEntryStatus::Error(messages) => {
                has_fail = true;
                diagnostics.extend(messages.iter().cloned());
            }
        }
        details.push(format_hook_entry(entry));
    }
    details.extend(diagnostics);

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

type HookKey = (u8, HookSource, Vec<String>, u8);

pub(super) fn build_hook_inventory(
    hooks: &[HookConfig],
    plugin_probes: &[PluginProbeResult],
    workdir: &Path,
    path_env: Option<&OsStr>,
) -> (Vec<HookInventoryEntry>, usize, Vec<String>) {
    let mut dedup: BTreeMap<HookKey, HookInventoryEntry> = BTreeMap::new();
    let mut classifier_sources = Vec::new();

    if collect_command_hooks(hooks, workdir, path_env, &mut dedup) {
        classifier_sources.push("command hook".to_owned());
    }
    let plugin_hook_count =
        collect_plugin_hooks(plugin_probes, &mut dedup, &mut classifier_sources);

    classifier_sources.sort();
    classifier_sources.dedup();
    (
        dedup.into_values().collect(),
        plugin_hook_count,
        classifier_sources,
    )
}

fn collect_command_hooks(
    hooks: &[HookConfig],
    workdir: &Path,
    path_env: Option<&OsStr>,
    dedup: &mut BTreeMap<HookKey, HookInventoryEntry>,
) -> bool {
    let mut has_command_permission_hook = false;
    for (idx, hook) in hooks.iter().enumerate() {
        let label = format!("hook #{} ({:?})", idx + 1, hook.event);
        let mut errors = Vec::new();
        let mut warnings = Vec::new();

        match hook.command.first() {
            None => errors.push(format!("{label}: command is empty")),
            Some(program) if program.trim().is_empty() => {
                errors.push(format!("{label}: executable name is empty"));
            }
            Some(program) => {
                if !executable_exists(program, workdir, path_env) {
                    let reason = if is_path_qualified(program) {
                        "not found or not executable"
                    } else {
                        "not found on PATH"
                    };
                    warnings.push(format!("{label}: executable `{program}` {reason}"));
                }
            }
        }

        for matcher in &hook.matchers {
            if let Err(err) = validate_glob(matcher) {
                errors.push(format!("{label}: invalid matcher glob `{matcher}`: {err}"));
            }
        }

        let status = if !errors.is_empty() {
            errors.extend(warnings);
            HookEntryStatus::Error(errors)
        } else if !warnings.is_empty() {
            HookEntryStatus::Warning(warnings)
        } else {
            HookEntryStatus::Active
        };

        if hook.event == HookEvent::PermissionRequest
            && !matches!(status, HookEntryStatus::Error(_))
        {
            has_command_permission_hook = true;
        }

        insert_hook_entry(
            dedup,
            HookSource::CommandHook,
            hook.event,
            normalize_matchers(&hook.matchers),
            hook.on_error,
            status,
        );
    }
    has_command_permission_hook
}

fn collect_plugin_hooks(
    plugin_probes: &[PluginProbeResult],
    dedup: &mut BTreeMap<HookKey, HookInventoryEntry>,
    classifier_sources: &mut Vec<String>,
) -> usize {
    let mut plugin_hook_count = 0usize;
    for probe in plugin_probes {
        if !matches!(probe.status, PluginProbeStatus::Ready) {
            continue;
        }
        let plugin_name = probe
            .manifest_name
            .as_deref()
            .unwrap_or(&probe.config_name)
            .to_owned();
        if probe.permission_classifier {
            classifier_sources.push(format!("plugin:{plugin_name}"));
        }

        for sub in &probe.hooks {
            plugin_hook_count += 1;
            let mut errors = Vec::new();
            for matcher in &sub.matchers {
                if let Err(err) = validate_glob(matcher) {
                    errors.push(format!(
                        "plugin:{plugin_name} ({:?}): invalid matcher glob `{matcher}`: {err}",
                        sub.event
                    ));
                }
            }
            let status = if errors.is_empty() {
                HookEntryStatus::Active
            } else {
                HookEntryStatus::Error(errors)
            };
            insert_hook_entry(
                dedup,
                HookSource::Plugin(plugin_name.clone()),
                sub.event,
                normalize_matchers(&sub.matchers),
                sub.on_error,
                status,
            );
        }
    }
    plugin_hook_count
}

fn insert_hook_entry(
    dedup: &mut BTreeMap<HookKey, HookInventoryEntry>,
    source: HookSource,
    event: HookEvent,
    matchers: Vec<String>,
    on_error: HookErrorPolicy,
    status: HookEntryStatus,
) {
    let key = (
        hook_event_rank(event),
        source.clone(),
        matchers.clone(),
        hook_error_policy_rank(on_error),
    );
    if let Some(existing) = dedup.get_mut(&key) {
        existing.duplicate_count += 1;
        merge_hook_status(&mut existing.status, status);
    } else {
        dedup.insert(
            key,
            HookInventoryEntry {
                source,
                event,
                matchers,
                on_error,
                status,
                duplicate_count: 1,
            },
        );
    }
}

fn merge_hook_status(target: &mut HookEntryStatus, incoming: HookEntryStatus) {
    match (target, incoming) {
        (_, HookEntryStatus::Active) => {}
        (target @ HookEntryStatus::Active, status) => *target = status,
        (
            HookEntryStatus::Warning(existing) | HookEntryStatus::Error(existing),
            HookEntryStatus::Warning(mut more),
        )
        | (HookEntryStatus::Error(existing), HookEntryStatus::Error(mut more)) => {
            existing.append(&mut more);
        }
        (target @ HookEntryStatus::Warning(_), HookEntryStatus::Error(mut errs)) => {
            if let HookEntryStatus::Warning(mut warns) =
                std::mem::replace(target, HookEntryStatus::Active)
            {
                errs.append(&mut warns);
            }
            *target = HookEntryStatus::Error(errs);
        }
    }
}

fn format_hook_entry(entry: &HookInventoryEntry) -> String {
    let matchers = entry.matchers.join(", ");
    let source = entry.source.display_label();
    let on_error = hook_error_policy_label(entry.on_error);
    let dup = if entry.duplicate_count > 1 {
        format!(" (x{})", entry.duplicate_count)
    } else {
        String::new()
    };
    format!(
        "{:?} [{matchers}] — {source} (on_error: {on_error}){dup}",
        entry.event
    )
}

fn normalize_matchers(raw: &[String]) -> Vec<String> {
    if raw.is_empty() || raw.iter().any(|matcher| matcher == "*") {
        return vec!["*".to_owned()];
    }
    let mut normalized: Vec<String> = raw.to_vec();
    normalized.sort();
    normalized.dedup();
    normalized
}

const fn hook_event_rank(event: HookEvent) -> u8 {
    match event {
        HookEvent::SessionStart => 0,
        HookEvent::UserPromptSubmit => 1,
        HookEvent::PreToolUse => 2,
        HookEvent::PermissionRequest => 3,
        HookEvent::PostToolUse => 4,
        HookEvent::PreCompact => 5,
        HookEvent::SubagentStop => 6,
        HookEvent::TurnEnd => 7,
        HookEvent::Stop => 8,
        HookEvent::PromptWait => 9,
        HookEvent::SessionEnd => 10,
    }
}

const fn hook_error_policy_rank(policy: HookErrorPolicy) -> u8 {
    match policy {
        HookErrorPolicy::Allow => 0,
        HookErrorPolicy::Block => 1,
    }
}

const fn hook_error_policy_label(policy: HookErrorPolicy) -> &'static str {
    match policy {
        HookErrorPolicy::Allow => "allow",
        HookErrorPolicy::Block => "block",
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
