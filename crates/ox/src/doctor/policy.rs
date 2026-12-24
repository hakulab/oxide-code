//! Structured hook and guard-rule policy inventory for `ox doctor`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use ox_core::client::ReasoningEffort;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, validate_glob};
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginConfig;
use serde::Deserialize;

use super::workspace::{PluginProbeResult, PluginProbeStatus};
use super::{CheckStatus, DiagnosticCheck};

const DEFAULT_FILE_EDIT_MODES: &[SessionMode] = &[SessionMode::Manual, SessionMode::Auto];
const DEFAULT_FILE_EDIT_ALLOW_PATHS: &[&str] = &["$WORKSPACE"];
const DEFAULT_FILE_EDIT_ASK_PATHS: &[&str] = &["**/.git/hooks/**", "**/.ox/**", "~/.ssh/**"];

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

/// Kind of guard rule in the guard policy inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GuardRuleKind {
    FileEdits,
    AutoClassifier,
    Prompt,
    Agent,
}

/// Configuration layer that contributed to a guard policy entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PolicySource {
    BuiltinDefault,
    ConfigFile(PathBuf),
    InlineConfig,
    OverlayFile(PathBuf),
}

impl PolicySource {
    fn display_label(&self, workdir: &Path) -> String {
        match self {
            Self::BuiltinDefault => "default".to_owned(),
            Self::ConfigFile(path) => format_relative_path(path, workdir),
            Self::InlineConfig => "inline".to_owned(),
            Self::OverlayFile(path) => format!("overlay:{}", format_relative_path(path, workdir)),
        }
    }
}

/// Effective runtime status of a guard policy entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PolicyEntryStatus {
    Active,
    Disabled,
    PluginUnavailable,
    SourceError,
}

impl PolicyEntryStatus {
    const fn tag(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::PluginUnavailable => "unavailable",
            Self::SourceError => "error",
        }
    }
}

