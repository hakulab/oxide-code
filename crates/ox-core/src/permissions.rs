//! Unified tool permission gate, JSON canonicalization, and allowlist types.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::ser::{SerializeMap as _, SerializeSeq as _};
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::agent::PermissionHandler;
use crate::hooks::{HookInput, HookRunner, PermissionDecision};
use crate::lock_unpoisoned;
use crate::state::StateStore;

/// Scope for a persisted tool permission allowlist entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PermissionScope {
    /// Applies only to the specified session identifier.
    Session(String),
    /// Applies to all sessions rooted at the canonicalized project directory.
    Project(PathBuf),
}

impl PermissionScope {
    /// Creates a [`PermissionScope::Project`] with `path` canonicalized when possible.
    #[must_use]
    pub fn project(path: impl AsRef<Path>) -> Self {
        Self::Project(canonicalize_project_path(path.as_ref()))
    }

    /// Returns a copy with any [`PermissionScope::Project`] path canonicalized.
    #[must_use]
    pub fn canonicalized(&self) -> Self {
        match self {
            Self::Session(id) => Self::Session(id.clone()),
            Self::Project(path) => Self::project(path),
        }
    }

    /// Returns the database discriminator string (`"session"` or `"project"`).
    #[must_use]
    pub const fn scope_type(&self) -> &'static str {
        match self {
            Self::Session(_) => "session",
            Self::Project(_) => "project",
        }
    }

    /// Returns the database key string for this scope.
    #[must_use]
    pub fn scope_key(&self) -> String {
        match self {
            Self::Session(id) => id.clone(),
            Self::Project(path) => path.to_string_lossy().into_owned(),
        }
    }

    /// Reconstructs a [`PermissionScope`] from stored database columns.
    #[must_use]
    pub fn from_parts(scope_type: &str, scope_key: &str) -> Option<Self> {
        match scope_type {
            "session" => Some(Self::Session(scope_key.to_owned())),
            "project" => Some(Self::Project(PathBuf::from(scope_key))),
            _ => None,
        }
    }
}

/// Canonicalizes a project directory path for stable allowlist matching.
#[must_use]
pub fn canonicalize_project_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Persisted allowlist rule stored in `state.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistEntry {
    /// SQLite row identifier.
    pub id: i64,
    /// Scope where this rule applies.
    pub scope: PermissionScope,
    /// Tool name matched by this rule.
    pub tool_name: String,
    /// Exact canonicalized JSON arguments, or `""` to allow any arguments for `tool_name`.
    pub arg_pattern: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at: i64,
}

/// Optional filters for listing or clearing [`AllowlistEntry`] records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowlistFilter {
    /// Restrict to a specific session or project scope.
    pub scope: Option<PermissionScope>,
    /// Restrict to a specific tool name.
    pub tool_name: Option<String>,
}

impl AllowlistFilter {
    /// Matches every persisted allowlist entry.
    #[must_use]
    pub fn all() -> Self {
        Self::default()
    }

    /// Restricts the filter to `scope`.
    #[must_use]
    pub fn with_scope(mut self, scope: PermissionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Restricts the filter to `tool_name`.
    #[must_use]
    pub fn with_tool_name(mut self, tool_name: impl Into<String>) -> Self {
        self.tool_name = Some(tool_name.into());
        self
    }
}

/// Shared in-memory `(tool_name, arg_pattern)` allowlist for ephemeral sessions.
pub type EphemeralAllowlist = Arc<Mutex<HashSet<(String, String)>>>;

/// Runtime inputs for [`evaluate_tool_permission`] and [`evaluate_permission_request`].
pub struct PermissionGateContext<'a> {
    /// Working directory for hook payloads and project-scoped allowlist lookups.
    pub cwd: &'a Path,
    /// Active session identifier, if any.
    pub session_id: Option<&'a str>,
    /// Lifecycle hook runner consulted for `PermissionRequest` hooks.
    pub hooks: &'a HookRunner,
    /// Optional shared SQLite state store backing persisted allowlist rules.
    pub state_store: Option<&'a Mutex<StateStore>>,
    /// Optional in-memory `(tool_name, arg_pattern)` allowlist for ephemeral sessions.
    pub ephemeral_session_allowlist: Option<&'a Mutex<HashSet<(String, String)>>>,
    /// Optional interactive or programmatic fallback permission handler.
    pub handler: Option<&'a dyn PermissionHandler>,
}

/// Result returned by [`evaluate_tool_permission`] and [`evaluate_permission_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionCheckOutcome {
    /// Final permission decision.
    pub decision: PermissionDecision,
    /// Optional human-readable reason for the decision.
    pub reason: Option<String>,
}

