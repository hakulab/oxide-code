//! Declarative TOML guard rule configuration, validation, matching, and subscription aggregation.

use std::fs;
use std::path::{Component, Path};
use std::sync::LazyLock;

use anyhow::{Context as _, Result, bail};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use ox_protocol::plugin::{
    HookErrorPolicy, HookEvent, PermissionHookStage, PluginDiagnostic, PluginDiagnosticStatus,
    PluginHookSubscription, ReasoningEffort, SessionMode,
};
use serde::{Deserialize, Serialize};

use crate::commands::CompiledCommands;
use crate::file_edits::{CompiledFileEdits, is_glob_pattern};
use crate::mcp::{CompiledMcp, normalize_mcp_pattern};
use crate::render::{
    DEFAULT_AUTO_CLASSIFIER_ALLOW, DEFAULT_AUTO_CLASSIFIER_PROMPT,
    DEFAULT_AUTO_CLASSIFIER_SOFT_DENY, compose_auto_classifier_system,
};

/// Default turn cap for [`GuardKind::Agent`] rules when `max_turns` is omitted.
pub const DEFAULT_AGENT_MAX_TURNS: usize = 10;

/// Default maximum output token budget for the `[auto_classifier]` preset.
pub const DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS: u32 = 4_096;

/// Default timeout in milliseconds for the `[auto_classifier]` preset.
pub const DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS: u64 = 30_000;

/// Canonical rule name assigned to the expanded `[auto_classifier]` preset rule.
pub(crate) const AUTO_CLASSIFIER_RULE_NAME: &str = "auto-classifier";

const DEFAULT_GUARD_TOML: &str = include_str!("../default.toml");

static BUILTIN_DEFAULT_CONFIG: LazyLock<GuardConfig> = LazyLock::new(|| {
    GuardConfig::from_toml_str(DEFAULT_GUARD_TOML)
        .expect("bundled default.toml guard configuration must be valid")
});

/// Failure handling policy for a guard rule.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardErrorPolicy {
    /// Fail open and continue evaluating remaining rules (default).
    #[default]
    Allow,
    /// Fail closed and block the operation.
    Block,
    /// Degrade to `PermissionDecision::Ask` (valid only on [`HookEvent::PermissionRequest`]).
    Ask,
}

impl GuardErrorPolicy {
    /// Converts this guard error policy into the wire [`HookErrorPolicy`] for subscriptions.
    #[must_use]
    pub const fn to_hook_error_policy(self) -> HookErrorPolicy {
        match self {
            Self::Block => HookErrorPolicy::Block,
            Self::Allow | Self::Ask => HookErrorPolicy::Allow,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Block => "block",
            Self::Ask => "ask",
        }
    }
}

/// Deterministic workspace file-edit (`edit` / `write`) permission configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEditsConfig {
    /// Whether deterministic `[file_edits]` evaluation is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Session modes covered by `[file_edits]`. Defaults to `default.toml` (`["manual", "auto"]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_modes: Option<Vec<SessionMode>>,
    /// Path roots or globs that auto-approve `edit` / `write`. Defaults to `["$WORKSPACE"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_paths: Option<Vec<String>>,
    /// Protected path roots or globs that always require explicit confirmation (`ask`). Defaults to
    /// `["**/.git/hooks/**", "**/.git/config", "**/.ox/**", "~/.ssh/**"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_paths: Option<Vec<String>>,
    /// Hard-denied path roots or globs that reject `edit` / `write` (`deny`). Defaults to `[]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_paths: Option<Vec<String>>,
    /// Additional allowed path roots or globs appended to `allow_paths`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_paths_append: Vec<String>,
    /// Additional ask-protected path roots or globs appended to `ask_paths`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask_paths_append: Vec<String>,
    /// Additional hard-denied path roots or globs appended to `deny_paths`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_paths_append: Vec<String>,
    /// Workspace-confined allow patterns appended by Layer 2 project overlays.
    #[serde(skip)]
    pub overlay_allow_paths: Vec<String>,
}

impl FileEditsConfig {
    /// Returns the built-in Layer 0 `[file_edits]` defaults parsed from `default.toml`.
    #[must_use]
    pub fn builtin_default() -> Self {
        builtin_file_edits().clone()
    }

    /// Returns `true` when `[file_edits]` is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Returns the effective `session_modes`, defaulting to `default.toml`.
    #[must_use]
    pub fn effective_session_modes(&self) -> Vec<SessionMode> {
        self.session_modes
            .as_deref()
            .or(builtin_file_edits().session_modes.as_deref())
            .unwrap_or(&[])
            .to_vec()
    }

    /// Returns the effective `allow_paths` with global and overlay appends composed.
    #[must_use]
    pub fn effective_allow_paths(&self) -> Vec<String> {
        let mut paths = self.effective_global_allow_paths();
        extend_unique(&mut paths, self.overlay_allow_paths.iter().cloned());
        paths
    }

    /// Returns the effective Layer 0 / 1 global `allow_paths` with `allow_paths_append` composed.
    #[must_use]
    pub(crate) fn effective_global_allow_paths(&self) -> Vec<String> {
        compose_effective_list(
            self.allow_paths.as_deref(),
            builtin_file_edits().allow_paths.as_deref(),
            &self.allow_paths_append,
        )
    }

    /// Returns the effective `ask_paths` with `ask_paths_append` composed.
    #[must_use]
    pub fn effective_ask_paths(&self) -> Vec<String> {
        compose_effective_list(
            self.ask_paths.as_deref(),
            builtin_file_edits().ask_paths.as_deref(),
            &self.ask_paths_append,
        )
    }

    /// Returns the effective `deny_paths` with `deny_paths_append` composed.
    #[must_use]
    pub fn effective_deny_paths(&self) -> Vec<String> {
        compose_effective_list(
            self.deny_paths.as_deref(),
            builtin_file_edits().deny_paths.as_deref(),
            &self.deny_paths_append,
        )
    }

    /// Validates configured path patterns.
    pub fn validate(&self) -> Result<()> {
        if let Some(paths) = &self.allow_paths {
            validate_file_edit_patterns("allow_paths", paths)?;
        }
        if let Some(paths) = &self.ask_paths {
            validate_file_edit_patterns("ask_paths", paths)?;
        }
        if let Some(paths) = &self.deny_paths {
            validate_file_edit_patterns("deny_paths", paths)?;
        }
        validate_file_edit_patterns("allow_paths_append", &self.allow_paths_append)?;
        validate_file_edit_patterns("allow_paths_append", &self.overlay_allow_paths)?;
        validate_file_edit_patterns("ask_paths_append", &self.ask_paths_append)?;
        validate_file_edit_patterns("deny_paths_append", &self.deny_paths_append)?;
        Ok(())
    }

