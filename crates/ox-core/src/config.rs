//! Provider, model, and workspace configuration with redacted secret handling.

mod compaction;
mod loader;
mod profile;
mod provider;
mod sandbox;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, de};
use thiserror::Error;

use crate::hooks::HookConfig;
use crate::permissions::SessionMode;
use crate::plugin::PluginConfig;

pub use ox_protocol::plugin::ProviderWireHints;

pub use self::compaction::{
    CompactionConfig, DEFAULT_AUTO_COMPACT_PCT, DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_MAX_ATTEMPTS,
    DEFAULT_RESERVE_TOKENS, DEFAULT_THRESHOLD_TOKENS,
};
pub use self::loader::{
    LoadedConfig, PACKAGE_MANIFEST_FILENAME, PackageManifest, PackageOrigin, PackageRoot,
    VersionCompatibility, default_bundled_package_dirs, discover_bundled_package_dirs,
};
pub use self::profile::{
    AgentProfile, ModelRoleError, ProfileError, discover_profiles_in_dir, lookup_profile,
    parse_profile_content, parse_profile_file, resolve_model_role,
};
pub use self::provider::{
    ModelConfig, ProviderConfig, ProviderWire, ResolvedCredential, merge_extra_body,
    merge_server_tools,
};
pub(crate) use self::provider::{deep_merge_json_value, unix_secs_to_system_time};
pub use self::sandbox::{LinuxSandboxBackend, SandboxConfig};

/// User-facing message emitted when runtime model switching is unavailable in the active session.
pub const MODEL_SWITCHING_UNAVAILABLE_MESSAGE: &str =
    "Model switching is unavailable in this session";

/// Canonical string representation for unbounded parallel tool concurrency.
pub const CONCURRENCY_UNLIMITED: &str = "unlimited";

/// Default preset limits advertised for runtime parallel tool concurrency controls.
pub const CONCURRENCY_PRESETS: &[usize] = &[1, 2, 4, 8, 16];

/// Parses a runtime parallel tool concurrency value (`"unlimited"` or a positive integer).
pub fn parse_max_parallel_tool_calls(raw: &str) -> Result<Option<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "invalid concurrency value: expected a positive integer or `{CONCURRENCY_UNLIMITED}`"
        ));
    }
    if trimmed.eq_ignore_ascii_case(CONCURRENCY_UNLIMITED) {
        return Ok(None);
    }
    match trimmed.parse::<std::num::NonZeroUsize>() {
        Ok(limit) => Ok(Some(limit.get())),
        Err(_) => Err(format!(
            "invalid concurrency value `{trimmed}`: expected a positive integer (>= 1) or `{CONCURRENCY_UNLIMITED}`"
        )),
    }
}

/// Formats an optional parallel tool concurrency limit (`None` as `"unlimited"`).
#[must_use]
pub fn format_max_parallel_tool_calls(limit: Option<usize>) -> String {
    match limit {
        Some(n) => n.max(1).to_string(),
        None => CONCURRENCY_UNLIMITED.to_owned(),
    }
}

/// Errors produced while loading or resolving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML configuration.
    #[error("failed to parse configuration: {0}")]
    Toml(String),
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
    #[error("failed to parse configuration file {path}: {message}")]
    ParseFile {
        /// Path to the malformed TOML file.
        path: PathBuf,
        /// Redacted TOML parse error summary without raw source excerpts.
        message: String,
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
    /// Failed to read a provider proxy URL file.
    #[error("failed to read proxy URL file {path}: {source}")]
    ProxyUrlFile {
        /// Path to the unreadable proxy URL file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Provider proxy configuration was invalid or mutually exclusive.
    #[error("invalid proxy configuration: {0}")]
    ProxyConfig(String),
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
    /// `auth_command` produced malformed or empty JSON credential output.
    #[error("auth_command `{program}` produced invalid output: {message}")]
    AuthCommandOutput {
        /// Executable name.
        program: String,
        /// Validation or parse failure summary.
        message: String,
    },
}

/// Default maximum attachment payload size in bytes (20 MiB).
pub const DEFAULT_MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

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
    /// Maximum payload size in bytes for native pass-through. Defaults to
    /// [`DEFAULT_MAX_ATTACHMENT_BYTES`].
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
    /// Optional default profile name applied at startup unless overridden by `--profile` or
    /// `--no-profile`.
    pub default_profile: Option<String>,
    /// Logical model role aliases (`role` -> model key or `@other_role`) resolved whenever a model
    /// reference starts with `@`.
    #[serde(default, deserialize_with = "profile::deserialize_model_roles")]
    pub model_roles: BTreeMap<String, String>,
    /// Optional default model key into [`Config::models`].
    pub default_model: Option<String>,
    /// Optional maximum number of [`HookEvent::Stop`](crate::hooks::HookEvent::Stop) hook blocks
    /// allowed in a single agent run.
    pub max_stop_blocks: Option<usize>,
    /// Optional maximum number of parallel-safe tool calls executed concurrently in a single wave
    /// (`None` runs the entire parallel wave concurrently).
    #[serde(default, deserialize_with = "deserialize_max_parallel_tool_calls")]
    pub max_parallel_tool_calls: Option<usize>,
    /// Default [`SessionMode`] unless overridden by the CLI.
    pub session_mode: Option<SessionMode>,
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
    /// Opaque layered ACP configuration table (`[acp]` in `config.toml`), decoded by the ACP
    /// frontend.
    #[serde(default)]
    pub acp: toml::Table,
    /// Opaque layered daemon configuration table (`[daemon]` in `config.toml`), decoded by
    /// `ox-daemon`.
    #[serde(default)]
    pub daemon: toml::Table,
    /// Optional list of declarative package root directories contributing config, skills, prompts,
    /// hooks, plugins, themes, or instructions.
    #[serde(default)]
    pub package_roots: Vec<PathBuf>,
    /// Optional out-of-process command hooks.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// Optional long-lived stdio JSON-RPC plugins.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// Opaque layered MCP config (`[mcp]` in `config.toml`), forwarded to `ox-plugin-mcp`.
    #[serde(default)]
    pub mcp: toml::Table,
    /// Opaque layered guard config (`[guard]` in `config.toml`), forwarded to `ox-plugin-guard`.
    #[serde(default)]
    pub guard: toml::Table,
    /// Multimodal attachment resolution configuration (`[attachments]` in `config.toml`).
    #[serde(default)]
    pub attachments: AttachmentsConfig,
    /// Conversation compaction configuration (`[compaction]` in `config.toml`).
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// OS-level sandbox configuration (`[sandbox]` in `config.toml`).
    #[serde(default)]
    pub sandbox: SandboxConfig,
}

