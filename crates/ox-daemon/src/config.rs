//! `[daemon]` configuration schema and TOML decoding.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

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
    /// Whether `ox run` and `ox acp` automatically use the local session host daemon when neither
    /// `--daemon` nor `--no-daemon` is passed. Defaults to `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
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
            enabled: false,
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
    use std::path::PathBuf;
    #[cfg(feature = "server")]
    use std::time::Duration;

    use indoc::indoc;
    #[cfg(feature = "server")]
    use ox_acp::DetachedPermissionPolicy;

    use super::{
        DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS, DEFAULT_IDLE_TIMEOUT_SECS, DaemonConfig,
        DetachedPermissionPolicyConfig,
    };

    #[test]
    fn daemon_config_defaults_and_parses_all_fields() {
        let empty = toml::Table::new();
        let def = DaemonConfig::from_table(&empty).expect("empty table");
        assert!(!def.enabled);
        assert_eq!(def.socket_path, None);
        assert_eq!(def.idle_timeout_secs, DEFAULT_IDLE_TIMEOUT_SECS);
        assert_eq!(
            def.detached_permission_policy,
            DetachedPermissionPolicyConfig::Park
        );
        assert_eq!(
            def.detached_permission_timeout_secs,
            DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS
        );

        let raw: toml::Table = toml::from_str(indoc! {r#"
            enabled = true
            socket_path = "/tmp/custom-ox.sock"
            idle_timeout_secs = 60
            detached_permission_policy = "deny"
            detached_permission_timeout_secs = 0
        "#})
        .expect("parse toml");
        let cfg = DaemonConfig::from_table(&raw).expect("decode");
        assert!(cfg.enabled);
        assert_eq!(cfg.socket_path, Some(PathBuf::from("/tmp/custom-ox.sock")));
        assert_eq!(cfg.idle_timeout_secs, 60);
        assert_eq!(
            cfg.detached_permission_policy,
            DetachedPermissionPolicyConfig::Deny
        );
        assert_eq!(cfg.detached_permission_timeout_secs, 0);

        let bad: toml::Table = toml::from_str("unknown_key = 1\n").expect("parse");
        assert!(DaemonConfig::from_table(&bad).is_err());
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