    /// Layers a global (Layer 1) override onto this built-in (Layer 0) base.
    ///
    /// Explicit `allow_paths`, `ask_paths`, and `deny_paths` replace the base lists, while
    /// `*_append` fields extend them.
    pub fn merge_override(&mut self, overlay: Self) {
        if let Some(enabled) = overlay.enabled {
            self.enabled = Some(enabled);
        }
        if let Some(modes) = overlay.session_modes {
            self.session_modes = Some(modes);
        }
        merge_replaceable_list(
            &mut self.allow_paths,
            &mut self.allow_paths_append,
            overlay.allow_paths,
            overlay.allow_paths_append,
        );
        merge_replaceable_list(
            &mut self.ask_paths,
            &mut self.ask_paths_append,
            overlay.ask_paths,
            overlay.ask_paths_append,
        );
        merge_replaceable_list(
            &mut self.deny_paths,
            &mut self.deny_paths_append,
            overlay.deny_paths,
            overlay.deny_paths_append,
        );
    }

    /// Layers a project (Layer 2) overlay onto this base without altering `enabled` or
    /// `session_modes`, and without weakening `ask_paths` or `deny_paths`.
    ///
    /// Ignores `overlay.enabled`, `overlay.session_modes`, and `overlay.allow_paths` so global
    /// opt-out and allow roots remain authoritative, and records only workspace-scoped entries
    /// from `overlay.allow_paths_append` in `overlay_allow_paths`.
    pub fn merge_overlay(&mut self, overlay: Self) {
        // Project overlays ignore `enabled`, `session_modes`, and `allow_paths` so global opt-out,
        // mode scope, and allow roots remain authoritative.
        _ = (overlay.enabled, overlay.session_modes, overlay.allow_paths);
        extend_unique(
            &mut self.overlay_allow_paths,
            overlay
                .allow_paths_append
                .into_iter()
                .chain(overlay.overlay_allow_paths)
                .filter(|pattern| is_workspace_scoped_overlay_allow_path(pattern)),
        );
        merge_non_weakening_list(
            self.effective_ask_paths(),
            &mut self.ask_paths,
            &mut self.ask_paths_append,
            overlay.ask_paths,
            overlay.ask_paths_append,
        );
        merge_non_weakening_list(
            self.effective_deny_paths(),
            &mut self.deny_paths,
            &mut self.deny_paths_append,
            overlay.deny_paths,
            overlay.deny_paths_append,
        );
    }
}

const DEFAULT_POLICY_SESSION_MODES: &[SessionMode] = &[SessionMode::Manual, SessionMode::Auto];

/// Deterministic shell command (`bash`) permission configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandsConfig {
    /// Whether deterministic `[commands]` evaluation is enabled. Defaults to `true` when
    /// `[commands]` is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Session modes covered by `[commands]`. Defaults to `["manual", "auto"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_modes: Option<Vec<SessionMode>>,
    /// Command prefix or glob patterns that auto-approve `bash` (`allow`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Command prefix or glob patterns that always require explicit confirmation (`ask`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Vec<String>>,
    /// Command prefix or glob patterns that hard-reject `bash` (`deny`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
    /// Additional allowed command patterns appended to `allow`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_append: Vec<String>,
    /// Additional ask-protected command patterns appended to `ask`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask_append: Vec<String>,
    /// Additional hard-denied command patterns appended to `deny`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_append: Vec<String>,
}

impl CommandsConfig {
    /// Returns `true` when `[commands]` is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Returns `true` when `[commands]` has at least one `allow`, `ask`, or `deny` pattern.
    #[must_use]
    pub fn has_patterns(&self) -> bool {
        !self.effective_allow().is_empty()
            || !self.effective_ask().is_empty()
            || !self.effective_deny().is_empty()
    }

    /// Returns `true` when `[commands]` is enabled and has at least one configured pattern.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.is_enabled() && self.has_patterns()
    }

    /// Returns the effective `session_modes`, defaulting to `["manual", "auto"]`.
    #[must_use]
    pub fn effective_session_modes(&self) -> Vec<SessionMode> {
        self.session_modes
            .as_deref()
            .unwrap_or(DEFAULT_POLICY_SESSION_MODES)
            .to_vec()
    }

    /// Returns the effective `allow` patterns with `allow_append` composed.
    #[must_use]
    pub fn effective_allow(&self) -> Vec<String> {
        compose_effective_list(self.allow.as_deref(), None, &self.allow_append)
    }

    /// Returns the effective `ask` patterns with `ask_append` composed.
    #[must_use]
    pub fn effective_ask(&self) -> Vec<String> {
        compose_effective_list(self.ask.as_deref(), None, &self.ask_append)
    }

    /// Returns the effective `deny` patterns with `deny_append` composed.
    #[must_use]
    pub fn effective_deny(&self) -> Vec<String> {
        compose_effective_list(self.deny.as_deref(), None, &self.deny_append)
    }

    /// Validates configured command patterns.
    pub fn validate(&self) -> Result<()> {
        if let Some(patterns) = &self.allow {
            validate_command_patterns("allow", patterns)?;
        }
        if let Some(patterns) = &self.ask {
            validate_command_patterns("ask", patterns)?;
        }
        if let Some(patterns) = &self.deny {
            validate_command_patterns("deny", patterns)?;
        }
        validate_command_patterns("allow_append", &self.allow_append)?;
        validate_command_patterns("ask_append", &self.ask_append)?;
        validate_command_patterns("deny_append", &self.deny_append)?;
        Ok(())
    }

    /// Layers a global (Layer 1) override onto this base.
    pub fn merge_override(&mut self, overlay: Self) {
        if let Some(enabled) = overlay.enabled {
            self.enabled = Some(enabled);
        }
        if let Some(modes) = overlay.session_modes {
            self.session_modes = Some(modes);
        }
        merge_replaceable_list(
            &mut self.allow,
            &mut self.allow_append,
            overlay.allow,
            overlay.allow_append,
        );
        merge_replaceable_list(
            &mut self.ask,
            &mut self.ask_append,
            overlay.ask,
            overlay.ask_append,
        );
        merge_replaceable_list(
            &mut self.deny,
            &mut self.deny_append,
            overlay.deny,
            overlay.deny_append,
        );
    }

    /// Layers a project (Layer 2) overlay onto this base without altering `enabled`,
    /// `session_modes`, or `allow`, and without weakening `ask` or `deny`.
    pub fn merge_overlay(&mut self, overlay: Self) {
        // Project overlays ignore `enabled`, `session_modes`, `allow`, and `allow_append` so
        // global command allowlists and opt-out remain authoritative.
        _ = (
            overlay.enabled,
            overlay.session_modes,
            overlay.allow,
            overlay.allow_append,
        );
        merge_non_weakening_list(
            self.effective_ask(),
            &mut self.ask,
            &mut self.ask_append,
            overlay.ask,
            overlay.ask_append,
        );
        merge_non_weakening_list(
            self.effective_deny(),
            &mut self.deny,
            &mut self.deny_append,
            overlay.deny,
            overlay.deny_append,
        );
    }
}

