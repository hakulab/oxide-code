//! Declarative TOML guard rule configuration, validation, matching, and subscription aggregation.

use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ox_protocol::plugin::{
    HookErrorPolicy, HookEvent, PluginHookSubscription, ReasoningEffort, SessionMode,
};
use serde::{Deserialize, Serialize};

use crate::render::DEFAULT_AUTO_CLASSIFIER_PROMPT;

/// Default turn cap for [`GuardKind::Agent`] rules when `max_turns` is omitted.
pub const DEFAULT_AGENT_MAX_TURNS: usize = 5;

/// Default maximum output token budget for the `[auto_classifier]` preset.
pub const DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS: u32 = 256;

/// Default timeout in milliseconds for the `[auto_classifier]` preset.
pub const DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS: u64 = 10_000;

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
    /// Converts this guard error policy into the wire [`HookErrorPolicy`] for manifest
    /// subscriptions.
    #[must_use]
    pub const fn to_hook_error_policy(self) -> HookErrorPolicy {
        match self {
            Self::Block => HookErrorPolicy::Block,
            Self::Allow | Self::Ask => HookErrorPolicy::Allow,
        }
    }
}

/// Opt-in `[auto_classifier]` preset configuration that expands into a curated
/// [`HookEvent::PermissionRequest`] rule for [`SessionMode::Auto`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoClassifierConfig {
    /// Whether the built-in Auto-mode permission classifier preset is enabled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// Optional named model profile resolved from host `[profiles]` (mutually exclusive with
    /// `model`).
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override (mutually exclusive with `profile`).
    pub model: Option<String>,
    /// Optional reasoning effort override. Defaults to [`ReasoningEffort::Low`].
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit. Defaults to [`DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS`].
    pub max_tokens: Option<u32>,
    /// Optional timeout in milliseconds. Defaults to [`DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS`].
    pub timeout_ms: Option<u64>,
    /// Failure handling policy. Defaults to [`GuardErrorPolicy::Ask`].
    pub on_error: Option<GuardErrorPolicy>,
    /// Optional system prompt override supporting `{{field}}` placeholders.
    pub system: Option<String>,
    /// Optional user prompt template override supporting `{{field}}` placeholders.
    pub prompt: Option<String>,
}

impl AutoClassifierConfig {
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
        Ok(())
    }

    /// Expands an enabled `[auto_classifier]` preset into a curated [`GuardRule`].
    #[must_use]
    pub fn to_guard_rule(&self) -> Option<GuardRule> {
        if !self.enabled {
            return None;
        }
        Some(GuardRule {
            name: Some("auto-classifier".to_owned()),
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
            system: self.system.clone(),
            profile: self.profile.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.or(Some(ReasoningEffort::Low)),
            max_tokens: self.max_tokens.or(Some(DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS)),
            allowed_tools: None,
            max_turns: None,
            timeout_ms: self.timeout_ms.or(Some(DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS)),
        })
    }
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

/// Declarative guard rule evaluated when a matching lifecycle hook fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardRule {
    /// Optional human-readable identifier used in diagnostics and error messages.
    pub name: Option<String>,
    /// Lifecycle event that triggers this rule.
    pub event: HookEvent,
    /// Evaluation strategy. Defaults to [`GuardKind::Prompt`].
    #[serde(default)]
    pub kind: GuardKind,
    /// Optional tool name filters (exact names or `globset` globs). Empty or `"*"` matches all.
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
    pub system: Option<String>,
    /// Optional named model profile resolved from host `[profiles]`.
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override.
    pub model: Option<String>,
    /// Optional reasoning effort override.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit for [`GuardKind::Prompt`] rules.
    pub max_tokens: Option<u32>,
    /// Optional tool allowlist for [`GuardKind::Agent`] rules.
    pub allowed_tools: Option<Vec<String>>,
    /// Optional turn cap for [`GuardKind::Agent`] rules. Defaults to [`DEFAULT_AGENT_MAX_TURNS`].
    pub max_turns: Option<usize>,
    /// Optional per-rule timeout in milliseconds. `None` or `0` leaves execution unbounded.
    pub timeout_ms: Option<u64>,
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

