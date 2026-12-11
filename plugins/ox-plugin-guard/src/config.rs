//! Declarative TOML guard rule configuration, validation, matching, and subscription aggregation.

use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use globset::Glob;
use ox_protocol::plugin::{HookErrorPolicy, HookEvent, PluginHookSubscription, ReasoningEffort};
use serde::{Deserialize, Serialize};

/// Default turn cap for [`GuardKind::Agent`] rules when `max_turns` is omitted.
pub const DEFAULT_AGENT_MAX_TURNS: usize = 5;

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
pub struct GuardRule {
    /// Optional human-readable identifier used in diagnostics and error messages.
    pub name: Option<String>,
    /// Lifecycle event that triggers this rule.
    pub event: HookEvent,
    /// Evaluation strategy (`prompt` or `agent`, defaults to `prompt`).
    #[serde(default)]
    pub kind: GuardKind,
    /// Optional tool name filters (exact names or `globset` globs). Empty or `"*"` matches all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
    /// Failure handling policy (`allow` or `block`, defaults to `allow`).
    #[serde(default)]
    pub on_error: HookErrorPolicy,
    /// Prompt template rendered with `{{field}}` placeholders from `HookInput`.
    pub prompt: String,
    /// Optional system prompt override (supports `{{field}}` placeholders).
    pub system: Option<String>,
    /// Optional named model profile resolved from host `[profiles]`.
    pub profile: Option<String>,
    /// Optional model key or wire model identifier override.
    pub model: Option<String>,
    /// Optional reasoning effort override.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output token limit (honored by `prompt` rules).
    pub max_tokens: Option<u32>,
    /// Optional tool allowlist (honored by `agent` rules).
    pub allowed_tools: Option<Vec<String>>,
    /// Optional turn cap (honored by `agent` rules, defaults to [`DEFAULT_AGENT_MAX_TURNS`]).
    pub max_turns: Option<usize>,
    /// Optional per-rule timeout in milliseconds (`None` or `0` leaves execution unbounded).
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

    /// Returns `true` when this rule applies to `event` and optional `tool_name`.
    pub fn matches(&self, event: HookEvent, tool_name: Option<&str>) -> bool {
        self.event == event && matches_tool_matchers(&self.matchers, tool_name)
    }
}

/// Top-level configuration loaded from `guard.toml` or `[[plugins]].config`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardConfig {
    /// Ordered list of guard rules evaluated in declaration order.
    #[serde(default)]
    pub rules: Vec<GuardRule>,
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
            if rule.profile.is_some() && rule.model.is_some() {
                bail!("guard rule `{label}` cannot specify both `profile` and `model`");
            }
            for pattern in &rule.matchers {
                Glob::new(pattern).with_context(|| {
                    format!("guard rule `{label}` has invalid matcher glob `{pattern}`")
                })?;
            }
        }
        Ok(())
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
        for rule in &self.rules {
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

            if rule.on_error == HookErrorPolicy::Block {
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

fn matches_tool_matchers(matchers: &[String], tool_name: Option<&str>) -> bool {
    if matchers.is_empty() || matchers.iter().any(|pattern| pattern == "*") {
        return true;
    }
    let Some(name) = tool_name else {
        return false;
    };
    matchers.iter().any(|pattern| glob_matches(pattern, name))
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    Glob::new(pattern).is_ok_and(|glob| glob.compile_matcher().is_match(text))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_protocol::plugin::{HookErrorPolicy, HookEvent, ReasoningEffort};

    use super::{GuardConfig, GuardKind};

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
        assert_eq!(first.on_error, HookErrorPolicy::Block);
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
        assert_eq!(second.on_error, HookErrorPolicy::Allow);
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

        let cfg = GuardConfig::from_toml_str(toml).expect("valid config");
        let rule = &cfg.rules[0];

        assert!(rule.matches(HookEvent::PreToolUse, Some("write")));
        assert!(rule.matches(HookEvent::PreToolUse, Some("mcp__github__push")));
        assert!(!rule.matches(HookEvent::PreToolUse, Some("read")));
        assert!(!rule.matches(HookEvent::PreToolUse, None));
        assert!(!rule.matches(HookEvent::PostToolUse, Some("write")));
    }
}
