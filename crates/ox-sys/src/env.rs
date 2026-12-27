//! Environment variable parsing and CI detection helpers.

use std::env;

/// Standard environment variables set by common CI environments.
pub const CI_ENV_VARS: &[&str] = &[
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "JENKINS_URL",
    "CIRCLECI",
    "TF_BUILD",
];

/// Parses an environment variable string as a boolean flag.
///
/// Accepts `"1"`, `"true"`, `"yes"`, and `"on"` as `Some(true)`, and `""`, `"0"`, `"false"`,
/// `"no"`, and `"off"` as `Some(false)` (case-insensitive, surrounding ASCII whitespace ignored).
/// Returns `None` for unrecognized values.
#[must_use]
pub fn parse_env_bool(value: &str) -> Option<bool> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else {
        None
    }
}

/// Returns `true` when environment variable `name` is set and not explicitly disabled.
///
/// Unset variables and values parsed as `false` by [`parse_env_bool`] (`""`, `"0"`, `"false"`,
/// `"no"`, `"off"`) return `false`; `"1"`, `"true"`, `"yes"`, `"on"`, and any other non-empty
/// value return `true`.
#[must_use]
pub fn env_flag_enabled(name: &str) -> bool {
    env_flag_enabled_from(name, |var| env::var(var).ok())
}

/// Deterministic counterpart to [`env_flag_enabled`] using an injected lookup function.
#[must_use]
pub fn env_flag_enabled_from(name: &str, lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(name).is_some_and(|raw| parse_env_bool(&raw).unwrap_or(true))
}

/// Returns `true` when any variable in [`CI_ENV_VARS`] is enabled in the process environment.
#[must_use]
pub fn is_ci() -> bool {
    is_ci_from(|var| env::var(var).ok())
}

/// Deterministic counterpart to [`is_ci`] using an injected lookup function.
#[must_use]
pub fn is_ci_from(lookup: impl Fn(&str) -> Option<String>) -> bool {
    CI_ENV_VARS
        .iter()
        .any(|var| env_flag_enabled_from(var, &lookup))
}

#[cfg(test)]
mod tests {
    use super::{CI_ENV_VARS, env_flag_enabled_from, is_ci_from, parse_env_bool};

    #[test]
    fn parse_env_bool_handles_truthy_falsy_and_unknown_values() {
        let cases: &[(&str, Option<bool>)] = &[
            ("1", Some(true)),
            ("true", Some(true)),
            ("TRUE", Some(true)),
            (" yes ", Some(true)),
            ("On", Some(true)),
            ("", Some(false)),
            ("   ", Some(false)),
            ("0", Some(false)),
            ("false", Some(false)),
            ("FALSE", Some(false)),
            ("no", Some(false)),
            ("OFF", Some(false)),
            ("maybe", None),
            ("https://ci.example.com/", None),
        ];

        for (input, expected) in cases {
            assert_eq!(parse_env_bool(input), *expected, "input={input:?}");
        }
    }

    #[test]
    fn env_flag_enabled_from_treats_unset_and_falsy_as_false_and_non_empty_as_true() {
        let cases: &[(Option<&str>, bool)] = &[
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("off"), false),
            (Some("1"), true),
            (Some("true"), true),
            (Some("yes"), true),
            (Some("on"), true),
            (Some("custom-non-empty"), true),
        ];

        for (value, expected) in cases {
            let actual = env_flag_enabled_from("OX_NO_DAEMON", |name| {
                (name == "OX_NO_DAEMON")
                    .then_some(*value)
                    .flatten()
                    .map(str::to_owned)
            });
            assert_eq!(actual, *expected, "value={value:?}");
        }
    }

    #[test]
    fn is_ci_from_detects_standard_ci_variables_and_ignores_explicit_false() {
        assert!(!is_ci_from(|_| None));
        assert!(!is_ci_from(
            |name| (name == "CI").then(|| "false".to_owned())
        ));
        assert!(!is_ci_from(|name| (name == "CI").then(|| "0".to_owned())));

        for var in CI_ENV_VARS {
            let value = if *var == "JENKINS_URL" {
                "https://jenkins.example.com/"
            } else {
                "true"
            };
            assert!(
                is_ci_from(|name| (name == *var).then(|| value.to_owned())),
                "expected {var}={value} to be detected as CI"
            );
        }
    }
}
