//! Deterministic MCP tool-name permission evaluation for `[mcp]` (`<server>__<tool>`).

use globset::{GlobBuilder, GlobMatcher};
use ox_protocol::plugin::{HookSpecificOutput, PermissionDecision, PluginHookResult, SessionMode};

use crate::config::McpConfig;

/// Deterministic decision returned by [`CompiledMcp::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpDecision {
    /// Tool name matched a `deny` pattern and is hard-denied.
    Deny {
        /// Human-readable reason naming the matched deny pattern.
        reason: String,
    },
    /// Tool name matched an `ask` pattern and requires explicit confirmation.
    Ask {
        /// Human-readable reason naming the matched ask pattern.
        reason: String,
    },
    /// Tool name matched an `allow` pattern and no `deny` or `ask` pattern.
    Allow {
        /// Human-readable reason naming the matched allow pattern.
        reason: String,
    },
}

impl McpDecision {
    /// Converts this decision into a [`PluginHookResult`] for `hook/invoke`.
    #[must_use]
    pub fn into_hook_result(self) -> PluginHookResult {
        let (decision, reason) = match self {
            Self::Deny { reason } => (PermissionDecision::Deny, reason),
            Self::Ask { reason } => (PermissionDecision::Ask, reason),
            Self::Allow { reason } => (PermissionDecision::Allow, reason),
        };
        PluginHookResult {
            block: false,
            reason: None,
            system_message: None,
            hook_specific_output: Some(HookSpecificOutput {
                permission_decision: Some(decision),
                permission_decision_reason: Some(reason),
                ..HookSpecificOutput::default()
            }),
        }
    }
}

/// Returns `true` when `tool_name` uses the qualified MCP `<server>__<tool>` format.
#[must_use]
pub(crate) fn is_mcp_tool_name(tool_name: &str) -> bool {
    tool_name
        .split_once("__")
        .is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// Normalizes `<server>:<tool>` shorthand into the runtime `<server>__<tool>` form when the
/// pattern does not already contain `__`.
#[must_use]
pub(crate) fn normalize_mcp_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    if !trimmed.contains("__")
        && let Some((server, tool)) = trimmed.split_once(':')
    {
        return format!("{server}__{tool}");
    }
    trimmed.to_owned()
}

#[derive(Debug, Clone)]
struct CompiledMcpPattern {
    raw: String,
    matcher: GlobMatcher,
}

impl CompiledMcpPattern {
    fn compile(pattern: &str) -> Option<Self> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return None;
        }
        let normalized = normalize_mcp_pattern(trimmed);
        let glob = GlobBuilder::new(&normalized)
            .literal_separator(false)
            .backslash_escape(true)
            .build()
            .ok()?;
        Some(Self {
            raw: trimmed.to_owned(),
            matcher: glob.compile_matcher(),
        })
    }

    fn is_match(&self, tool_name: &str) -> bool {
        self.matcher.is_match(tool_name)
    }
}

/// Validated, ready-to-evaluate `[mcp]` policy.
#[derive(Debug, Clone)]
pub struct CompiledMcp {
    session_modes: Vec<SessionMode>,
    allow: Vec<CompiledMcpPattern>,
    ask: Vec<CompiledMcpPattern>,
    deny: Vec<CompiledMcpPattern>,
}

impl CompiledMcp {
    /// Builds a compiled policy from a validated [`McpConfig`] when active.
    #[must_use]
    pub fn from_config(config: &McpConfig) -> Option<Self> {
        if !config.is_active() {
            return None;
        }
        Some(Self {
            session_modes: config.effective_session_modes(),
            allow: compile_patterns(&config.effective_allow()),
            ask: compile_patterns(&config.effective_ask()),
            deny: compile_patterns(&config.effective_deny()),
        })
    }

