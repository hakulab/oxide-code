//! Deterministic MCP tool-name permission evaluation for `[mcp]` (`<server>__<tool>`).

use globset::GlobMatcher;
use ox_protocol::plugin::SessionMode;

use crate::config::{McpConfig, PolicyDecision, compile_flat_glob, matches_session_mode};

/// Deterministic decision returned by [`CompiledMcp::evaluate`].
pub type McpDecision = PolicyDecision;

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
        if !is_mcp_tool_name(tool) || !matches_session_mode(&self.session_modes, session_mode) {
            return None;
        }

        for pattern in &self.deny {
            if pattern.is_match(tool) {
                let raw = &pattern.raw;
                return Some(PolicyDecision::Deny {
                    reason: format!("tool matches [mcp] deny pattern `{raw}`"),
                });
            }
        }

        for pattern in &self.ask {
            if pattern.is_match(tool) {
                let raw = &pattern.raw;
                return Some(PolicyDecision::Ask {
                    reason: format!("tool matches [mcp] ask pattern `{raw}`"),
                });
            }
        }

        for pattern in &self.allow {
            if pattern.is_match(tool) {
                let raw = &pattern.raw;
                return Some(PolicyDecision::Allow {
                    reason: format!("tool matches [mcp] allow pattern `{raw}`"),
                });
            }
        }

        None
    }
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
        let matcher = compile_flat_glob(&normalized).ok()?;
        Some(Self {
            raw: trimmed.to_owned(),
            matcher,
        })
    }

    fn is_match(&self, tool_name: &str) -> bool {
        self.matcher.is_match(tool_name)
    }
}

fn compile_patterns(patterns: &[String]) -> Vec<CompiledMcpPattern> {
    patterns
        .iter()
        .filter_map(|pattern| CompiledMcpPattern::compile(pattern))
        .collect()
}

fn is_mcp_tool_name(tool_name: &str) -> bool {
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

        let cases = [
            (
                "github__list_issues",
                Some(McpDecision::Allow {
                    reason: "tool matches [mcp] allow pattern `github:*`".to_owned(),
                }),
            ),
            (
                "docs__search_pages",
                Some(McpDecision::Allow {
                    reason: "tool matches [mcp] allow pattern `docs__search*`".to_owned(),
                }),
            ),
            (
                "mcp__github__list_prs",
                Some(McpDecision::Allow {
                    reason: "tool matches [mcp] allow pattern `mcp__github__*`".to_owned(),
                }),
            ),
            (
                "github__create_issue",
                Some(McpDecision::Ask {
                    reason: "tool matches [mcp] ask pattern `github:create_*`".to_owned(),
                }),
            ),
            (
                "github__merge_pull_request",
                Some(McpDecision::Ask {
                    reason: "tool matches [mcp] ask pattern `github__merge_*`".to_owned(),
                }),
            ),
            (
                "github__create_repository",
                Some(McpDecision::Deny {
                    reason: "tool matches [mcp] deny pattern `github__create_repository`"
                        .to_owned(),
                }),
            ),
            (
                "github__delete_branch",
                Some(McpDecision::Deny {
                    reason: "tool matches [mcp] deny pattern `github:delete_*`".to_owned(),
                }),
            ),
            ("slack__post_message", None),
        ];

        for (tool, expected) in cases {
            assert_eq!(
                policy.evaluate(Some(tool), Some(SessionMode::Auto)),
                expected,
                "tool `{tool}`"
            );
        }

        let denied = policy
            .evaluate(Some("github__create_repository"), Some(SessionMode::Auto))
            .expect("deny decision");
        assert_eq!(
            denied
                .into_hook_result()
                .hook_specific_output
                .and_then(|out| out.permission_decision),
            Some(PermissionDecision::Deny)
        );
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