/// Deterministic MCP tool (`<server>__<tool>`) permission configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Whether deterministic `[mcp]` evaluation is enabled. Defaults to `true` when `[mcp]` is
    /// configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Session modes covered by `[mcp]`. Defaults to `["manual", "auto"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_modes: Option<Vec<SessionMode>>,
    /// MCP tool name globs that auto-approve (`allow`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// MCP tool name globs that always require explicit confirmation (`ask`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Vec<String>>,
    /// MCP tool name globs that hard-reject (`deny`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
    /// Additional allowed MCP tool globs appended to `allow`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_append: Vec<String>,
    /// Additional ask-protected MCP tool globs appended to `ask`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ask_append: Vec<String>,
    /// Additional hard-denied MCP tool globs appended to `deny`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_append: Vec<String>,
}

impl McpConfig {
    /// Returns `true` when `[mcp]` is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Returns `true` when `[mcp]` has at least one `allow`, `ask`, or `deny` pattern.
    #[must_use]
    pub fn has_patterns(&self) -> bool {
        !self.effective_allow().is_empty()
            || !self.effective_ask().is_empty()
            || !self.effective_deny().is_empty()
    }

    /// Returns `true` when `[mcp]` is enabled and has at least one configured pattern.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.is_enabled() && self.has_patterns()
    }

    /// Returns the effective `session_modes`, defaulting to `["manual", "auto"]`.
    #[must_use]
    pub fn effective_session_modes(&self) -> Vec<SessionMode> {
        self.session_modes
            .as_deref()
            .unwrap_or(DEFAULT_POLICY_SESSION_MODES)
            .to_vec()
    }

    /// Returns the effective `allow` patterns with `allow_append` composed.
    #[must_use]
    pub fn effective_allow(&self) -> Vec<String> {
        compose_effective_list(self.allow.as_deref(), None, &self.allow_append)
    }

    /// Returns the effective `ask` patterns with `ask_append` composed.
    #[must_use]
    pub fn effective_ask(&self) -> Vec<String> {
        compose_effective_list(self.ask.as_deref(), None, &self.ask_append)
    }

    /// Returns the effective `deny` patterns with `deny_append` composed.
    #[must_use]
    pub fn effective_deny(&self) -> Vec<String> {
        compose_effective_list(self.deny.as_deref(), None, &self.deny_append)
    }

    /// Validates configured MCP tool patterns.
    pub fn validate(&self) -> Result<()> {
        if let Some(patterns) = &self.allow {
            validate_mcp_patterns("allow", patterns)?;
        }
        if let Some(patterns) = &self.ask {
            validate_mcp_patterns("ask", patterns)?;
        }
        if let Some(patterns) = &self.deny {
            validate_mcp_patterns("deny", patterns)?;
        }
        validate_mcp_patterns("allow_append", &self.allow_append)?;
        validate_mcp_patterns("ask_append", &self.ask_append)?;
        validate_mcp_patterns("deny_append", &self.deny_append)?;
        Ok(())
    }

    /// Layers a global (Layer 1) override onto this base.
    pub fn merge_override(&mut self, overlay: Self) {
        if let Some(enabled) = overlay.enabled {
            self.enabled = Some(enabled);
        }
        if let Some(modes) = overlay.session_modes {
            self.session_modes = Some(modes);
        }
        merge_replaceable_list(
            &mut self.allow,
            &mut self.allow_append,
            overlay.allow,
            overlay.allow_append,
        );
        merge_replaceable_list(
            &mut self.ask,
            &mut self.ask_append,
            overlay.ask,
            overlay.ask_append,
        );
        merge_replaceable_list(
            &mut self.deny,
            &mut self.deny_append,
            overlay.deny,
            overlay.deny_append,
        );
    }

    /// Layers a project (Layer 2) overlay onto this base without altering `enabled`,
    /// `session_modes`, or `allow`, and without weakening `ask` or `deny`.
    pub fn merge_overlay(&mut self, overlay: Self) {
        // Project overlays ignore `enabled`, `session_modes`, `allow`, and `allow_append` so
        // global MCP allowlists and opt-out remain authoritative.
        _ = (
            overlay.enabled,
            overlay.session_modes,
            overlay.allow,
            overlay.allow_append,
        );
        merge_non_weakening_list(
            self.effective_ask(),
            &mut self.ask,
            &mut self.ask_append,
            overlay.ask,
            overlay.ask_append,
        );
        merge_non_weakening_list(
            self.effective_deny(),
            &mut self.deny,
            &mut self.deny_append,
            overlay.deny,
            overlay.deny_append,
        );
    }
}

fn validate_command_patterns(field: &str, patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            bail!("[commands] `{field}` entries must not be empty");
        }
        if is_glob_pattern(trimmed) {
            GlobBuilder::new(trimmed)
                .literal_separator(false)
                .backslash_escape(true)
                .build()
                .with_context(|| {
                    format!("[commands] `{field}` has invalid glob pattern `{pattern}`")
                })?;
        }
    }
    Ok(())
}

fn validate_mcp_patterns(field: &str, patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            bail!("[mcp] `{field}` entries must not be empty");
        }
        let normalized = normalize_mcp_pattern(trimmed);
        GlobBuilder::new(&normalized)
            .literal_separator(false)
            .backslash_escape(true)
            .build()
            .with_context(|| format!("[mcp] `{field}` has invalid glob pattern `{pattern}`"))?;
    }
    Ok(())
}

fn builtin_file_edits() -> &'static FileEditsConfig {
    BUILTIN_DEFAULT_CONFIG
        .file_edits
        .as_ref()
        .expect("bundled default.toml must define [file_edits]")
}

fn compose_effective_list(
    configured: Option<&[String]>,
    fallback: Option<&[String]>,
    append: &[String],
) -> Vec<String> {
    let mut items = configured.or(fallback).unwrap_or(&[]).to_vec();
    extend_unique(&mut items, append.iter().cloned());
    items
}

fn merge_replaceable_list(
    base_items: &mut Option<Vec<String>>,
    base_append: &mut Vec<String>,
    overlay_items: Option<Vec<String>>,
    overlay_append: Vec<String>,
) {
    if let Some(items) = overlay_items {
        *base_items = Some(items);
        *base_append = overlay_append;
    } else {
        extend_unique(base_append, overlay_append);
    }
}