/// Serializes `value` into compact JSON with all nested object keys sorted deterministically.
#[must_use]
pub fn canonicalize_json(value: &Value) -> String {
    serde_json::to_string(&CanonicalValue::from_value(value)).unwrap_or_else(|_| value.to_string())
}

/// Evaluates whether `tool_name` with `arguments` may execute.
///
/// Precedence:
/// 1. `PermissionRequest` hooks (`Allow` allows, `Deny` always overrides any allowlist).
/// 2. If no hook rendered a decision and no handler opts into unspecified checks, allow.
/// 3. Granular session and project allowlists (exact canonical JSON or tool-wide `""`).
/// 4. Fallback [`PermissionHandler`], or [`PermissionDecision::Ask`] when none is attached.
pub async fn evaluate_tool_permission(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, tool_name, arguments, reason, true).await
}

/// Evaluates an explicit `host/ask_permission` request from a plugin.
///
/// Unlike [`evaluate_tool_permission`], an unmatched hook falls through to allowlists
/// and then consults the fallback handler (or returns [`PermissionDecision::Ask`]).
pub async fn evaluate_permission_request(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
) -> PermissionCheckOutcome {
    evaluate_permission_inner(ctx, tool_name, arguments, reason, false).await
}

/// Formats a consistent error message when a tool invocation is blocked by the permission gate.
#[must_use]
pub fn format_permission_denied(decision: PermissionDecision, reason: Option<&str>) -> String {
    let approval_required = decision == PermissionDecision::Ask;
    match (approval_required, reason) {
        (false, Some(r)) => format!("Permission denied: {r}"),
        (false, None) => "Permission denied".to_owned(),
        (true, Some(r)) => format!("Permission denied: approval required ({r})"),
        (true, None) => "Permission denied: approval required".to_owned(),
    }
}

async fn evaluate_permission_inner(
    ctx: &PermissionGateContext<'_>,
    tool_name: &str,
    arguments: &Value,
    reason: Option<&str>,
    allow_when_unspecified: bool,
) -> PermissionCheckOutcome {
    let hook_outcome = if ctx.hooks.is_empty() {
        None
    } else {
        let perm_input = HookInput::permission_request(
            ctx.cwd,
            tool_name,
            arguments.clone(),
            reason.map(str::to_owned),
        )
        .with_session_id(ctx.session_id.map(str::to_owned));
        ctx.hooks.evaluate_permission(&perm_input).await
    };

    let (hook_decision, hook_reason) = match hook_outcome {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match hook_decision {
        Some(PermissionDecision::Allow) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Allow,
                reason: hook_reason,
            };
        }

        Some(PermissionDecision::Deny) => {
            return PermissionCheckOutcome {
                decision: PermissionDecision::Deny,
                reason: hook_reason,
            };
        }

        Some(PermissionDecision::Ask) | None => {}
    }

    if allow_when_unspecified
        && hook_decision.is_none()
        && ctx.handler.is_none_or(|h| !h.handles_unspecified())
    {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    if is_allowlisted(ctx, tool_name, arguments) {
        return PermissionCheckOutcome {
            decision: PermissionDecision::Allow,
            reason: None,
        };
    }

    let effective_reason = hook_reason.as_deref().or(reason);
    match ctx.handler {
        Some(handler) => {
            let decision = handler.check(tool_name, arguments, effective_reason).await;
            PermissionCheckOutcome {
                decision,
                reason: None,
            }
        }

        None => PermissionCheckOutcome {
            decision: PermissionDecision::Ask,
            reason: effective_reason.map(str::to_owned),
        },
    }
}

fn is_allowlisted(ctx: &PermissionGateContext<'_>, tool_name: &str, arguments: &Value) -> bool {
    let canonical_args = canonicalize_json(arguments);

    if let Some(ephemeral) = ctx.ephemeral_session_allowlist {
        let guard = lock_unpoisoned(ephemeral);
        let exact_match = guard.iter().any(|(tool, pattern)| {
            tool == tool_name && (pattern.is_empty() || pattern == &canonical_args)
        });
        if exact_match {
            return true;
        }
    }

    if let Some(store) = ctx.state_store {
        let guard = lock_unpoisoned(store);
        match guard.is_tool_allowed(ctx.session_id, ctx.cwd, tool_name, &canonical_args) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    tool = tool_name,
                    error = %err,
                    "failed to query permission allowlist, failing closed"
                );
            }
        }
    }

    false
}

