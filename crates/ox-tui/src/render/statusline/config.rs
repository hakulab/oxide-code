//! Statusline configuration forwarded to `ox-plugin-statusline` or a custom command.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const fn default_true() -> bool {
    true
}

/// Configuration for the TUI statusline (`[statusline]` in `config.toml`).
///
/// When `enabled` is `false`, the statusline collapses to zero height. When `command` is set, its
/// stdout (with ANSI SGR styling) is rendered in one-shot mode. Otherwise, `options` are forwarded
/// verbatim to the bundled `ox-plugin-statusline` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    /// Whether the statusline is enabled (defaults to `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional one-shot external command replacement (`statusline.command`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Plugin-specific options forwarded verbatim to `ox-plugin-statusline`.
    #[serde(flatten, default)]
    pub options: BTreeMap<String, Value>,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            options: BTreeMap::new(),
        }
    }
}

impl StatusLineConfig {
    /// Deserializes a [`StatusLineConfig`] from a merged `[statusline]` TOML table.
    pub fn from_toml_table(table: toml::Table) -> Result<Self, toml::de::Error> {
        toml::Value::Table(table).try_into()
    }

    /// Creates a statusline configuration that replaces the bar with a one-shot external command.
    #[must_use]
    pub fn with_command(command: Vec<String>) -> Self {
        Self {
            command: Some(command),
            ..Self::default()
        }
    }

    /// Creates a disabled statusline configuration (`enabled = false`).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::StatusLineConfig;

    #[test]
    fn default_config_is_enabled_with_no_command_or_options() {
        let cfg = StatusLineConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.command, None);
        assert!(cfg.options.is_empty());

        let parsed: StatusLineConfig = toml::from_str("").expect("parse empty statusline config");
        assert_eq!(parsed, cfg);

        let from_table = StatusLineConfig::from_toml_table(toml::Table::new()).unwrap();
        assert_eq!(from_table, cfg);

        let invalid: toml::Table = toml::from_str(r#"enabled = "yes""#).unwrap();
        assert!(StatusLineConfig::from_toml_table(invalid).is_err());
    }

    #[test]
    fn statusline_config_parses_enabled_command_and_flattened_options() {
        let raw = indoc! {r#"
            enabled = true
            style = "powerline"
            left = ["model", "context", { command = ["git", "branch", "--show-current"] }]
            right = ["expanded", "status"]

            [context_thresholds]
            warn_pct = 60
            error_pct = 85
        "#};
        let cfg: StatusLineConfig = toml::from_str(raw).expect("parse statusline config");
        assert!(cfg.enabled);
        assert_eq!(cfg.command, None);
        assert_eq!(cfg.options.get("style"), Some(&json!("powerline")));
        assert_eq!(
            cfg.options.get("context_thresholds"),
            Some(&json!({ "warn_pct": 60, "error_pct": 85 }))
        );

        let serialized = serde_json::to_string(&cfg).expect("serialize statusline config");
        let reparsed: StatusLineConfig =
            serde_json::from_str(&serialized).expect("reparse statusline config");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn statusline_config_supports_disabled_and_command_modes() {
        let disabled: StatusLineConfig =
            toml::from_str("enabled = false").expect("parse disabled statusline config");
        assert_eq!(disabled, StatusLineConfig::disabled());

        let command: StatusLineConfig =
            toml::from_str(r#"command = ["sh", "-c", "echo hi"]"#).expect("parse command config");
        assert_eq!(
            command,
            StatusLineConfig::with_command(vec!["sh".into(), "-c".into(), "echo hi".into()])
        );
    }
}