/// Guard rule paired with its precompiled tool-name glob matcher.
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

    /// Returns `true` when this rule applies to `event`, optional `tool_name`, `session_mode`, and
    /// `tool_read_only`.
    pub fn matches(
        &self,
        event: HookEvent,
        tool_name: Option<&str>,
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
        tool_name.is_some_and(|name| matcher.is_match(name))
    }
}

/// Validated guard configuration with precompiled rule glob matchers.
#[derive(Debug, Default, Clone)]
pub struct CompiledGuardConfig {
    config: GuardConfig,
    rules: Vec<CompiledGuardRule>,
}

impl CompiledGuardConfig {
    /// Returns the underlying validated [`GuardConfig`].
    pub fn config(&self) -> &GuardConfig {
        &self.config
    }

    /// Returns the precompiled rules in evaluation order (explicit rules followed by the
    /// expanded `[auto_classifier]` rule when enabled).
    pub fn rules(&self) -> &[CompiledGuardRule] {
        &self.rules
    }

    /// Returns `true` when `[auto_classifier]` is enabled or any `PermissionRequest` rule applies
    /// to [`SessionMode::Auto`].
    #[must_use]
    pub fn has_permission_classifier(&self) -> bool {
        self.rules.iter().any(|compiled| {
            compiled.rule.event == HookEvent::PermissionRequest
                && (compiled.rule.session_modes.is_empty()
                    || compiled.rule.session_modes.contains(&SessionMode::Auto))
        })
    }

    /// Aggregates subscriptions from the underlying configuration.
    pub fn subscriptions(&self) -> Vec<PluginHookSubscription> {
        self.config.subscriptions()
    }
}

/// Top-level configuration loaded from `guard.toml` or `[[plugins]].config`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardConfig {
    /// Ordered list of guard rules evaluated in declaration order.
    #[serde(default)]
    pub rules: Vec<GuardRule>,
    /// Optional opt-in Auto-mode permission classifier preset.
    pub auto_classifier: Option<AutoClassifierConfig>,
}

