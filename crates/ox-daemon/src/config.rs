//! `[daemon]` configuration schema and TOML decoding.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use serde::de::{self, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Default idle shutdown timeout in seconds for auto-started daemons.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

/// Default timeout in seconds for parked permission and elicitation prompts when zero interactive
/// clients are attached (`0` waits indefinitely).
pub const DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS: u64 = 300;

const fn default_idle_timeout_secs() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

const fn default_detached_permission_timeout_secs() -> u64 {
    DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS
}

/// Controls whether CLI invocations automatically route through `ox daemon`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DaemonMode {
    /// Route normal local `ox` / `ox chat` and `ox run` invocations through the local daemon while
    /// staying standalone in CI, for `ox acp`, and when standalone-only per-invocation flags are
    /// passed.
    #[default]
    Auto,
    /// Always route through the local daemon unless `--no-daemon` or `OX_NO_DAEMON` is set.
    Enabled,
    /// Always run standalone unless `--daemon` (or `--detach` on `ox run`) is passed.
    Disabled,
}

impl DaemonMode {
    /// Returns `true` when this mode is [`Self::Auto`].
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }

    /// Returns the canonical string representation used in diagnostics and configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Enabled => "true",
            Self::Disabled => "false",
        }
    }
}

impl fmt::Display for DaemonMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for DaemonMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Enabled => serializer.serialize_bool(true),
            Self::Disabled => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for DaemonMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DaemonModeVisitor;

        impl Visitor<'_> for DaemonModeVisitor {
            type Value = DaemonMode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("\"auto\" or a boolean (true / false)")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    DaemonMode::Enabled
                } else {
                    DaemonMode::Disabled
                })
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "auto" {
                    Ok(DaemonMode::Auto)
                } else {
                    Err(E::invalid_value(Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(DaemonModeVisitor)
    }
}

/// Policy for permission and elicitation requests when zero interactive clients are attached.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetachedPermissionPolicyConfig {
    /// Park the prompt until an interactive client attaches or the timeout elapses, then fail
    /// closed.
    #[default]
    Park,
    /// Immediately deny permissions and cancel elicitations when detached.
    Deny,
}

/// Daemon configuration decoded from `[daemon]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Controls automatic routing through the local session host daemon (`"auto"`, `true`, or
    /// `false`). Defaults to `"auto"`.
    #[serde(default, skip_serializing_if = "DaemonMode::is_auto")]
    pub enabled: DaemonMode,
    /// Optional explicit Unix domain socket path overriding XDG discovery.
    pub socket_path: Option<PathBuf>,
    /// Idle timeout in seconds before an auto-started daemon exits with zero attached clients,
    /// zero live sessions, and zero active standing hooks.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Policy for permission and elicitation prompts when zero interactive clients are attached.
    #[serde(default)]
    pub detached_permission_policy: DetachedPermissionPolicyConfig,
    /// Timeout in seconds for parked detached prompts (`0` waits indefinitely).
    #[serde(default = "default_detached_permission_timeout_secs")]
    pub detached_permission_timeout_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            enabled: DaemonMode::Auto,
            socket_path: None,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            detached_permission_policy: DetachedPermissionPolicyConfig::default(),
            detached_permission_timeout_secs: DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS,
        }
    }
}

impl DaemonConfig {
    /// Decodes a [`DaemonConfig`] from the layered `[daemon]` TOML table.
    pub fn from_table(table: &toml::Table) -> anyhow::Result<Self> {
        if table.is_empty() {
            return Ok(Self::default());
        }
        toml::Value::Table(table.clone())
            .try_into()
            .context("invalid [daemon] configuration")
    }