enum CanonicalValue<'a> {
    Null,
    Bool(bool),
    Number(&'a serde_json::Number),
    String(&'a str),
    Array(Vec<Self>),
    Object(BTreeMap<&'a str, Self>),
}

impl<'a> CanonicalValue<'a> {
    fn from_value(value: &'a Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => Self::Number(n),
            Value::String(s) => Self::String(s),
            Value::Array(items) => Self::Array(items.iter().map(Self::from_value).collect()),
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.as_str(), Self::from_value(v)))
                    .collect(),
            ),
        }
    }
}

impl Serialize for CanonicalValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => n.serialize(serializer),
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(map) => {
                let mut obj = serializer.serialize_map(Some(map.len()))?;
                for (k, v) in map {
                    obj.serialize_entry(k, v)?;
                }
                obj.end()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        PermissionGateContext, PermissionScope, canonicalize_json, evaluate_tool_permission,
    };
    use crate::agent::PermissionHandler;
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use crate::state::StateStore;

    struct CountingHandler {
        decision: PermissionDecision,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl PermissionHandler for CountingHandler {
        async fn check(
            &self,
            _tool_name: &str,
            _arguments: &Value,
            _reason: Option<&str>,
        ) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }

    fn permission_hook(decision: &str, reason: &str) -> HookRunner {
        let script = format!(
            r#"printf '{{"hookSpecificOutput":{{"permissionDecision":"{decision}","permissionDecisionReason":"{reason}"}}}}\n'"#
        );
        HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["bash".into()],
            command: vec!["sh".into(), "-c".into(), script],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }])
    }

    #[test]
    fn canonicalize_json_sorts_nested_object_keys_deterministically() {
        let a = json!({ "z": 1, "a": { "d": true, "b": [3, { "y": 2, "x": 1 }] } });
        let b = json!({ "a": { "b": [3, { "x": 1, "y": 2 }], "d": true }, "z": 1 });

        assert_eq!(canonicalize_json(&a), canonicalize_json(&b));
        assert_eq!(
            canonicalize_json(&a),
            r#"{"a":{"b":[3,{"x":1,"y":2}],"d":true},"z":1}"#
        );
    }

    #[tokio::test]
    async fn evaluate_tool_permission_deny_hook_overrides_persisted_and_ephemeral_allowlists() {
        let dir = TempDir::new().expect("create temp dir");
        let store = Mutex::new(StateStore::open_in_memory().expect("open state store"));
        let args = json!({ "command": "cargo test", "timeout": 30 });
        let reordered_args = json!({ "timeout": 30, "command": "cargo test" });
        let canonical = canonicalize_json(&args);

        store
            .lock()
            .expect("lock store")
            .add_permission_allowlist(&PermissionScope::project(dir.path()), "bash", &canonical)
            .expect("persist project allowlist");
        let ephemeral = Mutex::new(HashSet::from([("bash".to_owned(), canonical)]));
        let handler = CountingHandler {
            decision: PermissionDecision::Allow,
            calls: AtomicUsize::new(0),
        };

        let deny_hooks = permission_hook("deny", "forbidden by policy");
        let deny_ctx = PermissionGateContext {
            cwd: dir.path(),
            session_id: Some("session-1"),
            hooks: &deny_hooks,
            state_store: Some(&store),
            ephemeral_session_allowlist: Some(&ephemeral),
            handler: Some(&handler),
        };
        let denied = evaluate_tool_permission(&deny_ctx, "bash", &reordered_args, None).await;
        assert_eq!(denied.decision, PermissionDecision::Deny);
        assert_eq!(denied.reason.as_deref(), Some("forbidden by policy"));
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);

        let ask_hooks = permission_hook("ask", "confirm shell");
        let ask_ctx = PermissionGateContext {
            cwd: dir.path(),
            session_id: Some("session-1"),
            hooks: &ask_hooks,
            state_store: Some(&store),
            ephemeral_session_allowlist: None,
            handler: Some(&handler),
        };
        let allowed = evaluate_tool_permission(&ask_ctx, "bash", &reordered_args, None).await;
        assert_eq!(allowed.decision, PermissionDecision::Allow);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);

        let other_args = json!({ "command": "cargo test && rm -rf /", "timeout": 30 });
        let no_handler_ctx = PermissionGateContext {
            cwd: dir.path(),
            session_id: Some("session-1"),
            hooks: &ask_hooks,
            state_store: Some(&store),
            ephemeral_session_allowlist: None,
            handler: None,
        };
        let fail_closed =
            evaluate_tool_permission(&no_handler_ctx, "bash", &other_args, None).await;
        assert_eq!(fail_closed.decision, PermissionDecision::Ask);

        let prompted = evaluate_tool_permission(&ask_ctx, "bash", &other_args, None).await;
        assert_eq!(prompted.decision, PermissionDecision::Allow);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
    }
}
