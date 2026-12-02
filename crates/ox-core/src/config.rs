//! Provider, model, and workspace configuration with redacted secret handling.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

use crate::client::ReasoningEffort;
use crate::hooks::HookConfig;
use crate::memory::MemoryConfig;
use crate::plugin::PluginConfig;

const DEFAULT_AUTH_COMMAND_TIMEOUT_MS: u64 = 30_000;

/// Errors produced while loading or resolving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML configuration.
    #[error("failed to parse configuration: {0}")]
    Toml(#[from] toml::de::Error),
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

/// Wire protocol spoken by a configured provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    /// Native Google Gemini HTTP/SSE API.
    Google,
    /// OpenAI-compatible HTTP/SSE API.
    #[serde(rename = "openai", alias = "open-ai")]
    OpenAi,
    /// Anthropic Messages HTTP/SSE API.
    Anthropic,
}

/// Connection, authentication, and TLS settings for a single provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Wire protocol to use when talking to this provider.
    pub wire: ProviderWire,
    /// Optional base URL overriding the wire's default endpoint.
    pub base_url: Option<String>,
    /// Inline API key (redacted in [`fmt::Debug`]).
    pub api_key: Option<String>,
    /// Path to a file containing the API key.
    pub api_key_file: Option<PathBuf>,
    /// Command whose stdout yields a bearer token or API key (arguments redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Additional HTTP headers sent with every request (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// PEM CA certificate files. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies when talking to this provider.
    #[serde(default)]
    pub no_proxy: bool,
    /// Optional per-request HTTP timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Maximum number of retry attempts for transient HTTP or transport errors.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Base backoff delay in milliseconds between retry attempts.
    #[serde(default)]
    pub retry_base_delay_ms: Option<u64>,
}

impl ProviderConfig {
    /// Resolves the provider's API key or token from `api_key`, `api_key_file`, or `auth_command`,
    /// trimming surrounding whitespace.
    pub async fn resolve_api_key(&self) -> Result<Option<String>, ConfigError> {
        if let Some(key) = &self.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(path) = &self.api_key_file {
            let raw =
                tokio::fs::read_to_string(path)
                    .await
                    .map_err(|source| ConfigError::KeyFile {
                        path: path.clone(),
                        source,
                    })?;
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(cmd) = &self.auth_command {
            let (program, args) = cmd.split_first().ok_or(ConfigError::EmptyAuthCommand)?;
            let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_AUTH_COMMAND_TIMEOUT_MS);
            let output = tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                Command::new(program).args(args).kill_on_drop(true).output(),
            )
            .await
            .map_err(|_| ConfigError::AuthCommandTimeout {
                program: program.clone(),
                timeout_ms,
            })?
            .map_err(|source| ConfigError::AuthCommandSpawn {
                program: program.clone(),
                source,
            })?;

            if !output.status.success() {
                return Err(ConfigError::AuthCommandFailed {
                    program: program.clone(),
                    status: output.status.to_string(),
                });
            }

            let stdout = String::from_utf8(output.stdout).map_err(|source| {
                ConfigError::AuthCommandUtf8 {
                    program: program.clone(),
                    source,
                }
            })?;
            let trimmed = stdout.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        Ok(None)
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .extra_headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_auth_command = self.auth_command.as_ref().map(|cmd| {
            if let Some((program, args)) = cmd.split_first() {
                if args.is_empty() {
                    vec![program.as_str()]
                } else {
                    vec![program.as_str(), "[REDACTED]"]
                }
            } else {
                Vec::new()
            }
        });

        f.debug_struct("ProviderConfig")
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_file", &self.api_key_file)
            .field("auth_command", &redacted_auth_command)
            .field("extra_headers", &redacted_headers)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .finish()
    }
}

/// Model entry binding a provider name to a wire model identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Key into [`Config::providers`].
    pub provider: String,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional default output token cap.
    pub max_output_tokens: Option<u32>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Top-level `oxide-code` configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Named provider definitions.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Named model definitions.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    /// User-defined named profiles (for example `flagship`, `standard`, or `mini`) mapping to a
    /// model alias or ID.
    #[serde(default)]
    pub profiles: BTreeMap<String, String>,
    /// Optional default model key into [`Config::models`].
    pub default_model: Option<String>,
    /// Optional TUI theme name (built-in palette) or path to a TOML theme file.
    pub theme: Option<String>,
    /// Optional out-of-process command hooks.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// Optional long-lived stdio JSON-RPC plugins.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// Per-project memory directory configuration.
    #[serde(default)]
    pub memory: MemoryConfig,
}