fn merge_non_weakening_list(
    base_effective: Vec<String>,
    base_items: &mut Option<Vec<String>>,
    base_append: &mut Vec<String>,
    overlay_items: Option<Vec<String>>,
    overlay_append: Vec<String>,
) {
    let mut merged = base_effective;
    if let Some(items) = overlay_items {
        extend_unique(&mut merged, items);
    }
    extend_unique(&mut merged, overlay_append);
    *base_items = Some(merged);
    base_append.clear();
}

fn extend_unique<I>(target: &mut Vec<String>, items: I)
where
    I: IntoIterator<Item = String>,
{
    for item in items {
        if !target.iter().any(|existing| existing == &item) {
            target.push(item);
        }
    }
}

fn is_workspace_scoped_overlay_allow_path(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.starts_with('*')
    {
        return false;
    }
    let rel = if trimmed == "$WORKSPACE" {
        return true;
    } else if let Some(rest) = trimmed.strip_prefix("$WORKSPACE/") {
        rest.trim_start_matches('/')
    } else {
        trimmed
    };
    !Path::new(rel).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

fn validate_file_edit_patterns(field: &str, patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            bail!("[file_edits] `{field}` entries must not be empty");
        }
        if trimmed != "*" && is_glob_pattern(trimmed) {
            let normalized = trimmed
                .strip_prefix("$WORKSPACE/")
                .or_else(|| trimmed.strip_prefix("~/"))
                .map_or_else(|| trimmed.to_owned(), |rest| format!("/workspace/{rest}"));
            GlobBuilder::new(&normalized)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .with_context(|| {
                    format!("[file_edits] `{field}` has invalid glob pattern `{pattern}`")
                })?;
        }
    }
    Ok(())
}

/// `[auto_classifier]` preset configuration that expands into a curated
/// [`HookEvent::PermissionRequest`] rule for [`SessionMode::Auto`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoClassifierConfig {
    /// Whether the built-in Auto-mode permission classifier preset is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Optional named model profile resolved from host `[profiles]` (mutually exclusive with
    /// `model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override (mutually exclusive with `profile`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort override. Defaults to [`ReasoningEffort::Low`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit. Defaults to [`DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional timeout in milliseconds. Defaults to [`DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Failure handling policy. Defaults to [`GuardErrorPolicy::Ask`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_error: Option<GuardErrorPolicy>,
    /// Optional system prompt override supporting `{{field}}` placeholders (mutually exclusive
    /// with `environment`, `allow`, and `soft_deny`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Optional user prompt template override supporting `{{field}}` placeholders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Declarative environment context bullets injected into the composed classifier system prompt
    /// (mutually exclusive with `system`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<Vec<String>>,
    /// Declarative allow-rule bullets for the composed classifier system prompt (`"$defaults"`
    /// expands in place to the built-in allow defaults, mutually exclusive with `system`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Declarative `## Deny` policy bullets for the composed classifier system prompt, returning
    /// `"deny"` with a concise reason to the agent (`"$defaults"` expands in place to the built-in
    /// defaults, mutually exclusive with `system`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub soft_deny: Option<Vec<String>>,
}

impl AutoClassifierConfig {
    /// Returns `true` when `[auto_classifier]` is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Layers a global (Layer 1) override onto this base configuration.
    ///
    /// Omitted fields preserve the base value, so partial overrides (such as setting only `model`
    /// or `allow`) retain Layer 0 `enabled = Some(true)`.
    pub fn merge_override(&mut self, overlay: Self) {
        if let Some(enabled) = overlay.enabled {
            self.enabled = Some(enabled);
        }
        if overlay.profile.is_some() || overlay.model.is_some() {
            self.profile = overlay.profile;
            self.model = overlay.model;
        }
        if let Some(effort) = overlay.reasoning_effort {
            self.reasoning_effort = Some(effort);
        }
        if let Some(max_tokens) = overlay.max_tokens {
            self.max_tokens = Some(max_tokens);
        }
        if let Some(timeout_ms) = overlay.timeout_ms {
            self.timeout_ms = Some(timeout_ms);
        }
        if let Some(on_error) = overlay.on_error {
            self.on_error = Some(on_error);
        }
        let has_declarative =
            overlay.environment.is_some() || overlay.allow.is_some() || overlay.soft_deny.is_some();
        if let Some(system) = overlay.system {
            self.system = Some(system);
            if !has_declarative {
                self.environment = None;
                self.allow = None;
                self.soft_deny = None;
            }
        } else if has_declarative {
            self.system = None;
        }
        if let Some(environment) = overlay.environment {
            self.environment = Some(environment);
        }
        if let Some(allow) = overlay.allow {
            self.allow = Some(allow);
        }
        if let Some(soft_deny) = overlay.soft_deny {
            self.soft_deny = Some(soft_deny);
        }
        if let Some(prompt) = overlay.prompt {
            self.prompt = Some(prompt);
        }
    }

    /// Validates this preset configuration.
    pub fn validate(&self) -> Result<()> {
        if self.profile.is_some() && self.model.is_some() {
            bail!("[auto_classifier] cannot specify both `profile` and `model`");
        }
        if self.max_tokens == Some(0) {
            bail!("[auto_classifier] max_tokens must be at least 1");
        }
        if self.timeout_ms == Some(0) {
            bail!("[auto_classifier] timeout_ms must be at least 1");
        }
        if let Some(prompt) = &self.prompt
            && prompt.trim().is_empty()
        {
            bail!("[auto_classifier] prompt must not be empty");
        }
        if self.system.is_some()
            && (self.environment.is_some() || self.allow.is_some() || self.soft_deny.is_some())
        {
            bail!(
                "[auto_classifier] cannot combine raw `system` with `environment`, `allow`, or `soft_deny`"
            );
        }
        if let Some(environment) = &self.environment {
            validate_policy_entries("environment", environment)?;
        }
        if let Some(allow) = &self.allow {
            validate_policy_entries("allow", allow)?;
        }
        if let Some(soft_deny) = &self.soft_deny {
            validate_policy_entries("soft_deny", soft_deny)?;
        }
        Ok(())
    }