/// Deduplicated guard rule entry reported by `ox doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GuardRuleInventoryEntry {
    pub(super) name: String,
    pub(super) kind: GuardRuleKind,
    pub(super) event: HookEvent,
    pub(super) matchers: Vec<String>,
    pub(super) session_modes: Vec<SessionMode>,
    pub(super) effective_decision: String,
    pub(super) sources: Vec<PolicySource>,
    pub(super) status: PolicyEntryStatus,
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
            "Auto permission classifier: unavailable (no PermissionRequest hook or classifier plugin active)"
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
        let has_perm_hook = probe
            .hooks
            .iter()
            .any(|sub| sub.event == HookEvent::PermissionRequest);
        if probe.permission_classifier || has_perm_hook {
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
    dedup: &mut BTreeMap<(u8, HookSource, Vec<String>, u8), HookInventoryEntry>,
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

pub(super) fn check_guard_policy(
    plugins: &[PluginConfig],
    plugin_probes: &[PluginProbeResult],
    workdir: &Path,
) -> DiagnosticCheck {
    let guard_plugins: Vec<&PluginConfig> = plugins
        .iter()
        .filter(|plugin| plugin.is_enabled() && is_guard_plugin(plugin))
        .collect();

    if guard_plugins.is_empty() {
        return DiagnosticCheck {
            name: "guard".to_owned(),
            status: CheckStatus::Pass,
            summary: "no guard plugin configured".to_owned(),
            details: Vec::new(),
        };
    }

    let mut entries = Vec::new();
    let mut plugin_errors = Vec::new();

    for plugin in guard_plugins {
        let probe_failure = plugin_probes
            .iter()
            .find(|probe| probe.config_name == plugin.name)
            .and_then(|probe| match &probe.status {
                PluginProbeStatus::Ready => None,
                PluginProbeStatus::Failed(reason) => Some(reason.as_str()),
            });

        if let Some(reason) = probe_failure {
            let plugin_name = &plugin.name;
            plugin_errors.push(format!("plugin `{plugin_name}` unavailable: {reason}"));
        }

        entries.extend(collect_guard_plugin_inventory(
            plugin,
            probe_failure.is_some(),
            workdir,
        ));
    }

    let active_count = entries
        .iter()
        .filter(|entry| entry.status == PolicyEntryStatus::Active)
        .count();
    let unavailable_count = entries
        .iter()
        .filter(|entry| entry.status == PolicyEntryStatus::PluginUnavailable)
        .count();
    let disabled_count = entries
        .iter()
        .filter(|entry| entry.status == PolicyEntryStatus::Disabled)
        .count();
    let error_count = entries
        .iter()
        .filter(|entry| entry.status == PolicyEntryStatus::SourceError)
        .count();

    let mut details = Vec::new();
    details.extend(plugin_errors.iter().cloned());
    for entry in &entries {
        details.push(format_guard_entry(entry, workdir));
    }

    let status = if error_count > 0 {
        CheckStatus::Fail
    } else if !plugin_errors.is_empty() {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    let summary = if error_count > 0 {
        if unavailable_count > 0 {
            format!(
                "{active_count} active, {unavailable_count} unavailable, {error_count} source error(s)"
            )
        } else {
            format!("{active_count} active guard rule(s), {error_count} source error(s)")
        }
    } else if !plugin_errors.is_empty() {
        format!("{unavailable_count} guard rule(s) unavailable (guard plugin failed)")
    } else if disabled_count > 0 {
        format!("{active_count} active guard rule(s), {disabled_count} disabled")
    } else {
        format!("{active_count} active guard rule(s)")
    };

    DiagnosticCheck {
        name: "guard".to_owned(),
        status,
        summary,
        details,
    }
}

pub(super) fn collect_guard_plugin_inventory(
    plugin: &PluginConfig,
    plugin_unavailable: bool,
    workdir: &Path,
) -> Vec<GuardRuleInventoryEntry> {
    let paths = extract_guard_config_paths(&plugin.command, workdir);
    let mut state = GuardCompositionState::builtin_default();
    let mut source_error_entries = Vec::new();

    for path in paths.configs {
        match read_guard_config_file(&path) {
            Ok(cfg) => state.apply_override(cfg, PolicySource::ConfigFile(path)),
            Err(err) => source_error_entries.push(GuardRuleInventoryEntry {
                name: format!("config `{}`", path.display()),
                kind: GuardRuleKind::Prompt,
                event: HookEvent::PermissionRequest,
                matchers: Vec::new(),
                session_modes: Vec::new(),
                effective_decision: err,
                sources: vec![PolicySource::ConfigFile(path)],
                status: PolicyEntryStatus::SourceError,
            }),
        }
    }

    if !plugin.config.is_null() && plugin.config != serde_json::json!({}) {
        match parse_guard_config_json(&plugin.config) {
            Ok(cfg) => state.apply_override(cfg, PolicySource::InlineConfig),
            Err(err) => source_error_entries.push(GuardRuleInventoryEntry {
                name: format!("inline config `{}`", plugin.name),
                kind: GuardRuleKind::Prompt,
                event: HookEvent::PermissionRequest,
                matchers: Vec::new(),
                session_modes: Vec::new(),
                effective_decision: err,
                sources: vec![PolicySource::InlineConfig],
                status: PolicyEntryStatus::SourceError,
            }),
        }
    }

    for path in paths.overlays {
        match read_guard_config_file(&path) {
            Ok(cfg) => state.apply_overlay(cfg, PolicySource::OverlayFile(path)),
            Err(err) => source_error_entries.push(GuardRuleInventoryEntry {
                name: format!("overlay `{}`", path.display()),
                kind: GuardRuleKind::Prompt,
                event: HookEvent::PermissionRequest,
                matchers: Vec::new(),
                session_modes: Vec::new(),
                effective_decision: err,
                sources: vec![PolicySource::OverlayFile(path)],
                status: PolicyEntryStatus::SourceError,
            }),
        }
    }

    let mut entries = source_error_entries;
    entries.extend(state.into_inventory_entries(plugin_unavailable));
    entries
}

fn format_guard_entry(entry: &GuardRuleInventoryEntry, workdir: &Path) -> String {
    let status_tag = entry.status.tag();
    let name = &entry.name;
    let decision = &entry.effective_decision;
    if entry.status == PolicyEntryStatus::SourceError {
        return format!("[{status_tag}] {name}: {decision}");
    }
    let matchers = entry.matchers.join(", ");
    let modes = if entry.session_modes.is_empty() {
        "all".to_owned()
    } else {
        entry
            .session_modes
            .iter()
            .map(|mode| session_mode_label(*mode))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let sources = entry
        .sources
        .iter()
        .map(|source| source.display_label(workdir))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[{status_tag}] {name} ({:?} [{matchers}], modes: {modes}) — {decision} [sources: {sources}]",
        entry.event
    )
}

// Mirrors ox-plugin-guard's configuration schema without a runtime crate dependency.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawGuardErrorPolicy {
    #[default]
    Allow,
    Block,
    Ask,
}

impl RawGuardErrorPolicy {
    const fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Block => "block",
            Self::Ask => "ask",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawGuardKind {
    #[default]
    Prompt,
    Agent,
}

impl RawGuardKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Agent => "agent",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFileEditsConfig {
    enabled: Option<bool>,
    session_modes: Option<Vec<SessionMode>>,
    allow_paths: Option<Vec<String>>,
    ask_paths: Option<Vec<String>>,
    deny_paths: Option<Vec<String>>,
    #[serde(default)]
    allow_paths_append: Vec<String>,
    #[serde(default)]
    ask_paths_append: Vec<String>,
    #[serde(default)]
    deny_paths_append: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAutoClassifierConfig {
    #[serde(default)]
    enabled: bool,
    profile: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    max_tokens: Option<u32>,
    timeout_ms: Option<u64>,
    on_error: Option<RawGuardErrorPolicy>,
    system: Option<String>,
    prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGuardRule {
    name: Option<String>,
    event: HookEvent,
    #[serde(default)]
    kind: RawGuardKind,
    #[serde(default)]
    matchers: Vec<String>,
    #[serde(default)]
    session_modes: Vec<SessionMode>,
    #[serde(default)]
    mutating_only: bool,
    #[serde(default)]
    on_error: RawGuardErrorPolicy,
    prompt: String,
    system: Option<String>,
    profile: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    max_tokens: Option<u32>,
    allowed_tools: Option<Vec<String>>,
    max_turns: Option<usize>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawGuardConfig {
    #[serde(default)]
    rules: Vec<RawGuardRule>,
    file_edits: Option<RawFileEditsConfig>,
    auto_classifier: Option<RawAutoClassifierConfig>,
}

#[cfg(test)]
pub(super) fn parse_guard_toml_str(input: &str) -> Result<RawGuardConfig, toml::de::Error> {
    toml::from_str(input)
}

fn read_guard_config_file(path: &Path) -> Result<RawGuardConfig, String> {
    let raw = std::fs::read_to_string(path).map_err(|err| format!("failed to read: {err}"))?;
    toml::from_str::<RawGuardConfig>(&raw).map_err(|err| format!("invalid TOML: {err}"))
}

fn parse_guard_config_json(value: &serde_json::Value) -> Result<RawGuardConfig, String> {
    serde_json::from_value::<RawGuardConfig>(value.clone())
        .map_err(|err| format!("invalid guard config JSON: {err}"))
}

struct ComposedFileEdits {
    enabled: bool,
    session_modes: Vec<SessionMode>,
    allow_paths: Vec<String>,
    ask_paths: Vec<String>,
    deny_paths: Vec<String>,
    configured_explicitly: bool,
    sources: Vec<PolicySource>,
}

impl ComposedFileEdits {
    fn builtin_default() -> Self {
        Self {
            enabled: false,
            session_modes: DEFAULT_FILE_EDIT_MODES.to_vec(),
            allow_paths: DEFAULT_FILE_EDIT_ALLOW_PATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            ask_paths: DEFAULT_FILE_EDIT_ASK_PATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            deny_paths: Vec::new(),
            configured_explicitly: false,
            sources: vec![PolicySource::BuiltinDefault],
        }
    }

    fn merge_override(&mut self, cfg: RawFileEditsConfig, source: PolicySource) {
        self.configured_explicitly = true;
        push_unique(&mut self.sources, source);
        if let Some(enabled) = cfg.enabled {
            self.enabled = enabled;
        }
        if let Some(modes) = cfg.session_modes {
            self.session_modes = modes;
        }
        if let Some(paths) = cfg.allow_paths {
            self.allow_paths = paths;
        }
        extend_unique_strings(&mut self.allow_paths, cfg.allow_paths_append);
        if let Some(paths) = cfg.ask_paths {
            self.ask_paths = paths;
        }
        extend_unique_strings(&mut self.ask_paths, cfg.ask_paths_append);
        if let Some(paths) = cfg.deny_paths {
            self.deny_paths = paths;
        }
        extend_unique_strings(&mut self.deny_paths, cfg.deny_paths_append);
    }

    fn merge_overlay(&mut self, cfg: RawFileEditsConfig, source: PolicySource) {
        self.configured_explicitly = true;
        push_unique(&mut self.sources, source);
        if let Some(enabled) = cfg.enabled {
            self.enabled = self.enabled || enabled;
        }
        if let Some(overlay_modes) = cfg.session_modes {
            if self.session_modes.is_empty() || overlay_modes.is_empty() {
                self.session_modes.clear();
            } else {
                for mode in overlay_modes {
                    if !self.session_modes.contains(&mode) {
                        self.session_modes.push(mode);
                    }
                }
            }
        }
        if let Some(paths) = cfg.allow_paths {
            self.allow_paths = paths;
        }
        extend_unique_strings(&mut self.allow_paths, cfg.allow_paths_append);
        if let Some(paths) = cfg.ask_paths {
            extend_unique_strings(&mut self.ask_paths, paths);
        }
        extend_unique_strings(&mut self.ask_paths, cfg.ask_paths_append);
        if let Some(paths) = cfg.deny_paths {
            extend_unique_strings(&mut self.deny_paths, paths);
        }
        extend_unique_strings(&mut self.deny_paths, cfg.deny_paths_append);
    }
}

struct ComposedAutoClassifier {
    enabled: bool,
    on_error: RawGuardErrorPolicy,
    sources: Vec<PolicySource>,
}

struct GuardCompositionState {
    file_edits: ComposedFileEdits,
    auto_classifier: Option<ComposedAutoClassifier>,
    rules: Vec<(RawGuardRule, PolicySource)>,
}

impl GuardCompositionState {
    fn builtin_default() -> Self {
        Self {
            file_edits: ComposedFileEdits::builtin_default(),
            auto_classifier: None,
            rules: Vec::new(),
        }
    }

    fn apply_override(&mut self, cfg: RawGuardConfig, source: PolicySource) {
        for rule in cfg.rules {
            self.rules.push((rule, source.clone()));
        }
        if let Some(file_edits) = cfg.file_edits {
            self.file_edits.merge_override(file_edits, source.clone());
        }
        if let Some(auto) = cfg.auto_classifier {
            let mut sources = self
                .auto_classifier
                .as_ref()
                .map(|existing| existing.sources.clone())
                .unwrap_or_default();
            push_unique(&mut sources, source);
            self.auto_classifier = Some(ComposedAutoClassifier {
                enabled: auto.enabled,
                on_error: auto.on_error.unwrap_or(RawGuardErrorPolicy::Ask),
                sources,
            });
        }
    }

    fn apply_overlay(&mut self, cfg: RawGuardConfig, source: PolicySource) {
        for rule in cfg.rules {
            self.rules.push((rule, source.clone()));
        }
        if let Some(file_edits) = cfg.file_edits {
            self.file_edits.merge_overlay(file_edits, source.clone());
        }
        if let Some(auto) = cfg.auto_classifier {
            match &mut self.auto_classifier {
                Some(existing) if existing.enabled => {
                    push_unique(&mut existing.sources, source);
                }
                Some(existing) => {
                    existing.enabled = auto.enabled;
                    existing.on_error = auto.on_error.unwrap_or(RawGuardErrorPolicy::Ask);
                    push_unique(&mut existing.sources, source);
                }
                None => {
                    self.auto_classifier = Some(ComposedAutoClassifier {
                        enabled: auto.enabled,
                        on_error: auto.on_error.unwrap_or(RawGuardErrorPolicy::Ask),
                        sources: vec![source],
                    });
                }
            }
        }
    }

    fn into_inventory_entries(self, plugin_unavailable: bool) -> Vec<GuardRuleInventoryEntry> {
        let mut entries = Vec::new();

        if self.file_edits.enabled || self.file_edits.configured_explicitly {
            let status = if !self.file_edits.enabled {
                PolicyEntryStatus::Disabled
            } else if plugin_unavailable {
                PolicyEntryStatus::PluginUnavailable
            } else {
                PolicyEntryStatus::Active
            };
            let effective_decision = if self.file_edits.enabled {
                format!(
                    "allow {}, ask {}, deny {}",
                    self.file_edits.allow_paths.len(),
                    self.file_edits.ask_paths.len(),
                    self.file_edits.deny_paths.len()
                )
            } else {
                "disabled".to_owned()
            };
            entries.push(GuardRuleInventoryEntry {
                name: "file-edits".to_owned(),
                kind: GuardRuleKind::FileEdits,
                event: HookEvent::PermissionRequest,
                matchers: vec!["edit".to_owned(), "write".to_owned()],
                session_modes: normalize_session_modes(&self.file_edits.session_modes),
                effective_decision,
                sources: self.file_edits.sources,
                status,
            });
        }

        entries.extend(dedup_explicit_guard_rules(self.rules, plugin_unavailable));

        if let Some(auto) = self.auto_classifier {
            let status = if !auto.enabled {
                PolicyEntryStatus::Disabled
            } else if plugin_unavailable {
                PolicyEntryStatus::PluginUnavailable
            } else {
                PolicyEntryStatus::Active
            };
            let effective_decision = if auto.enabled {
                format!("llm-classifier (on_error: {})", auto.on_error.label())
            } else {
                "disabled".to_owned()
            };
            entries.push(GuardRuleInventoryEntry {
                name: "auto-classifier".to_owned(),
                kind: GuardRuleKind::AutoClassifier,
                event: HookEvent::PermissionRequest,
                matchers: vec!["*".to_owned()],
                session_modes: vec![SessionMode::Auto],
                effective_decision,
                sources: auto.sources,
                status,
            });
        }

        entries
    }
}

type ExplicitRuleKey = (
    String,
    GuardRuleKind,
    u8,
    Vec<String>,
    Vec<u8>,
    RawGuardErrorPolicy,
);

fn dedup_explicit_guard_rules(
    rules: Vec<(RawGuardRule, PolicySource)>,
    plugin_unavailable: bool,
) -> Vec<GuardRuleInventoryEntry> {
    let mut dedup_rules: Vec<(ExplicitRuleKey, GuardRuleInventoryEntry)> = Vec::new();
    for (idx, (rule, source)) in rules.into_iter().enumerate() {
        let name = rule
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("#{}", idx + 1), str::to_owned);
        let kind = match rule.kind {
            RawGuardKind::Prompt => GuardRuleKind::Prompt,
            RawGuardKind::Agent => GuardRuleKind::Agent,
        };
        let matchers = normalize_matchers(&rule.matchers);
        let session_modes = normalize_session_modes(&rule.session_modes);
        let key: ExplicitRuleKey = (
            name.clone(),
            kind,
            hook_event_rank(rule.event),
            matchers.clone(),
            session_modes
                .iter()
                .map(|m| session_mode_rank(*m))
                .collect(),
            rule.on_error,
        );
        if let Some((_, existing)) = dedup_rules.iter_mut().find(|(k, _)| k == &key) {
            push_unique(&mut existing.sources, source);
        } else {
            let status = if plugin_unavailable {
                PolicyEntryStatus::PluginUnavailable
            } else {
                PolicyEntryStatus::Active
            };
            let effective_decision = format!(
                "llm-{} (on_error: {})",
                rule.kind.label(),
                rule.on_error.label()
            );
            dedup_rules.push((
                key,
                GuardRuleInventoryEntry {
                    name,
                    kind,
                    event: rule.event,
                    matchers,
                    session_modes,
                    effective_decision,
                    sources: vec![source],
                    status,
                },
            ));
        }
    }
    dedup_rules.into_iter().map(|(_, entry)| entry).collect()
}

fn is_guard_plugin(plugin: &PluginConfig) -> bool {
    if plugin.name == "guard" || plugin.name == "ox-plugin-guard" {
        return true;
    }
    plugin
        .command
        .first()
        .and_then(|bin| Path::new(bin).file_name())
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == "ox-plugin-guard")
}

#[derive(Default)]
struct GuardConfigPaths {
    configs: Vec<PathBuf>,
    overlays: Vec<PathBuf>,
}

fn extract_guard_config_paths(command: &[String], workdir: &Path) -> GuardConfigPaths {
    let Some(args) = command.get(1..) else {
        return GuardConfigPaths::default();
    };
    let mut result = GuardConfigPaths::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (is_overlay, raw) = if arg == "--config" || arg == "-c" {
            (false, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c="))
        {
            (false, Some(val))
        } else if arg == "--overlay" || arg == "-o" {
            (true, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--overlay=")
            .or_else(|| arg.strip_prefix("-o="))
        {
            (true, Some(val))
        } else {
            (false, None)
        };
        if let Some(raw_path) = raw {
            let path = PathBuf::from(raw_path);
            let resolved = if path.is_relative() {
                workdir.join(path)
            } else {
                path
            };
            if is_overlay {
                result.overlays.push(resolved);
            } else {
                result.configs.push(resolved);
            }
        }
    }
    result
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

fn normalize_session_modes(raw: &[SessionMode]) -> Vec<SessionMode> {
    let mut modes = raw.to_vec();
    modes.sort_by_key(|mode| session_mode_rank(*mode));
    modes.dedup();
    modes
}

fn push_unique<T: PartialEq>(target: &mut Vec<T>, value: T) {
    if !target.contains(&value) {
        target.push(value);
    }
}

fn extend_unique_strings(target: &mut Vec<String>, items: Vec<String>) {
    for item in items {
        push_unique(target, item);
    }
}

fn format_relative_path(path: &Path, workdir: &Path) -> String {
    path.strip_prefix(workdir)
        .unwrap_or(path)
        .display()
        .to_string()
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

const fn session_mode_rank(mode: SessionMode) -> u8 {
    match mode {
        SessionMode::Auto => 0,
        SessionMode::Plan => 1,
        SessionMode::Manual => 2,
        SessionMode::Yolo => 3,
    }
}

const fn session_mode_label(mode: SessionMode) -> &'static str {
    match mode {
        SessionMode::Auto => "auto",
        SessionMode::Plan => "plan",
        SessionMode::Manual => "manual",
        SessionMode::Yolo => "yolo",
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
