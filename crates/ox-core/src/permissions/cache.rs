//! Ephemeral per-session interactive permission cache and fail-closed rule classifier.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use serde_json::Value;

use crate::hooks::PermissionDecision;
use crate::permissions::PermissionRequest;
use crate::tools::EXIT_PLAN_MODE_TOOL_NAME;

const RESERVED_WORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "select", "function", "in", "time", "coproc", "!", "[[", "]]", "{", "}", "eval", "exec",
    "source", ".",
];

const FAIL_CLOSED_COMMANDS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "ksh", "csh", "tcsh", "ash", "pwsh", "env", "sudo",
    "doas", "su", "xargs", "eval", "exec", "source", ".", "command", "builtin", "nohup", "timeout",
    "nice", "ionice", "setsid", "stdbuf", "watch", "ssh", "strace", "ltrace", "chrt", "taskset",
    "parallel", "find", "awk", "gawk", "mawk", "nawk", "perl", "ruby", "php", "lua",
];

const TWO_TOKEN_REQUIRED_PREFIXES: &[&str] = &[
    "git",
    "nix",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "docker",
    "kubectl",
    "gh",
    "rustup",
    "python",
    "python3",
    "node",
    "uv",
    "pip",
    "make",
    "just",
    "systemctl",
    "brew",
    "apt",
    "apt-get",
];

/// Lifetime scope of an interactive user permission choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecisionScope {
    /// Applies only to the single pending tool invocation.
    Once,
    /// Applies to matching invocations for the remainder of the active session.
    Session,
}

/// Normalized rule key stored in [`SessionPermissionCache`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PermissionRuleKey {
    /// Matches a non-`bash` tool by name.
    Tool(String),
    /// Matches a `bash` command segment by its leading token prefix.
    BashPrefix(Vec<String>),
}

impl PermissionRuleKey {
    /// Formats the rule key for display in permission prompts.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Tool(name) => name.clone(),
            Self::BashPrefix(tokens) => {
                let joined = tokens.join(" ");
                format!("bash: {joined}")
            }
        }
    }
}

/// Cacheability classification for a [`PermissionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionCacheTarget {
    /// Request can be cached under one or more normalized rule keys.
    Rules(Vec<PermissionRuleKey>),
    /// Request is too dynamic or sensitive to cache for the session.
    Uncacheable,
}

impl PermissionCacheTarget {
    /// Returns `true` when the request may be stored in [`SessionPermissionCache`].
    #[must_use]
    pub const fn is_cacheable(&self) -> bool {
        matches!(self, Self::Rules(rules) if !rules.is_empty())
    }

    /// Formats a concise human-readable summary of the cached rule keys, if cacheable.
    #[must_use]
    pub fn display_summary(&self) -> Option<String> {
        match self {
            Self::Rules(rules) if !rules.is_empty() => Some(
                rules
                    .iter()
                    .map(PermissionRuleKey::display_label)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            _ => None,
        }
    }
}

/// Classifies `request` into cacheable [`PermissionRuleKey`]s or [`PermissionCacheTarget::Uncacheable`].
#[must_use]
pub fn classify_permission_target(request: &PermissionRequest<'_>) -> PermissionCacheTarget {
    let tool_name = request.tool_name.trim();
    if tool_name.is_empty() || tool_name == EXIT_PLAN_MODE_TOOL_NAME {
        return PermissionCacheTarget::Uncacheable;
    }

    if tool_name != "bash" {
        return PermissionCacheTarget::Rules(vec![PermissionRuleKey::Tool(tool_name.to_owned())]);
    }

    let Some(command) = request.arguments.get("command").and_then(Value::as_str) else {
        return PermissionCacheTarget::Uncacheable;
    };

    match extract_bash_rule_keys(command) {
        Some(keys) if !keys.is_empty() => PermissionCacheTarget::Rules(keys),
        _ => PermissionCacheTarget::Uncacheable,
    }
}

/// Ephemeral in-memory session cache of interactive allow / deny decisions.
#[derive(Debug, Default)]
pub struct SessionPermissionCache {
    rules: Mutex<HashMap<PermissionRuleKey, PermissionDecision>>,
}

impl SessionPermissionCache {
    /// Creates an empty [`SessionPermissionCache`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up a cached decision for `request`.
    ///
    /// Returns `Some(Deny)` if any rule key is denied, `Some(Allow)` if every rule key is allowed,
    /// and `None` otherwise (including for uncacheable requests).
    #[must_use]
    pub fn lookup(&self, request: &PermissionRequest<'_>) -> Option<PermissionDecision> {
        let PermissionCacheTarget::Rules(keys) = classify_permission_target(request) else {
            return None;
        };
        if keys.is_empty() {
            return None;
        }

        let guard = lock_unpoisoned(&self.rules);
        let mut all_allowed = true;
        for key in &keys {
            match guard.get(key) {
                Some(PermissionDecision::Deny) => return Some(PermissionDecision::Deny),
                Some(PermissionDecision::Allow) => {}
                Some(PermissionDecision::Ask) | None => all_allowed = false,
            }
        }
        all_allowed.then_some(PermissionDecision::Allow)
    }