    /// Evaluates a `PermissionRequest` hook for an MCP tool against configured glob rules.
    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: Option<&str>,
        session_mode: Option<SessionMode>,
    ) -> Option<McpDecision> {
        let tool = tool_name?;
        if !is_mcp_tool_name(tool) {
            return None;
        }
        if !self.matches_session_mode(session_mode) {
            return None;
        }

        for pattern in &self.deny {
            if pattern.is_match(tool) {
                return Some(McpDecision::Deny {
                    reason: format!("tool matches [mcp] deny pattern `{}`", pattern.raw),
                });
            }
        }

        for pattern in &self.ask {
            if pattern.is_match(tool) {
                return Some(McpDecision::Ask {
                    reason: format!("tool matches [mcp] ask pattern `{}`", pattern.raw),
                });
            }
        }

        for pattern in &self.allow {
            if pattern.is_match(tool) {
                return Some(McpDecision::Allow {
                    reason: format!("tool matches [mcp] allow pattern `{}`", pattern.raw),
                });
            }
        }

        None
    }

    fn matches_session_mode(&self, session_mode: Option<SessionMode>) -> bool {
        self.session_modes.is_empty()
            || session_mode.is_some_and(|mode| self.session_modes.contains(&mode))
    }
}

fn compile_patterns(patterns: &[String]) -> Vec<CompiledMcpPattern> {
    patterns
        .iter()
        .filter_map(|pattern| CompiledMcpPattern::compile(pattern))
        .collect()
}

#[cfg(test)]
mod tests {
    use ox_protocol::plugin::{PermissionDecision, SessionMode};

    use super::{CompiledMcp, McpDecision};
    use crate::config::McpConfig;

    #[test]
    fn matches_qualified_and_colon_shorthand_mcp_patterns_with_precedence() {
        let policy = CompiledMcp::from_config(&McpConfig {
            allow: Some(vec![
                "github:*".to_owned(),
                "docs__search*".to_owned(),
                "mcp__github__*".to_owned(),
            ]),
            ask: Some(vec![
                "github:create_*".to_owned(),
                "github__merge_*".to_owned(),
            ]),
            deny: Some(vec![
                "github:delete_*".to_owned(),
                "github__create_repository".to_owned(),
            ]),
            ..McpConfig::default()
        })
        .expect("active policy");

        let eval = |tool: &str| policy.evaluate(Some(tool), Some(SessionMode::Auto));

        assert!(matches!(
            eval("github__list_issues"),
            Some(McpDecision::Allow { .. })
        ));
        assert!(matches!(
            eval("docs__search_pages"),
            Some(McpDecision::Allow { .. })
        ));
        assert!(matches!(
            eval("mcp__github__list_prs"),
            Some(McpDecision::Allow { .. })
        ));
        assert!(matches!(
            eval("github__create_issue"),
            Some(McpDecision::Ask { .. })
        ));
        assert!(matches!(
            eval("github__merge_pull_request"),
            Some(McpDecision::Ask { .. })
        ));

        let denied = eval("github__create_repository").expect("deny overrides ask and allow");
        assert!(matches!(denied, McpDecision::Deny { .. }));
        assert_eq!(
            denied
                .into_hook_result()
                .hook_specific_output
                .and_then(|out| out.permission_decision),
            Some(PermissionDecision::Deny)
        );
        assert!(matches!(
            eval("github__delete_branch"),
            Some(McpDecision::Deny { .. })
        ));
        assert_eq!(eval("slack__post_message"), None);
    }

    #[test]
    fn ignores_non_mcp_tools_and_respects_session_modes() {
        let policy = CompiledMcp::from_config(&McpConfig {
            session_modes: Some(vec![SessionMode::Auto]),
            allow: Some(vec!["*".to_owned()]),
            ..McpConfig::default()
        })
        .expect("active policy");

        for non_mcp in ["bash", "edit", "write", "read", "__leading", "trailing__"] {
            assert_eq!(
                policy.evaluate(Some(non_mcp), Some(SessionMode::Auto)),
                None,
                "non-MCP tool `{non_mcp}` must not match [mcp] wildcard"
            );
        }

        assert!(matches!(
            policy.evaluate(Some("github__list_issues"), Some(SessionMode::Auto)),
            Some(McpDecision::Allow { .. })
        ));
        assert_eq!(
            policy.evaluate(Some("github__list_issues"), Some(SessionMode::Manual)),
            None
        );
    }
}