impl Config {
    /// Parses a [`Config`] from a TOML string.
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Resolves a named profile to its configured model alias or ID, falling back to
    /// [`Config::default_model`] when the profile is not defined.
    #[must_use]
    pub fn resolve_profile(&self, name: &str) -> Option<&str> {
        self.profiles
            .get(name)
            .map(String::as_str)
            .or(self.default_model.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use super::*;

    #[tokio::test]
    async fn resolve_api_key_trims_file_contents() {
        let file = NamedTempFile::new().unwrap();
        tokio::fs::write(file.path(), "  my-test-key \n")
            .await
            .unwrap();

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: Some(file.path().to_path_buf()),
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let key = cfg.resolve_api_key().await.unwrap();
        assert_eq!(key.as_deref(), Some("my-test-key"));
    }

    #[tokio::test]
    async fn resolve_api_key_handles_inline_whitespace_and_missing_file() {
        let mut cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: Some("  inline-key \n".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };
        assert_eq!(
            cfg.resolve_api_key().await.unwrap().as_deref(),
            Some("inline-key")
        );

        // Whitespace-only inline key falls through to None when nothing else is configured.
        cfg.api_key = Some("   \t\n ".into());
        assert_eq!(cfg.resolve_api_key().await.unwrap(), None);

        // Whitespace-only key file also falls through to None.
        let empty_file = NamedTempFile::new().unwrap();
        tokio::fs::write(empty_file.path(), "  \n ").await.unwrap();
        cfg.api_key_file = Some(empty_file.path().to_path_buf());
        assert_eq!(cfg.resolve_api_key().await.unwrap(), None);

        // Missing key file returns ConfigError::KeyFile.
        cfg.api_key_file = Some(PathBuf::from("/nonexistent/path/to/api.key"));
        let err = cfg.resolve_api_key().await.unwrap_err();
        assert!(matches!(err, ConfigError::KeyFile { .. }));
    }

    #[tokio::test]
    async fn resolve_api_key_runs_auth_command_and_reports_errors() {
        let base = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let ok_cfg = ProviderConfig {
            auth_command: Some(vec![
                "sh".into(),
                "-c".into(),
                "printf ' cmd-token \\n'".into(),
            ]),
            ..base.clone()
        };
        assert_eq!(
            ok_cfg.resolve_api_key().await.unwrap().as_deref(),
            Some("cmd-token")
        );

        let blank_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "printf '   \\n'".into()]),
            ..base.clone()
        };
        assert_eq!(blank_cfg.resolve_api_key().await.unwrap(), None);

        let empty_cfg = ProviderConfig {
            auth_command: Some(Vec::new()),
            ..base.clone()
        };
        assert!(matches!(
            empty_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::EmptyAuthCommand
        ));

        let spawn_cfg = ProviderConfig {
            auth_command: Some(vec!["/nonexistent/ox-auth-binary".into()]),
            ..base.clone()
        };
        assert!(matches!(
            spawn_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandSpawn { .. }
        ));

        let fail_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "exit 2".into()]),
            ..base.clone()
        };
        assert!(matches!(
            fail_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandFailed { .. }
        ));

        let utf8_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "printf '\\377\\376'".into()]),
            ..base.clone()
        };
        assert!(matches!(
            utf8_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandUtf8 { .. }
        ));

        let timeout_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            timeout_ms: Some(100),
            ..base
        };
        assert!(matches!(
            timeout_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandTimeout {
                timeout_ms: 100,
                ..
            }
        ));
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer super-secret-token".into());

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some("https://example.invalid/v1beta".into()),
            api_key: Some("secret-api-key-value".into()),
            api_key_file: None,
            auth_command: Some(vec![
                "my-auth-helper".into(),
                "--token".into(),
                "super-secret-arg".into(),
            ]),
            extra_headers,
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-arg"));
        assert!(rendered.contains("my-auth-helper"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn debug_formats_auth_command_variants() {
        let base = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let prog_only = ProviderConfig {
            auth_command: Some(vec!["auth-helper".into()]),
            ..base.clone()
        };
        let rendered = format!("{prog_only:?}");
        assert!(rendered.contains("auth-helper"));
        assert!(!rendered.contains("[REDACTED]"));

        let empty_cmd = ProviderConfig {
            auth_command: Some(Vec::new()),
            ..base
        };
        assert!(format!("{empty_cmd:?}").contains("auth_command: Some([])"));
    }

    #[test]
    fn config_parses_from_toml() {
        let raw = indoc! {r#"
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
            model = "gemini-4-hydrogen"
            max_output_tokens = 4096
            reasoning_effort = "high"

            [profiles]
            flagship = "gemini-4-carbon"
            standard = "gemini-4-neon"
            mini = "gemini-4-hydrogen"

            [[hooks]]
            event = "PreToolUse"
            matcher = "bash"
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 5000

            [[plugins]]
            name = "demo"
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 10000
            env = { DEMO_FLAG = "1" }
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(cfg.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(cfg.providers["google"].wire, ProviderWire::Google);
        assert_eq!(cfg.providers["google"].timeout_ms, Some(15000));
        assert_eq!(cfg.providers["google"].max_retries, Some(3));
        assert_eq!(cfg.providers["google"].retry_base_delay_ms, Some(500));
        assert_eq!(cfg.models["fast"].model, "gemini-4-hydrogen");
        assert_eq!(cfg.models["fast"].max_output_tokens, Some(4096));
        assert_eq!(
            cfg.models["fast"].reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(cfg.resolve_profile("flagship"), Some("gemini-4-carbon"));
        assert_eq!(cfg.resolve_profile("standard"), Some("gemini-4-neon"));
        assert_eq!(cfg.resolve_profile("mini"), Some("gemini-4-hydrogen"));
        assert_eq!(cfg.resolve_profile("missing"), Some("fast"));
        assert_eq!(Config::default().resolve_profile("flagship"), None);
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].event, crate::hooks::HookEvent::PreToolUse);
        assert_eq!(cfg.hooks[0].matcher.as_deref(), Some("bash"));
        assert_eq!(cfg.hooks[0].timeout_ms, Some(5000));
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].name, "demo");
        assert_eq!(cfg.plugins[0].timeout_ms, Some(10000));
        assert_eq!(
            cfg.plugins[0].env.get("DEMO_FLAG").map(String::as_str),
            Some("1")
        );
    }
}
