//! Statusline configuration forwarded to `ox-plugin-statusline` or a custom command.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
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
    pub fn from_toml_table(table: toml::Table) -> Result<Self, toml::de::Error> {
        toml::Value::Table(table).try_into()
    }

    #[must_use]
    pub fn with_command(command: Vec<String>) -> Self {
        Self {
            command: Some(command),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Returns `true` when the active statusline configuration may read `today_cost_usd`.
    #[must_use]
    pub fn needs_today_cost(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if self.command.is_some() {
            return true;
        }
        self.options
            .get("cost")
            .and_then(|cost| cost.get("mode"))
            .and_then(Value::as_str)
            .is_some_and(|mode| matches!(mode, "today" | "session_and_today"))
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde_json::json;

    use super::StatusLineConfig;

    #[test]
    fn empty_config_matches_default_and_rejects_invalid_enabled() {
        let cfg = StatusLineConfig::default();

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
            command = ["ox-statusline", "--compact"]
            style = "powerline"
            left = ["model", "context", { command = ["git", "branch", "--show-current"] }]
            right = ["expanded", "status"]

            [context_thresholds]
            warn_pct = 60
            error_pct = 85
        "#};
        let cfg: StatusLineConfig = toml::from_str(raw).expect("parse statusline config");
        assert!(cfg.enabled);
        assert_eq!(
            cfg.command,
            Some(vec!["ox-statusline".into(), "--compact".into()])
        );
        assert_eq!(cfg.options.get("style"), Some(&json!("powerline")));
        assert_eq!(
            cfg.options.get("context_thresholds"),
            Some(&json!({ "warn_pct": 60, "error_pct": 85 }))
        );
    }

    #[test]
    fn needs_today_cost_tracks_enabled_command_and_cost_mode() {
        assert!(!StatusLineConfig::default().needs_today_cost());
        assert!(!StatusLineConfig::disabled().needs_today_cost());
        assert!(StatusLineConfig::with_command(vec!["echo".into()]).needs_today_cost());

        let disabled_cmd = StatusLineConfig {
            enabled: false,
            command: Some(vec!["echo".into()]),
            options: std::collections::BTreeMap::new(),
        };
        assert!(!disabled_cmd.needs_today_cost());

        let session_cfg: StatusLineConfig = toml::from_str(indoc! {r#"
            [cost]
            mode = "session"
        "#})
        .expect("parse session cost mode");
        assert!(!session_cfg.needs_today_cost());

        let today_cfg: StatusLineConfig = toml::from_str(indoc! {r#"
            [cost]
            mode = "today"
        "#})
        .expect("parse today cost mode");
        assert!(today_cfg.needs_today_cost());

        let both_cfg: StatusLineConfig = toml::from_str(indoc! {r#"
            [cost]
            mode = "session_and_today"
        "#})
        .expect("parse session_and_today cost mode");
        assert!(both_cfg.needs_today_cost());
    }
}