impl Config {
    /// Parses a [`Config`] from a TOML string.
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(input)
            .map_err(|err| ConfigError::Toml(format_toml_parse_error(Some(input), &err)))?;
        config.validate()?;
        Ok(config)
    }

    /// Validates cross-field configuration invariants across all configured providers.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        for (name, provider) in &self.providers {
            provider.validate_proxy_config().map_err(|err| match err {
                ConfigError::ProxyConfig(message) => {
                    ConfigError::ProxyConfig(format!("provider `{name}`: {message}"))
                }
                other => other,
            })?;
        }
        Ok(())
    }

    /// Loads a config file, `config.d/*.toml`, per-kind directories, and declared `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory, so Nix / Home
    /// Manager read-only symlinks work without wrappers.
    pub fn load_from_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_file(path, &[])
    }

    /// Loads a config file layered on top of `bundled_packages` (mounted at lowest precedence).
    pub fn load_from_file_with_bundled(
        path: &Path,
        bundled_packages: &[PathBuf],
    ) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_file(path, bundled_packages)
    }

    /// Loads a configuration root directory (for example `$XDG_CONFIG_HOME/ox/`), reading optional
    /// `config.toml`, `config.d/*.toml`, per-kind directories, and any declared `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory.
    pub fn load_from_dir(root: &Path) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_dir(root, &[])
    }

    /// Loads a configuration root directory layered on top of `bundled_packages` (mounted at
    /// lowest precedence).
    pub fn load_from_dir_with_bundled(
        root: &Path,
        bundled_packages: &[PathBuf],
    ) -> Result<LoadedConfig, ConfigError> {
        loader::load_from_dir(root, bundled_packages)
    }

    /// Loads only discovered bundled resource packages when no user configuration root exists.
    pub fn load_bundled_only(bundled_packages: &[PathBuf]) -> Result<LoadedConfig, ConfigError> {
        loader::load_bundled_only(bundled_packages)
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

const fn default_max_attachment_bytes() -> usize {
    DEFAULT_MAX_ATTACHMENT_BYTES
}

fn deserialize_max_parallel_tool_calls<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<usize>::deserialize(deserializer)?;
    if value == Some(0) {
        return Err(de::Error::custom(
            "max_parallel_tool_calls must be at least 1",
        ));
    }
    Ok(value)
}

fn format_toml_parse_error(input: Option<&str>, err: &toml::de::Error) -> String {
    let message = redact_serde_string_literals(err.message());
    match (input, err.span()) {
        (Some(raw), Some(span)) => {
            let (line, col) = line_col_at_offset(raw, span.start);
            format!("line {line}, column {col}: {message}")
        }
        _ => match extract_toml_key_path(err) {
            Some(key_path) => format!("{key_path}: {message}"),
            None => message,
        },
    }
}

fn redact_serde_string_literals(message: &str) -> String {
    const PREFIX: &str = r#"string ""#;
    let mut out = String::with_capacity(message.len());
    let mut rest = message;

    while let Some(pos) = rest.find(PREFIX) {
        out.push_str(&rest[..pos]);
        out.push_str(r#"string "<redacted>""#);
        let after_open = &rest[pos + PREFIX.len()..];
        let mut escaped = false;
        let mut end = after_open.len();
        for (idx, ch) in after_open.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = idx + 1;
                break;
            }
        }
        rest = &after_open[end..];
    }

    out.push_str(rest);
    out
}