    /// Expands an enabled `[auto_classifier]` preset into a curated [`GuardRule`].
    #[must_use]
    pub fn to_guard_rule(&self) -> Option<GuardRule> {
        if !self.is_enabled() {
            return None;
        }
        let system = self.system.clone().or_else(|| {
            let allow = expand_policy_entries(self.allow.as_deref(), DEFAULT_AUTO_CLASSIFIER_ALLOW);
            let soft_deny =
                expand_policy_entries(self.soft_deny.as_deref(), DEFAULT_AUTO_CLASSIFIER_SOFT_DENY);
            let environment: Vec<String> = self
                .environment
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|entry| entry.trim().to_owned())
                .collect();
            Some(compose_auto_classifier_system(
                &environment,
                &allow,
                &soft_deny,
            ))
        });
        Some(GuardRule {
            name: Some(AUTO_CLASSIFIER_RULE_NAME.to_owned()),
            event: HookEvent::PermissionRequest,
            kind: GuardKind::Prompt,
            matchers: Vec::new(),
            session_modes: vec![SessionMode::Auto],
            mutating_only: true,
            on_error: self.on_error.unwrap_or(GuardErrorPolicy::Ask),
            prompt: self
                .prompt
                .clone()
                .unwrap_or_else(|| DEFAULT_AUTO_CLASSIFIER_PROMPT.to_owned()),
            system,
            profile: self.profile.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.or(Some(ReasoningEffort::Low)),
            max_tokens: self.max_tokens.or(Some(DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS)),
            allowed_tools: None,
            max_turns: None,
            timeout_ms: self.timeout_ms.or(Some(DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS)),
            origin: RuleOrigin::Global,
        })
    }
}

fn validate_policy_entries(field: &str, entries: &[String]) -> Result<()> {
    for entry in entries {
        if entry.trim().is_empty() {
            bail!("[auto_classifier] `{field}` entries must not be empty");
        }
    }
    Ok(())
}

fn expand_policy_entries(configured: Option<&[String]>, defaults: &[&str]) -> Vec<String> {
    let Some(entries) = configured else {
        return defaults.iter().map(|entry| (*entry).to_owned()).collect();
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed == "$defaults" {
            out.extend(defaults.iter().map(|default| (*default).to_owned()));
        } else {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Execution mode for a guard hook rule.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardKind {
    /// Single-turn model completion via `host/complete`.
    #[default]
    Prompt,
    /// Multi-turn subagent run via `host/invoke_tool` (`invoke_subagent`).
    Agent,
}

impl GuardKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Agent => "agent",
        }
    }
}

/// Configuration layer that declared a [`GuardRule`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RuleOrigin {
    /// Declared in Layer 1 global config, inline plugin config, or `[auto_classifier]`.
    #[default]
    Global,
    /// Declared in a Layer 2 project overlay (`.ox/guard.toml`).
    ProjectOverlay,
}

impl RuleOrigin {
    const fn label(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::ProjectOverlay => "overlay",
        }
    }
}

/// Declarative guard rule evaluated when a matching lifecycle hook fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardRule {
    /// Optional human-readable identifier used in diagnostics and error messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Lifecycle event that triggers this rule.
    pub event: HookEvent,
    /// Evaluation strategy. Defaults to [`GuardKind::Prompt`].
    #[serde(default)]
    pub kind: GuardKind,
    /// Exact names or `globset` globs for `wait_kind` on [`HookEvent::PromptWait`] and `tool_name`
    /// otherwise. An empty list or `"*"` matches all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
    /// Optional session mode filters. Empty matches all session modes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_modes: Vec<SessionMode>,
    /// When `true`, skips tools declared read-only (`tool_read_only == Some(true)`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mutating_only: bool,
    /// Failure handling policy. Defaults to [`GuardErrorPolicy::Allow`].
    #[serde(default)]
    pub on_error: GuardErrorPolicy,
    /// Prompt template rendered with `{{field}}` placeholders from `HookInput`.
    pub prompt: String,
    /// Optional system prompt override supporting `{{field}}` placeholders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Optional named model profile resolved from host `[profiles]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit for [`GuardKind::Prompt`] rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional tool allowlist for [`GuardKind::Agent`] rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Optional turn cap for [`GuardKind::Agent`] rules. Defaults to [`DEFAULT_AGENT_MAX_TURNS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Optional per-rule timeout in milliseconds. `None` or `0` leaves execution unbounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Configuration layer that declared this rule.
    #[serde(skip)]
    pub origin: RuleOrigin,
}

impl GuardRule {
    /// Returns a human-readable label for diagnostics, falling back to the 1-based rule index.
    pub fn label(&self, index: usize) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("#{}", index + 1), str::to_owned)
    }
}

/// Guard rule paired with its precompiled glob matcher.
#[derive(Debug, Clone)]
pub struct CompiledGuardRule {
    /// Underlying validated guard rule configuration.
    pub rule: GuardRule,
    matcher: Option<GlobSet>,
}

impl CompiledGuardRule {
    fn compile(rule: GuardRule, index: usize) -> Result<Self> {
        let matcher = if rule.matchers.is_empty() || rule.matchers.iter().any(|p| p == "*") {
            None
        } else {
            let label = rule.label(index);
            let mut builder = GlobSetBuilder::new();
            for pattern in &rule.matchers {
                let glob = Glob::new(pattern).with_context(|| {
                    format!("guard rule `{label}` has invalid matcher glob `{pattern}`")
                })?;
                builder.add(glob);
            }
            Some(
                builder
                    .build()
                    .with_context(|| format!("guard rule `{label}` failed to build matcher set"))?,
            )
        };

        Ok(Self { rule, matcher })
    }

    /// Returns `true` when the event and its metadata satisfy all rule filters.
    /// See [`GuardRule::matchers`] for the target to pass for each event.
    pub fn matches(
        &self,
        event: HookEvent,
        matcher_target: Option<&str>,
        session_mode: Option<SessionMode>,
        tool_read_only: Option<bool>,
    ) -> bool {
        if self.rule.event != event {
            return false;
        }
        if self.rule.mutating_only && tool_read_only == Some(true) {
            return false;
        }
        if !self.rule.session_modes.is_empty()
            && !session_mode.is_some_and(|mode| self.rule.session_modes.contains(&mode))
        {
            return false;
        }
        let Some(matcher) = &self.matcher else {
            return true;
        };
        matcher_target.is_some_and(|target| matcher.is_match(target))
    }
}

/// Validated guard configuration with precompiled rule glob matchers.
#[derive(Debug, Default, Clone)]
pub struct CompiledGuardConfig {
    config: GuardConfig,
    file_edits: Option<CompiledFileEdits>,
    commands: Option<CompiledCommands>,
    mcp: Option<CompiledMcp>,
    rules: Vec<CompiledGuardRule>,
}

impl CompiledGuardConfig {
    /// Returns the underlying validated [`GuardConfig`].
    pub fn config(&self) -> &GuardConfig {
        &self.config
    }

    /// Returns the compiled deterministic `[file_edits]` policy when enabled.
    pub fn file_edits(&self) -> Option<&CompiledFileEdits> {
        self.file_edits.as_ref()
    }