    /// Records an `Allow` or `Deny` decision for `request`.
    ///
    /// Returns `false` and ignores the update for `Ask` decisions or uncacheable requests.
    /// For compound `Deny` decisions, preserves keys that were already `Allow` unless every key
    /// in the request was already `Allow`, in which case all keys are overwritten with `Deny`.
    pub fn record(&self, request: &PermissionRequest<'_>, decision: PermissionDecision) -> bool {
        if decision == PermissionDecision::Ask {
            return false;
        }
        let PermissionCacheTarget::Rules(keys) = classify_permission_target(request) else {
            return false;
        };
        if keys.is_empty() {
            return false;
        }

        let mut guard = lock_unpoisoned(&self.rules);
        match decision {
            PermissionDecision::Allow => {
                for key in keys {
                    guard.insert(key, PermissionDecision::Allow);
                }
                true
            }

            PermissionDecision::Deny => {
                let not_allowed: Vec<PermissionRuleKey> = keys
                    .iter()
                    .filter(|key| guard.get(*key) != Some(&PermissionDecision::Allow))
                    .cloned()
                    .collect();
                let targets = if not_allowed.is_empty() {
                    keys
                } else {
                    not_allowed
                };
                for key in targets {
                    guard.insert(key, PermissionDecision::Deny);
                }
                true
            }

            PermissionDecision::Ask => false,
        }
    }

    /// Removes all cached session rules.
    pub fn clear(&self) {
        lock_unpoisoned(&self.rules).clear();
    }

    /// Returns the number of cached rule keys.
    #[must_use]
    pub fn len(&self) -> usize {
        lock_unpoisoned(&self.rules).len()
    }

    /// Returns `true` when no session rules are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock_unpoisoned(&self.rules).is_empty()
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn extract_bash_rule_keys(cmd: &str) -> Option<Vec<PermissionRuleKey>> {
    let segments = split_plain_bash_segments(cmd)?;
    if segments.is_empty() {
        return None;
    }

    let mut keys = Vec::with_capacity(segments.len());
    for argv in segments {
        let key = classify_bash_segment(&argv)?;
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Some(keys)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    None,
    Single,
    Double,
}

fn split_plain_bash_segments(cmd: &str) -> Option<Vec<Vec<String>>> {
    if cmd.is_empty() || cmd.contains(['\n', '\r', '\0']) {
        return None;
    }

    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current_argv: Vec<String> = Vec::new();
    let mut current_token = String::new();
    let mut in_token = false;
    let mut quote = QuoteState::None;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                } else if ch.is_control() {
                    return None;
                } else {
                    current_token.push(ch);
                }
            }

            QuoteState::Double => match ch {
                '"' => quote = QuoteState::None,
                '$' | '`' | '\\' => return None,
                ch if ch.is_control() => return None,
                _ => current_token.push(ch),
            },

            QuoteState::None => match ch {
                '\'' => {
                    quote = QuoteState::Single;
                    in_token = true;
                }

                '"' => {
                    quote = QuoteState::Double;
                    in_token = true;
                }

                '$' | '`' | '\\' | '<' | '>' | '(' | ')' | '{' | '}' => return None,

                '#' if !in_token => return None,

                ' ' | '\t' => {
                    if in_token {
                        current_argv.push(std::mem::take(&mut current_token));
                        in_token = false;
                    }
                }

                ch if ch.is_whitespace() || ch.is_control() => return None,

                ';' => {
                    finish_segment(
                        &mut segments,
                        &mut current_argv,
                        &mut current_token,
                        &mut in_token,
                    )?;
                }

                '|' => {
                    if chars.peek() == Some(&'|') {
                        _ = chars.next();
                    }
                    finish_segment(
                        &mut segments,
                        &mut current_argv,
                        &mut current_token,
                        &mut in_token,
                    )?;
                }

                '&' => {
                    if chars.peek() == Some(&'&') {
                        _ = chars.next();
                        finish_segment(
                            &mut segments,
                            &mut current_argv,
                            &mut current_token,
                            &mut in_token,
                        )?;
                    } else {
                        return None;
                    }
                }

                _ => {
                    current_token.push(ch);
                    in_token = true;
                }
            },
        }
    }

    if quote != QuoteState::None {
        return None;
    }

    finish_segment(
        &mut segments,
        &mut current_argv,
        &mut current_token,
        &mut in_token,
    )?;
    Some(segments)
}