fn line_col_at_offset(input: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(input.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in input.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn extract_toml_key_path(err: &toml::de::Error) -> Option<String> {
    err.to_string()
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("in `") && line.ends_with('`'))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::client::ReasoningEffort;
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
            command = ["true"]
            timeout_ms = 5000

            [[plugins]]
            name = "demo"
            command = ["true"]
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
    fn attachments_config_parses_and_rejects_unknown_fields() {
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

    #[test]
    fn from_toml_redacts_source_line_excerpts_on_parse_error() {
        let secret = "sk-synthetic-inline-credential-987654";
        let raw = formatdoc! {r#"
            [providers.demo]
            wire = "openai"
            api_key = "{secret}" trailing_garbage
        "#};

        let err = Config::from_toml(&raw).expect_err("malformed TOML must fail");
        let display = err.to_string();
        let debug = format!("{err:?}");

        assert!(
            display.contains("line 3, column "),
            "expected 1-based line and column in error: {display}"
        );
        assert!(
            !display.contains(secret),
            "TOML parse error Display leaked inline credential: {display}"
        );
        assert!(
            !debug.contains(secret),
            "TOML parse error Debug leaked inline credential: {debug}"
        );
    }

    #[test]
    fn from_toml_redacts_quoted_string_values_in_schema_errors() {
        let secret = "sk-synthetic-schema-sentinel-55555";
        let raw = formatdoc! {r#"
            [providers.demo]
            wire = "openai"
            auth_command = "helper --token {secret}"
        "#};

        let err = Config::from_toml(&raw).expect_err("wrong type for auth_command must fail");
        let display = err.to_string();
        let debug = format!("{err:?}");

        assert!(
            display.contains("line 3, column ")
                && display.contains("string \"<redacted>\"")
                && display.contains("expected a sequence"),
            "expected redacted schema error with location and type info: {display}"
        );
        assert!(
            !display.contains(secret) && !debug.contains(secret),
            "TOML schema error leaked credential: display={display} debug={debug}"
        );
    }

    #[test]
    fn from_toml_parses_and_validates_max_parallel_tool_calls() {
        let omitted = Config::from_toml("").expect("empty config");
        assert_eq!(omitted.max_parallel_tool_calls, None);

        let capped = Config::from_toml("max_parallel_tool_calls = 4").expect("capped config");
        assert_eq!(capped.max_parallel_tool_calls, Some(4));

        let err = Config::from_toml("max_parallel_tool_calls = 0")
            .expect_err("zero max_parallel_tool_calls must fail");
        assert!(
            err.to_string()
                .contains("max_parallel_tool_calls must be at least 1"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_and_format_max_parallel_tool_calls_cover_valid_and_invalid_inputs() {
        assert_eq!(parse_max_parallel_tool_calls("unlimited"), Ok(None));
        assert_eq!(parse_max_parallel_tool_calls("  UNLIMITED  "), Ok(None));
        assert_eq!(parse_max_parallel_tool_calls("1"), Ok(Some(1)));
        assert_eq!(parse_max_parallel_tool_calls(" 4 "), Ok(Some(4)));
        assert_eq!(parse_max_parallel_tool_calls("16"), Ok(Some(16)));

        for invalid in [
            "",
            "   ",
            "0",
            "-1",
            "abc",
            "2.5",
            "999999999999999999999999999999",
        ] {
            assert!(
                parse_max_parallel_tool_calls(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }

        assert_eq!(format_max_parallel_tool_calls(None), CONCURRENCY_UNLIMITED);
        assert_eq!(format_max_parallel_tool_calls(Some(0)), "1");
        assert_eq!(format_max_parallel_tool_calls(Some(4)), "4");
    }

    #[test]
    fn from_toml_parses_proxy_url_fields_and_rejects_no_proxy_conflict() {
        let valid = indoc! {r#"
            [providers.via_url]
            wire = "openai"
            proxy_url = "http://proxy.example.invalid:8080"

            [providers.via_file]
            wire = "anthropic"
            proxy_url_file = "/run/secrets/proxy.url"
        "#};
        let cfg = Config::from_toml(valid).expect("valid proxy config");
        assert_eq!(
            cfg.providers["via_url"].proxy_url.as_deref(),
            Some("http://proxy.example.invalid:8080")
        );
        assert_eq!(
            cfg.providers["via_file"].proxy_url_file.as_deref(),
            Some(Path::new("/run/secrets/proxy.url"))
        );

        let conflict = indoc! {r#"
            [providers.broken]
            wire = "openai"
            no_proxy = true
            proxy_url = "http://proxy.example.invalid:8080"
        "#};
        let err = Config::from_toml(conflict).expect_err("no_proxy + proxy_url must fail");
        assert!(
            matches!(
                err,
                ConfigError::ProxyConfig(ref msg)
                    if msg.contains("provider `broken`") && msg.contains("no_proxy")
            ),
            "unexpected error: {err:?}"
        );
    }
}