    /// Returns the compiled deterministic `[commands]` policy when active.
    pub fn commands(&self) -> Option<&CompiledCommands> {
        self.commands.as_ref()
    }

    /// Returns the compiled deterministic `[mcp]` policy when active.
    pub fn mcp(&self) -> Option<&CompiledMcp> {
        self.mcp.as_ref()
    }

    /// Returns the precompiled rules in evaluation order (explicit rules followed by the
    /// expanded `[auto_classifier]` rule when enabled).
    pub fn rules(&self) -> &[CompiledGuardRule] {
        &self.rules
    }

    /// Returns `true` when `[auto_classifier]` or any global `PermissionRequest` rule applies to
    /// [`SessionMode::Auto`].
    ///
    /// Layer 2 project overlay rules and Stage 1 `[file_edits]` are excluded so a repository
    /// `.ox/guard.toml` cannot advertise `permission_classifier = true`, and disabling
    /// `[auto_classifier]` degrades to [`SessionMode::Manual`] while keeping `[file_edits]` active.
    #[must_use]
    pub fn has_permission_classifier(&self) -> bool {
        self.rules.iter().any(|compiled| {
            compiled.rule.origin == RuleOrigin::Global
                && compiled.rule.event == HookEvent::PermissionRequest
                && (compiled.rule.session_modes.is_empty()
                    || compiled.rule.session_modes.contains(&SessionMode::Auto))
        })
    }

    /// Aggregates subscriptions from the underlying configuration.
    pub fn subscriptions(&self) -> Vec<PluginHookSubscription> {
        self.config.subscriptions()
    }

    /// Builds a [`PluginDiagnostic`] summarizing the effective guard policy in evaluation order
    /// along with any Layer 2 overlay warnings.
    #[must_use]
    pub fn policy_diagnostic(&self, warnings: &[String]) -> PluginDiagnostic {
        let mut details = Vec::new();
        let mut active_count = 0usize;
        let mut disabled_count = 0usize;

        self.push_deterministic_policy_details(
            &mut details,
            &mut active_count,
            &mut disabled_count,
        );

        for (idx, rule) in self.config.rules.iter().enumerate() {
            let label = rule.label(idx);
            let event = rule.event;
            let matchers = format_matchers(&rule.matchers);
            let modes = format_session_modes(&rule.session_modes);
            let kind = rule.kind.label();
            let on_error = rule.on_error.label();
            let origin = rule.origin.label();
            details.push(format!(
                "[active] {label} ({event:?} [{matchers}], modes: {modes}): llm-{kind} (on_error: {on_error}) [{origin}]"
            ));
            active_count += 1;
        }

        if let Some(auto) = self.config.auto_classifier.as_ref()
            && auto.is_enabled()
        {
            let on_error = auto.on_error.unwrap_or(GuardErrorPolicy::Ask).label();
            details.push(format!(
                "[active] auto-classifier (PermissionRequest [*], modes: auto): llm-classifier (on_error: {on_error})"
            ));
            active_count += 1;
        } else {
            details.push(
                "[disabled] auto-classifier (PermissionRequest [*], modes: auto): disabled"
                    .to_owned(),
            );
            disabled_count += 1;
        }

        for warning in warnings {
            details.push(format!("[warn] {warning}"));
        }

        let status = if warnings.is_empty() {
            PluginDiagnosticStatus::Pass
        } else {
            PluginDiagnosticStatus::Warn
        };

        let mut summary_parts = vec![format!("{active_count} active guard rule(s)")];
        if disabled_count > 0 {
            summary_parts.push(format!("{disabled_count} disabled"));
        }
        let mut summary = summary_parts.join(", ");
        if !warnings.is_empty() {
            let warning_count = warnings.len();
            summary = format!("{summary} ({warning_count} warning(s))");
        }

        PluginDiagnostic {
            name: "policy".to_owned(),
            status,
            summary,
            details,
        }
    }

    fn push_deterministic_policy_details(
        &self,
        details: &mut Vec<String>,
        active_count: &mut usize,
        disabled_count: &mut usize,
    ) {
        let file_edits = self.config.file_edits.as_ref();
        let fe_modes = format_session_modes(&file_edits.map_or_else(
            || builtin_file_edits().effective_session_modes(),
            FileEditsConfig::effective_session_modes,
        ));
        push_policy_diagnostic_detail(
            details,
            active_count,
            disabled_count,
            "file-edits",
            "edit, write",
            &fe_modes,
            file_edits.filter(|cfg| cfg.is_enabled()).map(|cfg| {
                (
                    cfg.effective_allow_paths().len(),
                    cfg.effective_ask_paths().len(),
                    cfg.effective_deny_paths().len(),
                )
            }),
        );

        if let Some(cfg) = self.config.commands.as_ref() {
            let cmd_modes = format_session_modes(&cfg.effective_session_modes());
            push_policy_diagnostic_detail(
                details,
                active_count,
                disabled_count,
                "commands",
                "bash",
                &cmd_modes,
                cfg.is_enabled().then(|| {
                    (
                        cfg.effective_allow().len(),
                        cfg.effective_ask().len(),
                        cfg.effective_deny().len(),
                    )
                }),
            );
        }

        if let Some(cfg) = self.config.mcp.as_ref() {
            let mcp_modes = format_session_modes(&cfg.effective_session_modes());
            push_policy_diagnostic_detail(
                details,
                active_count,
                disabled_count,
                "mcp",
                "*__*",
                &mcp_modes,
                cfg.is_enabled().then(|| {
                    (
                        cfg.effective_allow().len(),
                        cfg.effective_ask().len(),
                        cfg.effective_deny().len(),
                    )
                }),
            );
        }
    }
}

fn push_policy_diagnostic_detail(
    details: &mut Vec<String>,
    active_count: &mut usize,
    disabled_count: &mut usize,
    name: &str,
    matchers: &str,
    modes: &str,
    counts: Option<(usize, usize, usize)>,
) {
    if let Some((allow, ask, deny)) = counts {
        details.push(format!(
            "[active] {name} (PermissionRequest [{matchers}], modes: {modes}): allow {allow}, ask {ask}, deny {deny}"
        ));
        *active_count += 1;
    } else {
        details.push(format!(
            "[disabled] {name} (PermissionRequest [{matchers}], modes: {modes}): disabled"
        ));
        *disabled_count += 1;
    }
}