    /// Returns the idle timeout as a [`Duration`].
    #[must_use]
    pub const fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }

    /// Converts the configured detached permission policy into the `ox-acp` runtime policy.
    #[cfg(feature = "server")]
    #[must_use]
    pub const fn to_acp_detached_policy(&self) -> ox_acp::DetachedPermissionPolicy {
        match self.detached_permission_policy {
            DetachedPermissionPolicyConfig::Park => {
                let timeout = if self.detached_permission_timeout_secs == 0 {
                    None
                } else {
                    Some(Duration::from_secs(self.detached_permission_timeout_secs))
                };
                ox_acp::DetachedPermissionPolicy::ParkWithTimeout(timeout)
            }
            DetachedPermissionPolicyConfig::Deny => ox_acp::DetachedPermissionPolicy::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "server")]
    use std::time::Duration;

    #[cfg(feature = "server")]
    use ox_acp::DetachedPermissionPolicy;

    #[cfg(feature = "server")]
    use super::{DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS, DetachedPermissionPolicyConfig};
    use super::{DaemonConfig, DaemonMode};

    #[test]
    fn from_table_defaults_to_auto_and_parses_all_modes() {
        let empty = toml::Table::new();
        let cfg = DaemonConfig::from_table(&empty).expect("empty table");
        assert_eq!(cfg.enabled, DaemonMode::Auto);

        let partial: toml::Table = toml::from_str("idle_timeout_secs = 60").expect("partial table");
        let cfg = DaemonConfig::from_table(&partial).expect("partial table");
        assert_eq!(cfg.enabled, DaemonMode::Auto);
        assert_eq!(cfg.idle_timeout_secs, 60);

        let cases = [
            (r#"enabled = "auto""#, DaemonMode::Auto),
            ("enabled = true", DaemonMode::Enabled),
            ("enabled = false", DaemonMode::Disabled),
        ];
        for (raw, expected) in cases {
            let table: toml::Table = toml::from_str(raw).expect("parse toml");
            let decoded = DaemonConfig::from_table(&table).expect("decode daemon config");
            assert_eq!(decoded.enabled, expected, "raw={raw}");
        }
    }

    #[test]
    fn from_table_rejects_invalid_enabled_values() {
        for raw in [r#"enabled = "yes""#, r#"enabled = "true""#, "enabled = 1"] {
            let table: toml::Table = toml::from_str(raw).expect("parse toml");
            assert!(
                DaemonConfig::from_table(&table).is_err(),
                "expected invalid value to fail: {raw}"
            );
        }
    }

    #[test]
    fn daemon_mode_serialization_skips_auto_and_emits_booleans() {
        let auto_json = serde_json::to_value(DaemonConfig::default()).expect("serialize auto");
        assert!(auto_json.get("enabled").is_none());

        let enabled_json = serde_json::to_value(DaemonConfig {
            enabled: DaemonMode::Enabled,
            ..DaemonConfig::default()
        })
        .expect("serialize enabled");
        assert_eq!(enabled_json["enabled"], serde_json::json!(true));

        let disabled_json = serde_json::to_value(DaemonConfig {
            enabled: DaemonMode::Disabled,
            ..DaemonConfig::default()
        })
        .expect("serialize disabled");
        assert_eq!(disabled_json["enabled"], serde_json::json!(false));

        assert_eq!(
            serde_json::to_value(DaemonMode::Auto).expect("serialize standalone auto"),
            serde_json::json!("auto")
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn to_acp_detached_policy_maps_park_timeout_zero_and_deny() {
        let default_cfg = DaemonConfig::default();
        assert_eq!(
            default_cfg.to_acp_detached_policy(),
            DetachedPermissionPolicy::ParkWithTimeout(Some(Duration::from_secs(
                DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS
            )))
        );

        let indefinite_park = DaemonConfig {
            detached_permission_policy: DetachedPermissionPolicyConfig::Park,
            detached_permission_timeout_secs: 0,
            ..DaemonConfig::default()
        };
        assert_eq!(
            indefinite_park.to_acp_detached_policy(),
            DetachedPermissionPolicy::ParkWithTimeout(None)
        );

        let deny = DaemonConfig {
            detached_permission_policy: DetachedPermissionPolicyConfig::Deny,
            detached_permission_timeout_secs: 45,
            ..DaemonConfig::default()
        };
        assert_eq!(
            deny.to_acp_detached_policy(),
            DetachedPermissionPolicy::Deny
        );
    }
}