impl GuardConfig {
    /// Loads and validates guard rules from a TOML file on disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read guard config `{}`", path.display()))?;
        Self::from_toml_str(&raw)
            .with_context(|| format!("failed to parse guard config `{}`", path.display()))
    }

    /// Parses and validates guard rules from a TOML string.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let config: Self = toml::from_str(input).context("invalid TOML guard configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Validates all configured guard rules.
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
        let rules = self
            .effective_rules()
            .into_iter()
            .enumerate()
            .map(|(idx, rule)| CompiledGuardRule::compile(rule, idx))
            .collect::<Result<Vec<_>>>()?;
        Ok(CompiledGuardConfig {
            config: self,
            rules,
        })
    }

    /// Aggregates rule declarations into at most one [`PluginHookSubscription`] per [`HookEvent`].
    ///
    /// - Preserves first-seen event order.
    /// - Emits empty `matchers` when any rule for an event has empty matchers or `"*"`.
    /// - Otherwise emits the deduplicated union of matchers in declaration order.
    /// - Sets `on_error` to [`HookErrorPolicy::Block`] if any rule for that event uses `block`.
    pub fn subscriptions(&self) -> Vec<PluginHookSubscription> {
        struct EventAggregate {
            event: HookEvent,
            match_all: bool,
            matchers: Vec<String>,
            on_error: HookErrorPolicy,
        }

        let mut groups: Vec<EventAggregate> = Vec::new();
        for rule in self.effective_rules() {
            let agg = if let Some(existing) = groups.iter_mut().find(|g| g.event == rule.event) {
                existing
            } else {
                groups.push(EventAggregate {
                    event: rule.event,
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
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_protocol::plugin::{HookErrorPolicy, HookEvent, ReasoningEffort, SessionMode};

    use super::{
        DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS, DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS, GuardConfig,
        GuardErrorPolicy, GuardKind,
    };

    #[test]
    fn parses_prompt_and_agent_rules_from_toml() {
        let toml = indoc! {r#"
            [[rules]]
            name = "block-rm"
            event = "PreToolUse"
            kind = "prompt"
            matchers = ["bash"]
            on_error = "block"
            profile = "fast"
            reasoning_effort = "low"
            max_tokens = 256
            timeout_ms = 5000
            prompt = "Check command: {{tool_input}}"
            system = "Return strict JSON."

            [[rules]]
            name = "verify-tests"
            event = "Stop"
            kind = "agent"
            model = "test-model"
            allowed_tools = ["read", "bash"]
            max_turns = 4
            prompt = "Verify work: {{last_assistant_message}}"
        "#};

        let cfg = GuardConfig::from_toml_str(toml).expect("valid guard config");
        assert_eq!(cfg.rules.len(), 2);

        let first = &cfg.rules[0];
        assert_eq!(first.name.as_deref(), Some("block-rm"));
        assert_eq!(first.event, HookEvent::PreToolUse);
        assert_eq!(first.kind, GuardKind::Prompt);
        assert_eq!(first.matchers, vec!["bash"]);
        assert_eq!(first.on_error, GuardErrorPolicy::Block);
        assert_eq!(first.profile.as_deref(), Some("fast"));
        assert_eq!(first.model, None);
        assert_eq!(first.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(first.max_tokens, Some(256));
        assert_eq!(first.timeout_ms, Some(5000));

        let second = &cfg.rules[1];
        assert_eq!(second.name.as_deref(), Some("verify-tests"));
        assert_eq!(second.event, HookEvent::Stop);
        assert_eq!(second.kind, GuardKind::Agent);
        assert_eq!(second.model.as_deref(), Some("test-model"));
        assert_eq!(
            second.allowed_tools.as_deref(),
            Some(&["read".to_owned(), "bash".to_owned()][..])
        );
        assert_eq!(second.max_turns, Some(4));
        assert_eq!(second.on_error, GuardErrorPolicy::Allow);
    }

    #[test]
    fn rejects_invalid_rules() {
        let cases = [
            (
                "empty prompt",
                indoc! {r#"
                    [[rules]]
                    name = "blank"
                    event = "Stop"
                    prompt = "   "
                "#},
                "prompt must not be empty",
            ),
            (
                "zero max_turns",
                indoc! {r#"
                    [[rules]]
                    name = "zero-turns"
                    event = "Stop"
                    kind = "agent"
                    max_turns = 0
                    prompt = "Check."
                "#},
                "max_turns must be at least 1",
            ),
            (
                "both profile and model",
                indoc! {r#"
                    [[rules]]
                    name = "conflict"
                    event = "Stop"
                    profile = "fast"
                    model = "test-model"
                    prompt = "Check."
                "#},
                "cannot specify both `profile` and `model`",
            ),
            (
                "zero max_tokens",
                indoc! {r#"
                    [[rules]]
                    name = "zero-tokens"
                    event = "Stop"
                    max_tokens = 0
                    prompt = "Check."
                "#},
                "max_tokens must be at least 1",
            ),
            (
                "invalid glob matcher",
                indoc! {r#"
                    [[rules]]
                    name = "bad-glob"
                    event = "PreToolUse"
                    matchers = ["[unclosed"]
                    prompt = "Check."
                "#},
                "invalid matcher glob",
            ),
        ];

        for (label, input, expected_err) in cases {
            let err = GuardConfig::from_toml_str(input)
                .expect_err(&format!("case `{label}` should fail validation"));
            assert!(
                err.to_string().contains(expected_err),
                "case `{label}` error `{err}` did not contain `{expected_err}`"
            );
        }
    }

    #[test]
    fn rejects_unknown_and_kind_mismatched_fields() {
        let cases = [
            (
                "allowed_tools on prompt rule",
                indoc! {r#"
                    [[rules]]
                    name = "prompt-tools"
                    event = "Stop"
                    kind = "prompt"
                    allowed_tools = ["read"]
                    prompt = "Check."
                "#},
                "cannot set `allowed_tools` on a `prompt` rule",
            ),
            (
                "max_turns on prompt rule",
                indoc! {r#"
                    [[rules]]
                    name = "prompt-turns"
                    event = "Stop"
                    kind = "prompt"
                    max_turns = 2
                    prompt = "Check."
                "#},
                "cannot set `max_turns` on a `prompt` rule",
            ),
            (
                "max_tokens on agent rule",
                indoc! {r#"
                    [[rules]]
                    name = "agent-tokens"
                    event = "Stop"
                    kind = "agent"
                    max_tokens = 256
                    prompt = "Check."
                "#},
                "cannot set `max_tokens` on an `agent` rule",
            ),
            (
                "unknown top-level field",
                "extra = true\n",
                "invalid TOML guard configuration",
            ),
            (
                "unknown rule field",
                indoc! {r#"
                    [[rules]]
                    event = "Stop"
                    prompt = "Check."
                    unknown_field = 1
                "#},
                "invalid TOML guard configuration",
            ),
        ];

        for (label, input, expected_err) in cases {
            let err = GuardConfig::from_toml_str(input)
                .expect_err(&format!("case `{label}` should fail validation"));
            assert!(
                err.to_string().contains(expected_err),
                "case `{label}` error `{err}` did not contain `{expected_err}`"
            );
        }
    }

    #[test]
    fn aggregates_subscriptions_to_at_most_one_per_event() {
        let toml = indoc! {r#"
            [[rules]]
            event = "PreToolUse"
            matchers = ["write", "edit"]
            on_error = "allow"
            prompt = "Rule 1"

            [[rules]]
            event = "Stop"
            prompt = "Rule 2"

            [[rules]]
            event = "PreToolUse"
            matchers = ["edit", "mcp__*"]
            on_error = "block"
            prompt = "Rule 3"

            [[rules]]
            event = "PostToolUse"
            matchers = ["bash"]
            prompt = "Rule 4"

            [[rules]]
            event = "PostToolUse"
            matchers = ["*"]
            prompt = "Rule 5"
        "#};

        let cfg = GuardConfig::from_toml_str(toml).expect("valid config");
        let subs = cfg.subscriptions();

        assert_eq!(subs.len(), 3);

        assert_eq!(subs[0].event, HookEvent::PreToolUse);
        assert_eq!(subs[0].matchers, vec!["write", "edit", "mcp__*"]);
        assert_eq!(subs[0].on_error, HookErrorPolicy::Block);

        assert_eq!(subs[1].event, HookEvent::Stop);
        assert_eq!(subs[1].matchers, Vec::<String>::new());
        assert_eq!(subs[1].on_error, HookErrorPolicy::Allow);

        assert_eq!(subs[2].event, HookEvent::PostToolUse);
        assert_eq!(subs[2].matchers, Vec::<String>::new());
        assert_eq!(subs[2].on_error, HookErrorPolicy::Allow);
    }

    #[test]
    fn rule_matches_event_and_glob_matchers() {
        let toml = indoc! {r#"
            [[rules]]
            event = "PreToolUse"
            matchers = ["write", "mcp__*"]
            prompt = "Check."
        "#};

        let compiled = GuardConfig::from_toml_str(toml)
            .expect("valid config")
            .compile()
            .expect("compile matchers");
        let rule = &compiled.rules()[0];

        assert!(rule.matches(HookEvent::PreToolUse, Some("write"), None, None));
        assert!(rule.matches(HookEvent::PreToolUse, Some("mcp__github__push"), None, None));
        assert!(!rule.matches(HookEvent::PreToolUse, Some("read"), None, None));
        assert!(!rule.matches(HookEvent::PreToolUse, None, None, None));
        assert!(!rule.matches(HookEvent::PostToolUse, Some("write"), None, None));
    }

    #[test]
    fn rule_filters_by_session_modes_and_mutating_only() {
        let toml = indoc! {r#"
            [[rules]]
            name = "auto-only-mutating"
            event = "PermissionRequest"
            session_modes = ["auto"]
            mutating_only = true
            on_error = "ask"
            prompt = "Classify {{tool_name}}"
        "#};

        let compiled = GuardConfig::from_toml_str(toml)
            .expect("valid config")
            .compile()
            .expect("compile");
        assert!(compiled.has_permission_classifier());
        let rule = &compiled.rules()[0];

        assert!(rule.matches(
            HookEvent::PermissionRequest,
            Some("bash"),
            Some(SessionMode::Auto),
            Some(false)
        ));
        assert!(rule.matches(
            HookEvent::PermissionRequest,
            Some("bash"),
            Some(SessionMode::Auto),
            None
        ));
        assert!(!rule.matches(
            HookEvent::PermissionRequest,
            Some("read"),
            Some(SessionMode::Auto),
            Some(true)
        ));
        assert!(!rule.matches(
            HookEvent::PermissionRequest,
            Some("bash"),
            Some(SessionMode::Manual),
            Some(false)
        ));
        assert!(!rule.matches(
            HookEvent::PermissionRequest,
            Some("bash"),
            None,
            Some(false)
        ));
    }

    #[test]
    fn auto_classifier_preset_expands_after_explicit_rules_and_validates() {
        let toml = indoc! {r#"
            [[rules]]
            name = "explicit-perm"
            event = "PermissionRequest"
            matchers = ["bash"]
            on_error = "ask"
            prompt = "Check bash"

            [auto_classifier]
            enabled = true
            profile = "fast"
        "#};

        let compiled = GuardConfig::from_toml_str(toml)
            .expect("valid config")
            .compile()
            .expect("compile");
        assert!(compiled.has_permission_classifier());
        assert_eq!(compiled.rules().len(), 2);
        assert_eq!(
            compiled.rules()[0].rule.name.as_deref(),
            Some("explicit-perm")
        );

        let auto_rule = &compiled.rules()[1].rule;
        assert_eq!(auto_rule.name.as_deref(), Some("auto-classifier"));
        assert_eq!(auto_rule.event, HookEvent::PermissionRequest);
        assert_eq!(auto_rule.session_modes, vec![SessionMode::Auto]);
        assert!(auto_rule.mutating_only);
        assert_eq!(auto_rule.on_error, GuardErrorPolicy::Ask);
        assert_eq!(auto_rule.profile.as_deref(), Some("fast"));
        assert_eq!(auto_rule.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(
            auto_rule.max_tokens,
            Some(DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS)
        );
        assert_eq!(
            auto_rule.timeout_ms,
            Some(DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS)
        );

        let subs = compiled.subscriptions();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].event, HookEvent::PermissionRequest);
        assert_eq!(subs[0].matchers, Vec::<String>::new());

        let invalid_on_error = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "bad-ask"
            event = "Stop"
            on_error = "ask"
            prompt = "Check."
        "#})
        .expect_err("ask on_error on non-PermissionRequest should fail");
        assert!(invalid_on_error.to_string().contains("PermissionRequest"));

        let conflict = GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            enabled = true
            profile = "fast"
            model = "small-model"
        "#})
        .expect_err("both profile and model should fail");
        assert!(
            conflict
                .to_string()
                .contains("cannot specify both `profile` and `model`")
        );
    }

    #[test]
    fn has_permission_classifier_requires_auto_mode_coverage() {
        let manual_only = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "manual-only-perm"
            event = "PermissionRequest"
            session_modes = ["manual"]
            prompt = "Check manual permissions."
        "#})
        .expect("valid config")
        .compile()
        .expect("compile");
        assert!(!manual_only.has_permission_classifier());

        let auto_scoped = GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "auto-perm"
            event = "PermissionRequest"
            session_modes = ["auto"]
            prompt = "Check auto permissions."
        "#})
        .expect("valid config")
        .compile()
        .expect("compile");
        assert!(auto_scoped.has_permission_classifier());
    }

    #[test]
    fn auto_classifier_validates_settings_even_when_disabled() {
        let cases = [
            (
                "conflict_profile_and_model",
                indoc! {r#"
                    [auto_classifier]
                    enabled = false
                    profile = "fast"
                    model = "small-model"
                "#},
                "cannot specify both `profile` and `model`",
            ),
            (
                "zero_max_tokens",
                indoc! {"
                    [auto_classifier]
                    enabled = false
                    max_tokens = 0
                "},
                "max_tokens must be at least 1",
            ),
            (
                "zero_timeout_ms",
                indoc! {"
                    [auto_classifier]
                    enabled = false
                    timeout_ms = 0
                "},
                "timeout_ms must be at least 1",
            ),
        ];

        for (label, toml, expected) in cases {
            let err = GuardConfig::from_toml_str(toml).expect_err(label);
            assert!(
                err.to_string().contains(expected),
                "case `{label}`: expected `{expected}`, got `{err}`"
            );
        }
    }
}