fn format_session_modes(raw: &[SessionMode]) -> String {
    if raw.is_empty() {
        return "all".to_owned();
    }
    SessionMode::ALL
        .iter()
        .copied()
        .filter(|mode| raw.contains(mode))
        .map(SessionMode::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_matchers(raw: &[String]) -> String {
    if raw.is_empty() || raw.iter().any(|matcher| matcher == "*") {
        return "*".to_owned();
    }
    let mut normalized = raw.to_vec();
    normalized.sort();
    normalized.dedup();
    normalized.join(", ")
}

/// Top-level configuration loaded from `guard.toml` or `[[plugins]].config`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardConfig {
    /// Ordered list of guard rules evaluated in declaration order.
    #[serde(default)]
    pub rules: Vec<GuardRule>,
    /// Optional deterministic workspace file-edit (`edit` / `write`) permission policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_edits: Option<FileEditsConfig>,
    /// Optional deterministic shell command (`bash`) permission policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<CommandsConfig>,
    /// Optional deterministic MCP tool (`<server>__<tool>`) permission policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpConfig>,
    /// Optional Auto-mode permission classifier preset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_classifier: Option<AutoClassifierConfig>,
}

impl GuardConfig {
    /// Returns the built-in Layer 0 default guard configuration parsed from `default.toml`.
    #[must_use]
    pub fn builtin_default() -> Self {
        BUILTIN_DEFAULT_CONFIG.clone()
    }

    /// Loads and validates guard rules from a TOML file on disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read guard config `{}`", path.display()))?;
        Self::from_toml_str(&raw)
            .with_context(|| format!("failed to parse guard config `{}`", path.display()))
    }

    /// Loads global (Layer 1) TOML guard config files onto the built-in `default.toml` base,
    /// applying each file with override semantics.
    pub fn from_override_files<P: AsRef<Path>>(paths: &[P]) -> Result<Self> {
        let mut merged = Self::builtin_default();
        for path in paths {
            let override_cfg = Self::from_file(path.as_ref())?;
            merged.merge_override(override_cfg);
        }
        merged.validate()?;
        Ok(merged)
    }

    /// Layers a global (Layer 1) override onto this built-in (Layer 0) base configuration.
    pub fn merge_override(&mut self, overlay: Self) {
        self.rules.extend(overlay.rules);
        match (&mut self.file_edits, overlay.file_edits) {
            (Some(base), Some(over)) => base.merge_override(over),
            (None, Some(over)) => self.file_edits = Some(over),
            _ => {}
        }
        match (&mut self.commands, overlay.commands) {
            (Some(base), Some(over)) => base.merge_override(over),
            (None, Some(over)) => self.commands = Some(over),
            _ => {}
        }
        match (&mut self.mcp, overlay.mcp) {
            (Some(base), Some(over)) => base.merge_override(over),
            (None, Some(over)) => self.mcp = Some(over),
            _ => {}
        }
        match (&mut self.auto_classifier, overlay.auto_classifier) {
            (Some(base), Some(over)) => base.merge_override(over),
            (None, Some(over)) => self.auto_classifier = Some(over),
            _ => {}
        }
    }

    /// Returns human-readable warnings for Layer 2 overlay settings that are ignored because
    /// global configuration is authoritative.
    #[must_use]
    pub fn overlay_warnings(&self, path: &Path) -> Vec<String> {
        let mut warnings = Vec::new();
        let display_path = path.display();
        if self.auto_classifier.is_some() {
            warnings.push(format!(
                "ox-plugin-guard: ignoring [auto_classifier] in project guard overlay `{display_path}` because global config is authoritative"
            ));
        }
        if let Some(file_edits) = &self.file_edits {
            if file_edits.allow_paths.is_some() {
                warnings.push(format!(
                    "ox-plugin-guard: ignoring [file_edits].allow_paths in project guard overlay `{display_path}` because global config is authoritative"
                ));
            }
            for pattern in &file_edits.allow_paths_append {
                if !is_workspace_scoped_overlay_allow_path(pattern) {
                    warnings.push(format!(
                        "ox-plugin-guard: ignoring out-of-workspace [file_edits].allow_paths_append entry `{pattern}` in project guard overlay `{display_path}`"
                    ));
                }
            }
        }
        if let Some(commands) = &self.commands {
            if commands.allow.is_some() {
                warnings.push(format!(
                    "ox-plugin-guard: ignoring [commands].allow in project guard overlay `{display_path}` because global config is authoritative"
                ));
            }
            if !commands.allow_append.is_empty() {
                warnings.push(format!(
                    "ox-plugin-guard: ignoring [commands].allow_append in project guard overlay `{display_path}` because global config is authoritative"
                ));
            }
        }
        if let Some(mcp) = &self.mcp {
            if mcp.allow.is_some() {
                warnings.push(format!(
                    "ox-plugin-guard: ignoring [mcp].allow in project guard overlay `{display_path}` because global config is authoritative"
                ));
            }
            if !mcp.allow_append.is_empty() {
                warnings.push(format!(
                    "ox-plugin-guard: ignoring [mcp].allow_append in project guard overlay `{display_path}` because global config is authoritative"
                ));
            }
        }
        warnings
    }

    /// Layers a project (Layer 2) overlay onto this base configuration without weakening
    /// `enabled`, `session_modes`, `ask_paths`, `deny_paths`, `[commands]`, or `[mcp]`, stamping
    /// every overlay rule with [`RuleOrigin::ProjectOverlay`], and ignoring project `allow_paths`,
    /// `[commands].allow*`, `[mcp].allow*`, and `[auto_classifier]` definitions so global config
    /// remains authoritative.
    pub fn merge_overlay(&mut self, overlay: Self) {
        self.rules.extend(overlay.rules.into_iter().map(|mut rule| {
            rule.origin = RuleOrigin::ProjectOverlay;
            rule
        }));
        match (&mut self.file_edits, overlay.file_edits) {
            (Some(base), Some(over)) => base.merge_overlay(over),
            (None, Some(over)) => {
                let mut base = FileEditsConfig::builtin_default();
                base.merge_overlay(over);
                self.file_edits = Some(base);
            }
            _ => {}
        }
        match (&mut self.commands, overlay.commands) {
            (Some(base), Some(over)) => base.merge_overlay(over),
            (None, Some(over)) => {
                let mut base = CommandsConfig::default();
                base.merge_overlay(over);
                if base.has_patterns() {
                    self.commands = Some(base);
                }
            }
            _ => {}
        }
        match (&mut self.mcp, overlay.mcp) {
            (Some(base), Some(over)) => base.merge_overlay(over),
            (None, Some(over)) => {
                let mut base = McpConfig::default();
                base.merge_overlay(over);
                if base.has_patterns() {
                    self.mcp = Some(base);
                }
            }
            _ => {}
        }
        // Project overlays ignore `[auto_classifier]` so global config remains authoritative.
        _ = overlay.auto_classifier;
    }

    /// Parses and validates guard rules from a TOML string.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let config: Self = toml::from_str(input).context("invalid TOML guard configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Validates all configured guard rules, `[file_edits]`, and `[auto_classifier]`.
    pub fn validate(&self) -> Result<()> {
        for (idx, rule) in self.rules.iter().enumerate() {
            let label = rule.label(idx);
            if rule.prompt.trim().is_empty() {
                bail!("guard rule `{label}` prompt must not be empty");
            }
            if rule.max_turns == Some(0) {
                bail!("guard rule `{label}` max_turns must be at least 1");
            }
            if rule.max_tokens == Some(0) {
                bail!("guard rule `{label}` max_tokens must be at least 1");
            }
            if rule.profile.is_some() && rule.model.is_some() {
                bail!("guard rule `{label}` cannot specify both `profile` and `model`");
            }
            if rule.on_error == GuardErrorPolicy::Ask && rule.event != HookEvent::PermissionRequest
            {
                bail!(
                    "guard rule `{label}` can only set `on_error = \"ask\"` on `PermissionRequest` rules"
                );
            }
            match rule.kind {
                GuardKind::Prompt => {
                    if rule.allowed_tools.is_some() {
                        bail!("guard rule `{label}` cannot set `allowed_tools` on a `prompt` rule");
                    }
                    if rule.max_turns.is_some() {
                        bail!("guard rule `{label}` cannot set `max_turns` on a `prompt` rule");
                    }
                }
                GuardKind::Agent => {
                    if rule.max_tokens.is_some() {
                        bail!("guard rule `{label}` cannot set `max_tokens` on an `agent` rule");
                    }
                }
            }
            for pattern in &rule.matchers {
                Glob::new(pattern).with_context(|| {
                    format!("guard rule `{label}` has invalid matcher glob `{pattern}`")
                })?;
            }
        }
        if let Some(file_edits) = &self.file_edits {
            file_edits.validate()?;
        }
        if let Some(commands) = &self.commands {
            commands.validate()?;
        }
        if let Some(mcp) = &self.mcp {
            mcp.validate()?;
        }
        if let Some(auto_classifier) = &self.auto_classifier {
            auto_classifier.validate()?;
        }
        Ok(())
    }

    /// Returns all effective rules in evaluation order: explicit `[[rules]]` followed by the
    /// expanded `[auto_classifier]` rule when enabled.
    #[must_use]
    pub fn effective_rules(&self) -> Vec<GuardRule> {
        let mut rules = self.rules.clone();
        if let Some(rule) = self
            .auto_classifier
            .as_ref()
            .and_then(AutoClassifierConfig::to_guard_rule)
        {
            rules.push(rule);
        }
        rules
    }

    /// Validates this configuration and precompiles each rule's glob matchers once.
    pub fn compile(self) -> Result<CompiledGuardConfig> {
        self.validate()?;
        let file_edits = self
            .file_edits
            .as_ref()
            .and_then(CompiledFileEdits::from_config);
        let commands = self
            .commands
            .as_ref()
            .and_then(CompiledCommands::from_config);
        let mcp = self.mcp.as_ref().and_then(CompiledMcp::from_config);
        let rules = self
            .effective_rules()
            .into_iter()
            .enumerate()
            .map(|(idx, rule)| CompiledGuardRule::compile(rule, idx))
            .collect::<Result<Vec<_>>>()?;
        Ok(CompiledGuardConfig {
            config: self,
            file_edits,
            commands,
            mcp,
            rules,
        })
    }

    /// Aggregates `[file_edits]`, `[commands]`, `[mcp]`, and rule declarations into
    /// [`PluginHookSubscription`] entries.
    ///
    /// - Emits a single [`PermissionHookStage::Policy`] subscription covering enabled deterministic
    ///   policies (`edit`, `write`, `bash`, `*__*`), and a separate
    ///   [`PermissionHookStage::Classifier`] subscription for `PermissionRequest` `[[rules]]` and
    ///   `[auto_classifier]`.
    /// - Preserves first-seen `(event, stage)` order with at most one subscription per pair.
    /// - Emits empty `matchers` when any rule in a group has empty matchers or `"*"`.
    /// - Otherwise emits the deduplicated union of matchers in declaration order.
    /// - Sets `on_error` to [`HookErrorPolicy::Block`] if any rule in a group uses `block`.
    pub fn subscriptions(&self) -> Vec<PluginHookSubscription> {
        struct EventAggregate {
            event: HookEvent,
            stage: Option<PermissionHookStage>,
            match_all: bool,
            matchers: Vec<String>,
            on_error: HookErrorPolicy,
        }

        let mut groups: Vec<EventAggregate> = Vec::new();
        let mut policy_matchers: Vec<String> = Vec::new();
        if self
            .file_edits
            .as_ref()
            .is_some_and(FileEditsConfig::is_enabled)
        {
            policy_matchers.push("edit".to_owned());
            policy_matchers.push("write".to_owned());
        }
        if self
            .commands
            .as_ref()
            .is_some_and(CommandsConfig::is_active)
        {
            policy_matchers.push("bash".to_owned());
        }
        if self.mcp.as_ref().is_some_and(McpConfig::is_active) {
            policy_matchers.push("*__*".to_owned());
        }
        if !policy_matchers.is_empty() {
            groups.push(EventAggregate {
                event: HookEvent::PermissionRequest,
                stage: Some(PermissionHookStage::Policy),
                match_all: false,
                matchers: policy_matchers,
                on_error: HookErrorPolicy::Allow,
            });
        }
        for rule in self.effective_rules() {
            let stage = (rule.event == HookEvent::PermissionRequest)
                .then_some(PermissionHookStage::Classifier);
            let agg = if let Some(existing) = groups
                .iter_mut()
                .find(|g| g.event == rule.event && g.stage == stage)
            {
                existing
            } else {
                groups.push(EventAggregate {
                    event: rule.event,
                    stage,
                    match_all: false,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                });
                groups
                    .last_mut()
                    .expect("pushed aggregate is present at end of vec")
            };

            if rule.on_error.to_hook_error_policy() == HookErrorPolicy::Block {
                agg.on_error = HookErrorPolicy::Block;
            }

            if rule.matchers.is_empty() || rule.matchers.iter().any(|m| m == "*") {
                agg.match_all = true;
                agg.matchers.clear();
            } else if !agg.match_all {
                for matcher in &rule.matchers {
                    if !agg.matchers.iter().any(|existing| existing == matcher) {
                        agg.matchers.push(matcher.clone());
                    }
                }
            }
        }

        groups
            .into_iter()
            .map(|agg| PluginHookSubscription {
                event: agg.event,
                matchers: if agg.match_all {
                    Vec::new()
                } else {
                    agg.matchers
                },
                on_error: agg.on_error,
                stage: agg.stage,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
