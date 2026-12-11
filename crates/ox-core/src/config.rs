//! Provider, model, and workspace configuration with redacted secret handling.

mod compaction;
mod loader;
mod profile;
mod provider;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::hooks::HookConfig;
use crate::memory::{MemoryConfig, MemoryMode};
use crate::plugin::PluginConfig;

pub use compaction::{
    CompactionConfig, DEFAULT_AUTO_COMPACT_PCT, DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_RESERVE_TOKENS,
};
pub use loader::{LoadedConfig, PackageManifest, PackageRoot};
pub use profile::{
    AgentProfile, ProfileError, discover_profiles_in_dir, parse_profile_content, parse_profile_file,
};
pub use provider::{ModelConfig, ProviderConfig, ProviderWire};

/// Errors produced while loading or resolving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML configuration.
    #[error("failed to parse configuration: {0}")]
    Toml(#[from] toml::de::Error),
    /// Failed to read a configuration or manifest file.
    #[error("failed to read configuration file {path}: {source}")]
    ReadFile {
        /// Path to the unreadable file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to read a configuration or package directory.
    #[error("failed to read configuration directory {path}: {source}")]
    ReadDir {
        /// Path to the unreadable directory.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse a specific TOML configuration file.
    #[error("failed to parse configuration file {path}: {source}")]
    ParseFile {
        /// Path to the malformed TOML file.
        path: PathBuf,
        /// Underlying TOML parse error.
        source: toml::de::Error,
    },
    /// Failed to read or parse a Markdown profile file.
    #[error(transparent)]
    Profile(#[from] ProfileError),
    /// A package root attempted to override a top-level scalar setting.
    #[error("package `{package}` cannot set top-level scalar `{field}` in {path}")]
    PackageScalarOverride {
        /// Name of the package root.
        package: String,
        /// Disallowed scalar field name.
        field: &'static str,
        /// File path where the scalar was set.
        path: PathBuf,
    },
    /// Failed to read an API key file.
    #[error("failed to read API key file {path}: {source}")]
    KeyFile {
        /// Path to the unreadable key file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` was empty.
    #[error("auth_command must contain at least an executable name")]
    EmptyAuthCommand,
    /// Failed to spawn or execute `auth_command`.
    #[error("failed to execute auth_command `{program}`: {source}")]
    AuthCommandSpawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` exited with a non-zero status.
    #[error("auth_command `{program}` exited with status {status}")]
    AuthCommandFailed {
        /// Executable name.
        program: String,
        /// Exit status string.
        status: String,
    },
    /// `auth_command` did not complete before the configured timeout elapsed.
    #[error("auth_command `{program}` timed out after {timeout_ms}ms")]
    AuthCommandTimeout {
        /// Executable name.
        program: String,
        /// Timeout in milliseconds.
        timeout_ms: u64,
    },
    /// `auth_command` produced non-UTF-8 output.
    #[error("auth_command `{program}` produced non-UTF-8 output: {source}")]
    AuthCommandUtf8 {
        /// Executable name.
        program: String,
        /// UTF-8 decoding error.
        source: std::string::FromUtf8Error,
    },
}

/// Default maximum attachment payload size in bytes (20 MiB).
pub const DEFAULT_MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

const fn default_max_attachment_bytes() -> usize {
    DEFAULT_MAX_ATTACHMENT_BYTES
}

/// Resolution policy for non-text attachments sent to a model.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentPolicy {
    /// Pass through natively when the model supports the media type and the payload fits within
    /// `max_bytes`, otherwise route to a matching converter plugin.
    #[default]
    Auto,
    /// Only pass through natively when supported by the model, without invoking converter plugins.
    NativeOnly,
    /// Prefer a matching converter plugin first, falling back to native pass-through when
    /// supported.
    PluginFirst,
    /// Reject all non-text attachments with an error.
    Error,
}

/// Attachment handling configuration (`[attachments]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentsConfig {
    /// Resolution policy for attachments.
    #[serde(default)]
    pub policy: AttachmentPolicy,
    /// Maximum payload size in bytes for native pass-through (defaults to 20 MiB).
    #[serde(default = "default_max_attachment_bytes")]
    pub max_bytes: usize,
    /// Optional media-type or wildcard pattern (`video/*`) to plugin name overrides.
    #[serde(default)]
    pub converters: BTreeMap<String, String>,
}

impl Default for AttachmentsConfig {
    fn default() -> Self {
        Self {
            policy: AttachmentPolicy::default(),
            max_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            converters: BTreeMap::new(),
        }
    }
}

/// Top-level `oxide-code` configuration.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Named provider definitions.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Named model definitions.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    /// Named agent profiles defining optional model, prompt, skills, and tool constraints.
    #[serde(default)]
    pub profiles: BTreeMap<String, AgentProfile>,
    /// Optional default model key into [`Config::models`].
    pub default_model: Option<String>,
    /// Optional maximum number of [`HookEvent::Stop`](crate::hooks::HookEvent::Stop) hook blocks
    /// allowed in a single agent run.
    pub max_stop_blocks: Option<usize>,
    /// Optional TUI theme name (built-in palette) or path to a TOML theme file.
    pub theme: Option<String>,
    /// Opaque layered TUI configuration table (`[tui]` in `config.toml`), decoded by the TUI
    /// frontend.
    #[serde(default)]
    pub tui: toml::Table,
    /// Opaque layered statusline configuration table (`[statusline]` in `config.toml`), decoded by
    /// the TUI frontend.
    #[serde(default)]
    pub statusline: toml::Table,
    /// Opaque layered keybinding overrides table (`[keybindings]` in `config.toml`), decoded by
    /// the TUI frontend.
    #[serde(default)]
    pub keybindings: toml::Table,
    /// Optional out-of-process command hooks.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// Optional long-lived stdio JSON-RPC plugins.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// Per-project memory directory configuration.
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Multimodal attachment resolution configuration (`[attachments]` in `config.toml`).
    #[serde(default)]
    pub attachments: AttachmentsConfig,
    /// Conversation compaction configuration (`[compaction]` in `config.toml`).
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// Optional list of declarative package root directories contributing config, skills, prompts,
    /// hooks, plugins, themes, or instructions.
    #[serde(default)]
    pub package_roots: Vec<PathBuf>,
}

impl Config {
    /// Parses a [`Config`] from a TOML string.
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Merges `overlay` on top of `self` with deterministic precedence:
    ///
    /// - Map entries (`providers`, `models`, `profiles`) are inserted / overridden by key.
    /// - Opaque TOML tables (`tui`, `statusline`, `keybindings`) merge recursively by key, with
    ///   overlay arrays and non-table values replacing base entries.
    /// - Lists (`hooks`, `plugins`) append overlay items in order.
    /// - `package_roots` appends unique paths while preserving first-seen order.
    /// - Top-level scalars (`default_model`, `max_stop_blocks`, `theme`) override when `Some`
    ///   (and non-empty for strings).
    /// - `memory`, `attachments`, and `compaction` override individual fields when explicitly set,
    ///   and `attachments.converters` merges by key.
    pub fn merge(&mut self, overlay: Self) {
        self.providers.extend(overlay.providers);
        self.models.extend(overlay.models);
        self.profiles.extend(overlay.profiles);

        if let Some(model) = overlay.default_model.filter(|s| !s.trim().is_empty()) {
            self.default_model = Some(model);
        }
        if overlay.max_stop_blocks.is_some() {
            self.max_stop_blocks = overlay.max_stop_blocks;
        }
        if let Some(theme) = overlay.theme.filter(|s| !s.trim().is_empty()) {
            self.theme = Some(theme);
        }

        self.hooks.extend(overlay.hooks);
        self.plugins.extend(overlay.plugins);

        if overlay.memory.mode != MemoryMode::default() {
            self.memory.mode = overlay.memory.mode;
        }
        if overlay.memory.dir.is_some() {
            self.memory.dir = overlay.memory.dir;
        }

        if overlay.attachments.policy != AttachmentPolicy::default() {
            self.attachments.policy = overlay.attachments.policy;
        }
        if overlay.attachments.max_bytes != DEFAULT_MAX_ATTACHMENT_BYTES {
            self.attachments.max_bytes = overlay.attachments.max_bytes;
        }
        self.attachments
            .converters
            .extend(overlay.attachments.converters);

        let default_compaction = CompactionConfig::default();
        if overlay.compaction.enabled != default_compaction.enabled {
            self.compaction.enabled = overlay.compaction.enabled;
        }
        if overlay.compaction.auto_compact_pct != default_compaction.auto_compact_pct {
            self.compaction.auto_compact_pct = overlay.compaction.auto_compact_pct;
        }
        if overlay.compaction.reserve_tokens != default_compaction.reserve_tokens {
            self.compaction.reserve_tokens = overlay.compaction.reserve_tokens;
        }
        if overlay.compaction.keep_recent_tokens != default_compaction.keep_recent_tokens {
            self.compaction.keep_recent_tokens = overlay.compaction.keep_recent_tokens;
        }
        if overlay.compaction.prompt.is_some() {
            self.compaction.prompt = overlay.compaction.prompt;
        }
        if overlay.compaction.prompt_file.is_some() {
            self.compaction.prompt_file = overlay.compaction.prompt_file;
        }

        deep_merge_table(&mut self.statusline, overlay.statusline);
        deep_merge_table(&mut self.keybindings, overlay.keybindings);
        deep_merge_table(&mut self.tui, overlay.tui);

        for root in overlay.package_roots {
            if !self.package_roots.contains(&root) {
                self.package_roots.push(root);
            }
        }
    }

    /// Loads a config file with sibling `config.d/*.toml`, per-kind directories (`providers/`,
    /// `models/`, `profiles/`, `hooks/`, `plugins/`, `themes/`, `tui/`), and declared
    /// `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory, so Nix / Home
    /// Manager read-only symlinks work without wrappers.
    pub fn load_from_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_file(path)
    }

    /// Loads a configuration root directory (for example `$XDG_CONFIG_HOME/ox/`), reading optional
    /// `config.toml`, `config.d/*.toml`, per-kind directories, and any declared `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory.
    pub fn load_from_dir(root: &Path) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_dir(root)
    }

    /// Looks up a named agent profile by key.
    #[must_use]
    pub fn profile(&self, name: &str) -> Option<&AgentProfile> {
        self.profiles.get(name)
    }
}

/// Recursively merges `overlay` into `base`.
///
/// Nested tables are merged key-by-key, while scalars and arrays in `overlay` replace any existing
/// entry for the same key in `base`.
pub fn deep_merge_table(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_table)), toml::Value::Table(overlay_table)) => {
                deep_merge_table(base_table, overlay_table);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::client::ReasoningEffort;
    use crate::memory::MemoryMode;
    use crate::test_support::{TEST_MODEL, TEST_MODEL_ALT};

    #[test]
    fn config_parses_from_toml() {
        let raw = formatdoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            base_url = "https://generativelanguage.googleapis.com/v1beta"
            no_proxy = true
            timeout_ms = 15000
            max_retries = 3
            retry_base_delay_ms = 500

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
            max_output_tokens = 4096
            reasoning_effort = "high"

            [profiles]
            flagship = "{TEST_MODEL_ALT}"
            standard = "test-model-standard"
            mini = "{TEST_MODEL}"

            [[hooks]]
            event = "PreToolUse"
            matchers = ["bash"]
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 5000

            [[plugins]]
            name = "demo"
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 10000
            env = {{ DEMO_FLAG = "1" }}
        "#};

        let cfg = Config::from_toml(&raw).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(cfg.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(cfg.providers["google"].wire, ProviderWire::Google);
        assert_eq!(cfg.providers["google"].timeout_ms, Some(15000));
        assert_eq!(cfg.providers["google"].max_retries, Some(3));
        assert_eq!(cfg.providers["google"].retry_base_delay_ms, Some(500));
        assert_eq!(cfg.models["fast"].model, TEST_MODEL);
        assert_eq!(cfg.models["fast"].max_output_tokens, Some(4096));
        assert_eq!(
            cfg.models["fast"].reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            cfg.profile("flagship").and_then(|p| p.model.as_deref()),
            Some(TEST_MODEL_ALT)
        );
        assert_eq!(
            cfg.profile("standard").and_then(|p| p.model.as_deref()),
            Some("test-model-standard")
        );
        assert_eq!(
            cfg.profile("mini").and_then(|p| p.model.as_deref()),
            Some(TEST_MODEL)
        );
        assert_eq!(cfg.profile("missing"), None);
        assert_eq!(Config::default().profile("flagship"), None);
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].event, crate::hooks::HookEvent::PreToolUse);
        assert_eq!(cfg.hooks[0].matchers, vec!["bash"]);
        assert_eq!(cfg.hooks[0].timeout_ms, Some(5000));
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].name, "demo");
        assert_eq!(cfg.plugins[0].timeout_ms, Some(10000));
        assert_eq!(
            cfg.plugins[0].env.get("DEMO_FLAG").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn merge_preserves_local_memory_mode_on_default_overlay_and_overrides_on_local() {
        let mut local_base = Config {
            memory: MemoryConfig {
                mode: MemoryMode::Local,
                dir: Some(PathBuf::from(".ox/mem")),
            },
            ..Config::default()
        };

        local_base.merge(Config::default());
        assert_eq!(local_base.memory.mode, MemoryMode::Local);
        assert_eq!(local_base.memory.dir, Some(PathBuf::from(".ox/mem")));

        let mut global_base = Config::default();
        let local_overlay = Config {
            memory: MemoryConfig {
                mode: MemoryMode::Local,
                dir: Some(PathBuf::from(".ox/override")),
            },
            ..Config::default()
        };

        global_base.merge(local_overlay);
        assert_eq!(global_base.memory.mode, MemoryMode::Local);
        assert_eq!(global_base.memory.dir, Some(PathBuf::from(".ox/override")));
    }

    #[test]
    fn attachments_config_parses_merges_and_rejects_unknown_fields() {
        let raw = indoc! {r#"
            [attachments]
            policy = "plugin_first"
            max_bytes = 1048576

            [attachments.converters]
            "application/pdf" = "pdf-plugin"
            "video/*" = "ffmpeg-plugin"
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.attachments.policy, AttachmentPolicy::PluginFirst);
        assert_eq!(cfg.attachments.max_bytes, 1_048_576);
        assert_eq!(
            cfg.attachments
                .converters
                .get("application/pdf")
                .map(String::as_str),
            Some("pdf-plugin")
        );
        assert_eq!(
            cfg.attachments
                .converters
                .get("video/*")
                .map(String::as_str),
            Some("ffmpeg-plugin")
        );

        let mut base = Config::default();
        assert_eq!(base.attachments.policy, AttachmentPolicy::Auto);
        assert_eq!(base.attachments.max_bytes, DEFAULT_MAX_ATTACHMENT_BYTES);
        base.merge(cfg);
        assert_eq!(base.attachments.policy, AttachmentPolicy::PluginFirst);
        assert_eq!(base.attachments.max_bytes, 1_048_576);

        let bad = indoc! {"
            [attachments]
            unknown_key = true
        "};
        assert!(Config::from_toml(bad).is_err());
    }

    #[test]
    fn plugins_parse_enabled_opt_out_and_config_only_overrides_without_command() {
        let raw = indoc! {r#"
            [[plugins]]
            name = "stats"
            enabled = false

            [[plugins]]
            name = "compaction"
            timeout_ms = 60000
            config = { max_tokens = 2048 }
        "#};

        let cfg = Config::from_toml(raw).expect("parse plugin overrides");
        assert_eq!(cfg.plugins.len(), 2);

        assert_eq!(cfg.plugins[0].name, "stats");
        assert_eq!(cfg.plugins[0].command, Vec::<String>::new());
        assert_eq!(cfg.plugins[0].enabled, Some(false));
        assert!(!cfg.plugins[0].is_enabled());

        assert_eq!(cfg.plugins[1].name, "compaction");
        assert_eq!(cfg.plugins[1].command, Vec::<String>::new());
        assert_eq!(cfg.plugins[1].enabled, None);
        assert!(cfg.plugins[1].is_enabled());
        assert_eq!(cfg.plugins[1].timeout_ms, Some(60_000));
        assert_eq!(cfg.plugins[1].config["max_tokens"], 2048);
    }
}