fn finish_segment(
    segments: &mut Vec<Vec<String>>,
    current_argv: &mut Vec<String>,
    current_token: &mut String,
    in_token: &mut bool,
) -> Option<()> {
    if *in_token {
        current_argv.push(std::mem::take(current_token));
        *in_token = false;
    }
    if current_argv.is_empty() {
        return None;
    }
    segments.push(std::mem::take(current_argv));
    Some(())
}

fn classify_bash_segment(argv: &[String]) -> Option<PermissionRuleKey> {
    let first = argv.first()?;
    if first.is_empty() || first.contains('=') || RESERVED_WORDS.contains(&first.as_str()) {
        return None;
    }

    let basename = if first == "." {
        "."
    } else {
        if first.ends_with('/') {
            return None;
        }
        Path::new(first).file_name()?.to_str()?
    };
    if basename.is_empty() || FAIL_CLOSED_COMMANDS.contains(&basename) {
        return None;
    }

    if TWO_TOKEN_REQUIRED_PREFIXES.contains(&basename) {
        let second = argv.get(1)?;
        if second.is_empty() || second.starts_with('-') {
            return None;
        }
        Some(PermissionRuleKey::BashPrefix(vec![
            first.clone(),
            second.clone(),
        ]))
    } else {
        Some(PermissionRuleKey::BashPrefix(vec![first.clone()]))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        PermissionCacheTarget, PermissionRuleKey, SessionPermissionCache,
        classify_permission_target,
    };
    use crate::hooks::PermissionDecision;
    use crate::permissions::PermissionRequest;

    #[test]
    fn classify_non_bash_and_special_tools() {
        let args = json!({ "path": "src/lib.rs" });

        assert_eq!(
            classify_permission_target(&PermissionRequest::new("write", &args)),
            PermissionCacheTarget::Rules(vec![PermissionRuleKey::Tool("write".into())])
        );
        assert_eq!(
            classify_permission_target(&PermissionRequest::new("exit_plan_mode", &args)),
            PermissionCacheTarget::Uncacheable
        );
        assert_eq!(
            classify_permission_target(&PermissionRequest::new("   ", &args)),
            PermissionCacheTarget::Uncacheable
        );
        assert_eq!(
            classify_permission_target(&PermissionRequest::new("bash", &json!({}))),
            PermissionCacheTarget::Uncacheable
        );
    }

    #[test]
    fn classify_bash_cacheable_commands() {
        let cases: &[(&str, &[&[&str]], &str)] = &[
            ("ls -la", &[&["ls"]], "bash: ls"),
            (
                "cargo test --workspace",
                &[&["cargo", "test"]],
                "bash: cargo test",
            ),
            (
                "/usr/bin/git status -s",
                &[&["/usr/bin/git", "status"]],
                "bash: /usr/bin/git status",
            ),
            (
                "echo 'hello $USER `id` \\n' && rg foo src/",
                &[&["echo"], &["rg"]],
                "bash: echo, bash: rg",
            ),
            (
                "cargo fmt && cargo clippy || cargo test; cargo fmt",
                &[&["cargo", "fmt"], &["cargo", "clippy"], &["cargo", "test"]],
                "bash: cargo fmt, bash: cargo clippy, bash: cargo test",
            ),
            (
                r#"rg "hello world" src | wc -l"#,
                &[&["rg"], &["wc"]],
                "bash: rg, bash: wc",
            ),
            ("echo foo#bar", &[&["echo"]], "bash: echo"),
        ];

        for &(cmd, expected_prefixes, expected_summary) in cases {
            let expected = PermissionCacheTarget::Rules(
                expected_prefixes
                    .iter()
                    .map(|tokens| {
                        PermissionRuleKey::BashPrefix(
                            tokens.iter().map(|t| (*t).to_owned()).collect(),
                        )
                    })
                    .collect(),
            );
            let actual = bash_target(cmd);
            assert_eq!(actual, expected, "classification mismatch for `{cmd}`");
            assert!(actual.is_cacheable(), "expected `{cmd}` to be cacheable");
            assert_eq!(
                actual.display_summary().as_deref(),
                Some(expected_summary),
                "display summary mismatch for `{cmd}`"
            );
        }
    }

    #[test]
    fn classify_bash_fails_closed_on_unsafe_or_ambiguous_syntax() {
        let uncacheable = [
            "",
            "   ",
            "ls &&",
            "&& ls",
            "ls ;",
            "ls | | wc",
            "ls\npwd",
            "ls\rpwd",
            "ls\0pwd",
            "echo 'unclosed",
            r#"echo "unclosed"#,
            "echo $HOME",
            r#"echo "$HOME""#,
            "echo `whoami`",
            r#"echo "`whoami`""#,
            r"echo a\ b",
            r#"echo "a\"b""#,
            "echo hi > out.txt",
            "cat < in.txt",
            "(ls)",
            "{ ls; }",
            "sleep 1 &",
            "# comment",
            "ls && # comment",
            "FOO=1 cargo test",
            "if true; then ls; fi",
            "for x in a b; do echo x; done",
            "eval ls",
            "exec ls",
            "source env.sh",
            ". env.sh",
            "sh -c 'ls'",
            "/bin/bash -c 'ls'",
            "env ls",
            "sudo ls",
            "xargs rm",
            "command -v cargo",
            "builtin echo hi",
            "nohup ls",
            "timeout 5 ls",
            "nice ls",
            "ionice -c 3 ls",
            "setsid ls",
            "stdbuf -oL ls",
            "watch ls",
            "ssh example.com ls",
            "strace ls",
            "ltrace ls",
            "chrt -r 1 ls",
            "taskset -c 0 ls",
            "parallel echo ::: a b",
            "find . -name '*.rs'",
            "awk '{print $1}' file.txt",
            "gawk '{print $1}' file.txt",
            "mawk '{print $1}' file.txt",
            "nawk '{print $1}' file.txt",
            "perl -e 'print 1'",
            "ruby -e 'puts 1'",
            "php -r 'echo 1;'",
            "lua -e 'print(1)'",
            "ls\u{00A0}-la",
            "ls\u{000B}-la",
            "ls\u{000C}-la",
            "echo 'a\u{0007}b'",
            "git",
            "git --version",
            "cargo -V",
            "python -c 'print(1)'",
            "'' ls",
            "/usr/bin/ ls",
        ];

        for cmd in uncacheable {
            let target = bash_target(cmd);
            assert_eq!(
                target,
                PermissionCacheTarget::Uncacheable,
                "expected `{cmd}` to fail closed as Uncacheable"
            );
            assert!(!target.is_cacheable());
            assert_eq!(target.display_summary(), None);
        }
    }

    #[test]
    fn session_cache_lookup_and_record_semantics() {
        let cache = SessionPermissionCache::new();
        assert!(cache.is_empty());

        let cargo_test_args = json!({ "command": "cargo test --lib" });
        let cargo_test_req = PermissionRequest::new("bash", &cargo_test_args);
        let rm_args = json!({ "command": "rm -rf /tmp/demo" });
        let rm_req = PermissionRequest::new("bash", &rm_args);
        let compound_args = json!({ "command": "cargo test && rm -rf /tmp/demo" });
        let compound_req = PermissionRequest::new("bash", &compound_args);
        let uncacheable_args = json!({ "command": "sh -c 'echo hi'" });
        let uncacheable_req = PermissionRequest::new("bash", &uncacheable_args);

        assert!(!cache.record(&cargo_test_req, PermissionDecision::Ask));
        assert!(!cache.record(&uncacheable_req, PermissionDecision::Allow));
        assert!(cache.is_empty());

        assert!(cache.record(&cargo_test_req, PermissionDecision::Allow));
        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache.lookup(&cargo_test_req),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(cache.lookup(&compound_req), None);

        assert!(cache.record(&compound_req, PermissionDecision::Deny));
        assert_eq!(
            cache.lookup(&cargo_test_req),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(cache.lookup(&rm_req), Some(PermissionDecision::Deny));
        assert_eq!(cache.lookup(&compound_req), Some(PermissionDecision::Deny));

        assert!(cache.record(&cargo_test_req, PermissionDecision::Deny));
        assert_eq!(
            cache.lookup(&cargo_test_req),
            Some(PermissionDecision::Deny)
        );

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.lookup(&cargo_test_req), None);
    }

    fn bash_target(command: &str) -> PermissionCacheTarget {
        let args = json!({ "command": command });
        classify_permission_target(&PermissionRequest::new("bash", &args))
    }
}
