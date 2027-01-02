//! Plugin configuration schema and trust-gating helpers.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default inline trigger prefix for `user-invocable` skills.
pub const DEFAULT_INLINE_TRIGGER: &str = "$";

/// Configuration forwarded to `ox-plugin-skills` during `initialize`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsConfig {
    /// Active working directory for project-local skill discovery.
    pub cwd: Option<PathBuf>,
    /// Whether the host trusts [`Self::cwd`] to load project-local skills (fail-closed when
    /// omitted or `false`).
    pub trusted: Option<bool>,
    /// Optional explicit user skills directory (highest precedence among non-project roots).
    pub user_skills_dir: Option<PathBuf>,
    /// Resource-package skill directories in config order (searched in reverse so later packages
    /// win on name collision).
    #[serde(default)]
    pub package_skill_dirs: Vec<PathBuf>,
    /// Whether to include default global roots (`$XDG_CONFIG_HOME/ox/skills`,
    /// `~/.config/ox/skills`, `~/.agents/skills`). Defaults to `true`.
    pub include_global_roots: Option<bool>,
    /// Optional single-character inline trigger prefix for `user-invocable` skills (defaults to
    /// `"$"`). Empty string disables inline expansion.
    pub inline_trigger: Option<String>,
}

impl SkillsConfig {
    /// Returns `true` only when `params_trusted.or(self.trusted)` is `Some(true)` (fail-closed).
    #[must_use]
    pub fn is_trusted(&self, params_trusted: Option<bool>) -> bool {
        params_trusted.or(self.trusted) == Some(true)
    }

    /// Returns whether default global roots should be searched (defaults to `true`).
    #[must_use]
    pub fn include_global_roots(&self) -> bool {
        self.include_global_roots.unwrap_or(true)
    }

    /// Resolves the active working directory from `params_cwd`, [`Self::cwd`], or the process
    /// current directory.
    #[must_use]
    pub fn resolve_cwd(&self, params_cwd: Option<&Path>) -> PathBuf {
        params_cwd
            .map(Path::to_path_buf)
            .or_else(|| self.cwd.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Returns the configured inline trigger character, or `None` when disabled.
    #[must_use]
    pub fn inline_trigger_char(&self) -> Option<char> {
        let raw = self
            .inline_trigger
            .as_deref()
            .unwrap_or(DEFAULT_INLINE_TRIGGER);
        let mut chars = raw.chars();
        let first = chars.next()?;
        chars.next().is_none().then_some(first)
    }

    /// Returns the configured inline trigger string for
    /// [`ox_protocol::plugin::PluginCommand::inline_trigger`].
    #[must_use]
    pub fn inline_trigger_string(&self) -> Option<String> {
        self.inline_trigger_char().map(|ch| ch.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::SkillsConfig;

    #[test]
    fn trust_gating_fails_closed_and_params_override_config() {
        let default_cfg = SkillsConfig::default();
        assert!(!default_cfg.is_trusted(None));
        assert!(!default_cfg.is_trusted(Some(false)));
        assert!(default_cfg.is_trusted(Some(true)));

        let trusted_cfg = SkillsConfig {
            trusted: Some(true),
            ..SkillsConfig::default()
        };
        assert!(trusted_cfg.is_trusted(None));
        assert!(!trusted_cfg.is_trusted(Some(false)));
    }

    #[test]
    fn inline_trigger_supports_default_custom_and_disabled_forms() {
        let default_cfg = SkillsConfig::default();
        assert_eq!(default_cfg.inline_trigger_char(), Some('$'));
        assert_eq!(default_cfg.inline_trigger_string().as_deref(), Some("$"));
        assert!(default_cfg.include_global_roots());

        let custom = SkillsConfig {
            inline_trigger: Some(":".to_owned()),
            include_global_roots: Some(false),
            cwd: Some(PathBuf::from("/workspace")),
            ..SkillsConfig::default()
        };
        assert_eq!(custom.inline_trigger_char(), Some(':'));
        assert_eq!(custom.inline_trigger_string().as_deref(), Some(":"));
        assert!(!custom.include_global_roots());
        assert_eq!(custom.resolve_cwd(None), PathBuf::from("/workspace"));
        assert_eq!(
            custom.resolve_cwd(Some(PathBuf::from("/other").as_path())),
            PathBuf::from("/other")
        );

        for disabled in ["", "$$"] {
            let cfg = SkillsConfig {
                inline_trigger: Some(disabled.to_owned()),
                ..SkillsConfig::default()
            };
            assert_eq!(cfg.inline_trigger_char(), None);
            assert_eq!(cfg.inline_trigger_string(), None);
        }
    }
}
