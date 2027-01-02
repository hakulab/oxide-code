//! Provider connection, authentication, and model binding configuration.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use ox_protocol::plugin::ProviderWireHints;
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::error::Category;
use tokio::process::Command;

use super::ConfigError;
use crate::catalog::ModelPricing;
use crate::client::ReasoningEffort;

const DEFAULT_AUTH_COMMAND_TIMEOUT_MS: u64 = 30_000;
const MAX_AUTH_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;

/// Wire protocol spoken by a configured provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    /// Native Google Gemini HTTP / SSE API.
    Google,
    /// OpenAI-compatible HTTP / SSE API.
    #[serde(rename = "openai")]
    OpenAi,
    /// Anthropic Messages HTTP / SSE API.
    Anthropic,
}

impl ProviderWire {
    /// Returns the lowercase wire protocol identifier matching configuration syntax.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }

    /// Returns the environment variable checked when no static or dynamic (`auth_plugin` or
    /// `auth_command`) credential resolves.
    pub const fn fallback_env_var(self) -> &'static str {
        match self {
            Self::Google => "GEMINI_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
        }
    }

    /// Returns lowercase HTTP header names that satisfy authentication when present in
    /// `extra_headers` or dynamic authentication (`auth_plugin` or `auth_command`) headers.
    pub const fn auth_header_names(self) -> &'static [&'static str] {
        match self {
            Self::Google => &["authorization", "x-goog-api-key"],
            Self::OpenAi => &["authorization"],
            Self::Anthropic => &["authorization", "x-api-key"],
        }
    }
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
    /// Name of a plugin advertising `provider_auth` used to resolve credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_plugin: Option<String>,
    /// Optional account selector forwarded to `auth_plugin`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_account: Option<String>,
    /// Command whose stdout prints a bearer token, API key, or JSON credential object (args
    /// redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Additional HTTP headers sent with every request (values redacted in [`fmt::Debug`]).
    /// Higher-priority credentials suppress conflicting static authentication headers.
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// Optional wire-shaping hints applied to outbound model requests for this provider.
    #[serde(default, skip_serializing_if = "is_default_wire_hints")]
    pub wire_hints: ProviderWireHints,
    /// Provider-native server-side tool objects appended verbatim to the wire `tools` array.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_tools: Vec<Value>,
    /// Additional top-level JSON fields merged into the outbound wire request body.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, Value>,
    /// PEM CA certificate files. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies when talking to this provider.
    /// Mutually exclusive with `proxy_url` and `proxy_url_file`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_proxy: bool,
    /// Explicit HTTP / HTTPS proxy URL used for all requests (redacted in [`fmt::Debug`]).
    /// Mutually exclusive with `no_proxy = true`.
    pub proxy_url: Option<String>,
    /// Path to a file whose trimmed UTF-8 contents provide the proxy URL.
    /// Mutually exclusive with `no_proxy = true`.
    pub proxy_url_file: Option<PathBuf>,
    /// Optional per-request HTTP timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Maximum number of retry attempts for transient HTTP or transport errors.
    pub max_retries: Option<u32>,
    /// Base backoff delay in milliseconds between retry attempts.
    pub retry_base_delay_ms: Option<u64>,
}

impl ProviderConfig {
    /// Returns the trimmed `auth_plugin` name when configured and non-empty.
    #[must_use]
    pub fn configured_auth_plugin(&self) -> Option<&str> {
        self.auth_plugin
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// Validates proxy configuration invariants without reading external files.
    pub(crate) fn validate_proxy_config(&self) -> Result<(), ConfigError> {
        if self.no_proxy && (self.proxy_url.is_some() || self.proxy_url_file.is_some()) {
            return Err(ConfigError::ProxyConfig(
                "no_proxy cannot be combined with proxy_url or proxy_url_file".to_owned(),
            ));
        }

        if let Some(url) = &self.proxy_url {
            _ = parse_proxy_url(url, "proxy_url")?;
        }

        if let Some(path) = &self.proxy_url_file
            && (path.as_os_str().is_empty()
                || path.to_str().is_some_and(|raw| raw.trim().is_empty()))
        {
            return Err(ConfigError::ProxyConfig(
                "proxy_url_file path must be non-empty".to_owned(),
            ));
        }

        Ok(())
    }

    /// Resolves and validates the configured proxy URL (`proxy_url` > `proxy_url_file`), returning
    /// the parsed URL for HTTP client construction.
    pub(crate) fn resolve_proxy_url_parsed(&self) -> Result<Option<reqwest::Url>, ConfigError> {
        self.validate_proxy_config()?;

        if let Some(url) = &self.proxy_url {
            return Ok(Some(parse_proxy_url(url, "proxy_url")?));
        }

        if let Some(path) = &self.proxy_url_file {
            let raw =
                std::fs::read_to_string(path).map_err(|source| ConfigError::ProxyUrlFile {
                    path: path.clone(),
                    source,
                })?;
            let path = path.display();
            return Ok(Some(parse_proxy_url(
                &raw,
                &format!("proxy_url_file {path}"),
            )?));
        }

        Ok(None)
    }

    /// Resolves and validates the configured proxy URL (`proxy_url` > `proxy_url_file`) as a
    /// normalized URL string.
    pub fn resolve_proxy_url(&self) -> Result<Option<String>, ConfigError> {
        self.resolve_proxy_url_parsed()
            .map(|opt| opt.map(reqwest::Url::into))
    }
}

fn parse_proxy_url(raw: &str, context: &str) -> Result<reqwest::Url, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::ProxyConfig(format!(
            "{context} must be non-empty"
        )));
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| {
        ConfigError::ProxyConfig(format!("{context} must be a valid http:// or https:// URL"))
    })?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(ConfigError::ProxyConfig(format!(
            "{context} must be a valid http:// or https:// URL"
        )));
    }
    Ok(url)
}

/// Resolved authentication credential returned by a provider configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    /// Optional bearer token or API key (redacted in [`fmt::Debug`]).
    pub token: Option<String>,
    /// Additional HTTP headers supplied by dynamic authentication (values redacted in
    /// [`fmt::Debug`]).
    pub headers: BTreeMap<String, String>,
    /// Optional provider API base URL override supplied by dynamic authentication.
    pub base_url: Option<String>,
    /// Optional expiration timestamp after which cached credentials should be refreshed.
    pub expires_at: Option<SystemTime>,
    /// Optional wire-shaping hints supplied by dynamic authentication.
    pub wire_hints: ProviderWireHints,
}

impl ResolvedCredential {
    /// Creates a token-only credential with no extra headers, base URL, expiration, or wire hints.
    #[must_use]
    pub fn from_token(token: impl Into<String>) -> Self {
        Self {
            token: Some(token.into()),
            headers: BTreeMap::new(),
            base_url: None,
            expires_at: None,
            wire_hints: ProviderWireHints::default(),
        }
    }

    /// Returns `true` if this credential is still fresh at `now`, accounting for an
    /// `early_refresh` margin before [`Self::expires_at`].
    ///
    /// Credentials without an `expires_at` timestamp never expire by TTL.
    pub fn is_fresh_at(&self, now: SystemTime, early_refresh: Duration) -> bool {
        let Some(expires_at) = self.expires_at else {
            return true;
        };
        expires_at
            .duration_since(now)
            .is_ok_and(|remaining| remaining > early_refresh)
    }
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("ResolvedCredential")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("headers", &redacted_headers)
            .field("base_url", &self.base_url)
            .field("expires_at", &self.expires_at)
            .field("wire_hints", &self.wire_hints)
            .finish()
    }
}

impl ProviderConfig {
    /// Resolves static credentials (`api_key` > `api_key_file`).
    pub(crate) async fn resolve_static_credential(
        &self,
    ) -> Result<Option<ResolvedCredential>, ConfigError> {
        if let Some(key) = &self.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(ResolvedCredential::from_token(trimmed)));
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
                return Ok(Some(ResolvedCredential::from_token(trimmed)));
            }
        }

        Ok(None)
    }

    /// Resolves credentials by executing `auth_command`, if configured.
    pub(crate) async fn resolve_auth_command_credential(
        &self,
    ) -> Result<Option<ResolvedCredential>, ConfigError> {
        let Some(cmd) = &self.auth_command else {
            return Ok(None);
        };
        let (program, args) = cmd.split_first().ok_or(ConfigError::EmptyAuthCommand)?;
        let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_AUTH_COMMAND_TIMEOUT_MS);
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = ProcessGroupChild::spawn(&mut command).map_err(|source| {
            ConfigError::AuthCommandSpawn {
                program: program.clone(),
                source,
            }
        })?;

        let output = match child
            .wait_with_bounded_output(
                None,
                Some(Duration::from_millis(timeout_ms)),
                None,
                MAX_AUTH_COMMAND_OUTPUT_BYTES + 1,
            )
            .await
            .map_err(|source| ConfigError::AuthCommandSpawn {
                program: program.clone(),
                source,
            })? {
            ProcessOutput::Completed(output) => output,
            ProcessOutput::TimedOut | ProcessOutput::Cancelled => {
                return Err(ConfigError::AuthCommandTimeout {
                    program: program.clone(),
                    timeout_ms,
                });
            }
        };

        if !output.status.success() {
            return Err(ConfigError::AuthCommandFailed {
                program: program.clone(),
                status: output.status.to_string(),
            });
        }

        if output.stdout.len() > MAX_AUTH_COMMAND_OUTPUT_BYTES {
            return Err(auth_output_error(
                program,
                format!("stdout exceeded {MAX_AUTH_COMMAND_OUTPUT_BYTES} byte limit"),
            ));
        }

        let stdout =
            String::from_utf8(output.stdout).map_err(|source| ConfigError::AuthCommandUtf8 {
                program: program.clone(),
                source,
            })?;
        parse_auth_command_output(program, &stdout)
    }

    /// Resolves the provider's credential along with whether it was produced by `auth_command`.
    #[cfg(test)]
    pub(crate) async fn resolve_credential_with_source(
        &self,
    ) -> Result<Option<(ResolvedCredential, bool)>, ConfigError> {
        if let Some(credential) = self.resolve_static_credential().await? {
            return Ok(Some((credential, false)));
        }

        if let Some(credential) = self.resolve_auth_command_credential().await? {
            return Ok(Some((credential, true)));
        }

        Ok(None)
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a reference"
)]
fn is_default_wire_hints(hints: &ProviderWireHints) -> bool {
    *hints == ProviderWireHints::default()
}

/// Converts a Unix epoch timestamp in seconds to a [`SystemTime`], returning `None` if it falls
/// outside the representable range.
pub(crate) fn unix_secs_to_system_time(secs: i64) -> Option<SystemTime> {
    let duration = Duration::from_secs(secs.unsigned_abs());
    if secs >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

#[derive(Deserialize)]
struct AuthCommandJson {
    token: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    expires_at: Option<ExpiresAtValue>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExpiresAtValue {
    Int(i64),
    Float(f64),
    String(String),
}

fn parse_auth_command_output(
    program: &str,
    stdout: &str,
) -> Result<Option<ResolvedCredential>, ConfigError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if !trimmed.starts_with('{') {
        return Ok(Some(ResolvedCredential::from_token(trimmed)));
    }

    let parsed: AuthCommandJson = serde_json::from_str(trimmed).map_err(|err| {
        let (line, column) = (err.line(), err.column());
        let message = match err.classify() {
            Category::Syntax | Category::Eof => {
                format!("malformed JSON payload at line {line}, column {column}")
            }
            Category::Data => {
                format!("invalid JSON credential schema at line {line}, column {column}")
            }
            Category::Io => "failed to read JSON credential payload".into(),
        };
        auth_output_error(program, message)
    })?;

    let token = parsed.token.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });

    for name in parsed.headers.keys() {
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(auth_output_error(
                program,
                "headers must not contain empty or whitespace header names",
            ));
        }
    }

    let expires_at = parsed
        .expires_at
        .map(|value| parse_expires_at(program, value))
        .transpose()?;

    if token.is_none() && parsed.headers.is_empty() {
        return Err(auth_output_error(
            program,
            "JSON payload must provide a non-empty `token` or at least one entry in `headers`",
        ));
    }

    Ok(Some(ResolvedCredential {
        token,
        headers: parsed.headers,
        base_url: None,
        expires_at,
        wire_hints: ProviderWireHints::default(),
    }))
}

fn parse_expires_at(program: &str, value: ExpiresAtValue) -> Result<SystemTime, ConfigError> {
    match value {
        ExpiresAtValue::Int(secs) => unix_secs_to_system_time(secs)
            .ok_or_else(|| auth_output_error(program, "expires_at timestamp is out of range")),

        ExpiresAtValue::Float(secs) => {
            if !secs.is_finite() {
                return Err(auth_output_error(
                    program,
                    "expires_at must be a finite Unix timestamp",
                ));
            }
            let duration = Duration::try_from_secs_f64(secs.abs())
                .map_err(|_| auth_output_error(program, "expires_at timestamp is out of range"))?;
            let time = if secs >= 0.0 {
                UNIX_EPOCH.checked_add(duration)
            } else {
                UNIX_EPOCH.checked_sub(duration)
            };
            time.ok_or_else(|| auth_output_error(program, "expires_at timestamp is out of range"))
        }

        ExpiresAtValue::String(raw) => {
            let ts: Timestamp = raw.trim().parse().map_err(|_| {
                auth_output_error(program, "expires_at must be a valid RFC 3339 timestamp")
            })?;
            SystemTime::try_from(ts)
                .map_err(|_| auth_output_error(program, "expires_at timestamp is out of range"))
        }
    }
}

fn auth_output_error(program: &str, message: impl Into<String>) -> ConfigError {
    ConfigError::AuthCommandOutput {
        program: program.to_owned(),
        message: message.into(),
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

        let redacted_extra_body: BTreeMap<&str, &str> = self
            .extra_body
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let server_tools_len = self.server_tools.len();
        let redacted_server_tools = format!("[{server_tools_len} item(s)]");

        f.debug_struct("ProviderConfig")
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_file", &self.api_key_file)
            .field("auth_plugin", &self.auth_plugin)
            .field("auth_account", &self.auth_account)
            .field("auth_command", &redacted_auth_command)
            .field("extra_headers", &redacted_headers)
            .field("wire_hints", &self.wire_hints)
            .field("server_tools", &redacted_server_tools)
            .field("extra_body", &redacted_extra_body)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .field("proxy_url_file", &self.proxy_url_file)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .finish()
    }
}

/// Model entry binding a provider name to a wire model identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Key into [`super::Config::providers`].
    pub provider: String,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional catalog model identifier to inherit metadata from.
    pub extends: Option<String>,
    /// Optional input context window override in tokens.
    pub context_window: Option<u32>,
    /// Optional default output token cap.
    pub max_output_tokens: Option<u32>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional per-model token pricing rates in USD per million tokens.
    pub pricing: Option<ModelPricing>,
    /// Provider-native server-side tool objects merged after the provider's `server_tools`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_tools: Vec<Value>,
    /// Additional top-level JSON fields merged over the provider's `extra_body`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, Value>,
}

/// Deterministically merges provider-level and model-level `server_tools` (`provider -> model`),
/// preserving order and skipping exact duplicates.
#[must_use]
pub fn merge_server_tools(provider: &[Value], model: &[Value]) -> Vec<Value> {
    let mut merged = Vec::with_capacity(provider.len() + model.len());
    for tool in provider.iter().chain(model.iter()) {
        if !merged.contains(tool) {
            merged.push(tool.clone());
        }
    }
    merged
}

/// Deterministically merges provider-level and model-level `extra_body` maps (`provider -> model`),
/// recursively merging nested JSON objects while replacing scalars and arrays.
#[must_use]
pub fn merge_extra_body(
    provider: &BTreeMap<String, Value>,
    model: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut merged = provider.clone();
    for (key, value) in model {
        match merged.get_mut(key) {
            Some(existing) => deep_merge_json_value(existing, value),
            None => {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    merged
}

pub(crate) fn deep_merge_json_value(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_obj), Value::Object(overlay_obj)) => {
            for (key, value) in overlay_obj {
                match base_obj.get_mut(key) {
                    Some(existing) => deep_merge_json_value(existing, value),
                    None => {
                        base_obj.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, value) => *slot = value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::{NamedTempFile, tempdir};

    use super::*;
    use crate::test_support::{
        assert_process_exits, grandchild_script, test_provider_config, wait_for_pid_file,
    };

    #[tokio::test]
    async fn resolve_api_key_precedence_and_trimming() {
        let key_file = NamedTempFile::new().unwrap();
        tokio::fs::write(key_file.path(), "  file-key \n")
            .await
            .unwrap();
        let blank_file = NamedTempFile::new().unwrap();
        tokio::fs::write(blank_file.path(), "  \n ").await.unwrap();

        let auth_cmd = vec!["printf".into(), r" cmd-token \n".into()];
        let blank_cmd = vec!["printf".into(), r"   \n".into()];

        // api_key takes precedence over api_key_file and auth_command.
        let all_set = ProviderConfig {
            api_key: Some("  inline-key \n".into()),
            api_key_file: Some(key_file.path().to_path_buf()),
            auth_command: Some(auth_cmd.clone()),
            ..test_provider_config(ProviderWire::Google)
        };
        assert_eq!(
            resolve_token(&all_set).await.unwrap().as_deref(),
            Some("inline-key")
        );

        // Blank api_key falls through to api_key_file.
        let blank_inline = ProviderConfig {
            api_key: Some("   \t\n ".into()),
            ..all_set
        };
        assert_eq!(
            resolve_token(&blank_inline).await.unwrap().as_deref(),
            Some("file-key")
        );

        // Blank api_key_file falls through to auth_command.
        let blank_file_cfg = ProviderConfig {
            api_key_file: Some(blank_file.path().to_path_buf()),
            ..blank_inline
        };
        assert_eq!(
            resolve_token(&blank_file_cfg).await.unwrap().as_deref(),
            Some("cmd-token")
        );

        // Blank auth_command resolves to None.
        let all_blank = ProviderConfig {
            auth_command: Some(blank_cmd),
            ..blank_file_cfg
        };
        assert_eq!(resolve_token(&all_blank).await.unwrap(), None);
    }

    #[tokio::test]
    async fn resolve_api_key_reports_missing_file() {
        let cfg = ProviderConfig {
            api_key_file: Some(PathBuf::from("/nonexistent/path/to/api.key")),
            ..test_provider_config(ProviderWire::Google)
        };
        let err = cfg.resolve_credential_with_source().await.unwrap_err();
        assert!(matches!(err, ConfigError::KeyFile { .. }));
    }

    #[tokio::test]
    async fn resolve_api_key_reports_auth_command_errors() {
        type ErrorPredicate = fn(&ConfigError) -> bool;

        let base = test_provider_config(ProviderWire::Google);
        let cases: [(&str, Vec<String>, Option<u64>, ErrorPredicate); 6] = [
            ("empty command", Vec::new(), None, |err| {
                matches!(err, ConfigError::EmptyAuthCommand)
            }),
            (
                "missing binary",
                vec!["/nonexistent/ox-auth-binary".into()],
                None,
                |err| matches!(err, ConfigError::AuthCommandSpawn { .. }),
            ),
            ("non-zero exit", vec!["false".into()], None, |err| {
                matches!(err, ConfigError::AuthCommandFailed { .. })
            }),
            (
                "invalid utf-8",
                vec!["printf".into(), r"\377\376".into()],
                None,
                |err| matches!(err, ConfigError::AuthCommandUtf8 { .. }),
            ),
            (
                "oversized stdout",
                {
                    let oversized_bytes = MAX_AUTH_COMMAND_OUTPUT_BYTES + 1;
                    vec![
                        "sh".into(),
                        "-c".into(),
                        format!(r"head -c {oversized_bytes} /dev/zero | tr '\0' 'a'"),
                    ]
                },
                None,
                |err| {
                    matches!(
                        err,
                        ConfigError::AuthCommandOutput { message, .. }
                            if message.contains("byte limit")
                    )
                },
            ),
            (
                "timeout",
                vec!["sleep".into(), "5".into()],
                Some(100),
                |err| {
                    matches!(
                        err,
                        ConfigError::AuthCommandTimeout {
                            timeout_ms: 100,
                            ..
                        }
                    )
                },
            ),
        ];

        for (label, command, timeout_ms, predicate) in cases {
            let cfg = ProviderConfig {
                auth_command: Some(command),
                timeout_ms,
                ..base.clone()
            };
            let err = cfg.resolve_credential_with_source().await.expect_err(label);
            assert!(predicate(&err), "case `{label}` got unexpected {err:?}");
        }
    }

    #[tokio::test]
    async fn resolve_api_key_auth_command_timeout_kills_grandchild() {
        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("auth-grandchild.pid");
        let script = grandchild_script();

        let cfg = ProviderConfig {
            auth_command: Some(vec![
                "sh".into(),
                script.to_string_lossy().into_owned(),
                pid_file.to_string_lossy().into_owned(),
            ]),
            timeout_ms: Some(2_000),
            ..test_provider_config(ProviderWire::Google)
        };
        assert!(matches!(
            cfg.resolve_credential_with_source().await.unwrap_err(),
            ConfigError::AuthCommandTimeout {
                timeout_ms: 2_000,
                ..
            }
        ));

        let grandchild = wait_for_pid_file(&pid_file).await;
        assert_process_exits(grandchild, "timed-out auth_command should kill grandchild").await;
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer super-secret-token".into());

        let cfg = ProviderConfig {
            base_url: Some("https://example.invalid/v1beta".into()),
            api_key: Some("secret-api-key-value".into()),
            auth_command: Some(vec![
                "my-auth-helper".into(),
                "--token".into(),
                "super-secret-arg".into(),
            ]),
            extra_headers,
            no_proxy: false,
            proxy_url: Some(
                "http://proxy-user:proxy-secret-pass@proxy.example.invalid:8080".into(),
            ),
            proxy_url_file: Some(PathBuf::from("/run/secrets/proxy.url")),
            ..test_provider_config(ProviderWire::Google)
        };

        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-arg"));
        assert!(!rendered.contains("proxy-secret-pass"));
        assert!(rendered.contains("my-auth-helper"));
        assert!(rendered.contains("/run/secrets/proxy.url"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn debug_formats_auth_command_variants() {
        let base = test_provider_config(ProviderWire::Google);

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
    fn parse_auth_command_output_accepts_plaintext_and_json_variants() {
        let epoch_1700m = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let epoch_1700m_half = UNIX_EPOCH + Duration::from_millis(1_700_000_000_500);
        let headers = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        };

        let cases = [
            ("blank stdout", "  \t\n ", None),
            (
                "legacy plain-text",
                "  plain-secret-token \n",
                Some(ResolvedCredential::from_token("plain-secret-token")),
            ),
            (
                "json token only",
                r#"{"token":"  json-tok  "}"#,
                Some(ResolvedCredential::from_token("json-tok")),
            ),
            (
                "json headers only",
                r#"{"headers":{"x-tenant":"acme","x-key":"hdr-secret"}}"#,
                Some(ResolvedCredential {
                    token: None,
                    headers: headers(&[("x-tenant", "acme"), ("x-key", "hdr-secret")]),
                    base_url: None,
                    expires_at: None,
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
            (
                "json token + headers + unknown fields",
                r#"{"token":"tok","headers":{"x-tenant":"acme"},"extra":123,"nested":{"ok":true}}"#,
                Some(ResolvedCredential {
                    token: Some("tok".into()),
                    headers: headers(&[("x-tenant", "acme")]),
                    base_url: None,
                    expires_at: None,
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
            (
                "expires_at unix i64",
                r#"{"token":"tok","expires_at":1700000000}"#,
                Some(ResolvedCredential {
                    token: Some("tok".into()),
                    headers: BTreeMap::new(),
                    base_url: None,
                    expires_at: Some(epoch_1700m),
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
            (
                "expires_at unix f64",
                r#"{"token":"tok","expires_at":1700000000.5}"#,
                Some(ResolvedCredential {
                    token: Some("tok".into()),
                    headers: BTreeMap::new(),
                    base_url: None,
                    expires_at: Some(epoch_1700m_half),
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
            (
                "expires_at rfc3339 Z",
                r#"{"token":"tok","expires_at":"2023-11-14T22:13:20Z"}"#,
                Some(ResolvedCredential {
                    token: Some("tok".into()),
                    headers: BTreeMap::new(),
                    base_url: None,
                    expires_at: Some(epoch_1700m),
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
            (
                "expires_at rfc3339 offset",
                r#"{"token":"tok","expires_at":"2023-11-15T00:13:20+02:00"}"#,
                Some(ResolvedCredential {
                    token: Some("tok".into()),
                    headers: BTreeMap::new(),
                    base_url: None,
                    expires_at: Some(epoch_1700m),
                    wire_hints: ProviderWireHints::default(),
                }),
            ),
        ];

        for (label, stdout, expected) in cases {
            let actual = parse_auth_command_output("auth-helper", stdout)
                .unwrap_or_else(|err| panic!("case `{label}` failed: {err:?}"));
            assert_eq!(actual, expected, "case `{label}`");
        }
    }

    #[test]
    fn parse_auth_command_output_rejects_invalid_json_without_leaking_secrets() {
        const CANARY: &str = "canary-secret-token-9876";

        let cases = [
            (
                "malformed json",
                format!(r#"{{"token":"{CANARY}""#),
                "malformed JSON",
            ),
            ("empty object", "{}".into(), "must provide"),
            (
                "blank token and empty headers",
                r#"{"token":"  \n ","headers":{}}"#.into(),
                "must provide",
            ),
            (
                "wrong token type",
                format!(r#"{{"token":123,"headers":{{"x-k":"{CANARY}"}}}}"#),
                "invalid JSON credential schema",
            ),
            (
                "wrong headers type",
                format!(r#"{{"token":"{CANARY}","headers":"bad"}}"#),
                "invalid JSON credential schema",
            ),
            (
                "wrong expires_at type",
                format!(r#"{{"token":"{CANARY}","expires_at":true}}"#),
                "invalid JSON credential schema",
            ),
            (
                "invalid rfc3339",
                format!(r#"{{"token":"{CANARY}","expires_at":"not-a-timestamp"}}"#),
                "RFC 3339",
            ),
            (
                "empty header name",
                format!(r#"{{"headers":{{"":"{CANARY}"}}}}"#),
                "empty or whitespace header names",
            ),
            (
                "whitespace header name",
                format!(r#"{{"headers":{{"X Bad":"{CANARY}"}}}}"#),
                "empty or whitespace header names",
            ),
        ];

        for (label, stdout, expected_msg) in cases {
            let err = parse_auth_command_output("auth-helper", &stdout)
                .expect_err(&format!("case `{label}` must fail"));
            assert!(
                matches!(
                    &err,
                    ConfigError::AuthCommandOutput { program, message }
                        if program == "auth-helper" && message.contains(expected_msg)
                ),
                "case `{label}` got unexpected error: {err:?}"
            );
            assert!(
                !err.to_string().contains(CANARY) && !format!("{err:?}").contains(CANARY),
                "case `{label}` leaked secret in error: {err:?}"
            );
        }
    }

    #[test]
    fn resolved_credential_debug_redacts_secrets_and_preserves_metadata() {
        let mut headers = BTreeMap::new();
        headers.insert("x-api-key".into(), "secret-header-val".into());
        headers.insert("x-tenant".into(), "secret-tenant-val".into());

        let expires_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let cred = ResolvedCredential {
            token: Some("secret-bearer-token".into()),
            headers,
            base_url: Some("https://example.invalid/api".into()),
            expires_at: Some(expires_at),
            wire_hints: ProviderWireHints::default(),
        };

        let rendered = format!("{cred:?}");
        assert!(!rendered.contains("secret-bearer-token"));
        assert!(!rendered.contains("secret-header-val"));
        assert!(!rendered.contains("secret-tenant-val"));
        assert!(rendered.contains("x-api-key"));
        assert!(rendered.contains("x-tenant"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains(&format!("expires_at: Some({expires_at:?})")));
    }

    #[test]
    fn resolve_proxy_url_applies_precedence_and_trimming() {
        let proxy_file = NamedTempFile::new().unwrap();
        std::fs::write(
            proxy_file.path(),
            "  http://file-proxy.example.invalid:8080 \n",
        )
        .unwrap();

        let base = test_provider_config(ProviderWire::OpenAi);
        assert_eq!(base.resolve_proxy_url().unwrap(), None);

        // Inline proxy_url takes precedence over proxy_url_file and trims whitespace.
        let both_set = ProviderConfig {
            proxy_url: Some("  https://inline-proxy.example.invalid:8443 \n".into()),
            proxy_url_file: Some(PathBuf::from("/nonexistent/ignored-proxy.url")),
            ..base.clone()
        };
        assert_eq!(
            both_set.resolve_proxy_url().unwrap().as_deref(),
            Some("https://inline-proxy.example.invalid:8443/")
        );

        // proxy_url_file resolves and trims when proxy_url is unset.
        let file_only = ProviderConfig {
            proxy_url_file: Some(proxy_file.path().to_path_buf()),
            ..base.clone()
        };
        assert_eq!(
            file_only.resolve_proxy_url().unwrap().as_deref(),
            Some("http://file-proxy.example.invalid:8080/")
        );

        // Missing proxy_url_file reports ProxyUrlFile.
        let missing = ProviderConfig {
            proxy_url_file: Some(PathBuf::from("/nonexistent/path/to/proxy.url")),
            ..base
        };
        assert!(matches!(
            missing.resolve_proxy_url().unwrap_err(),
            ConfigError::ProxyUrlFile { .. }
        ));
    }

    #[test]
    fn resolve_proxy_url_rejects_invalid_and_conflicting_configs() {
        let proxy_file = NamedTempFile::new().unwrap();
        std::fs::write(
            proxy_file.path(),
            "http://file-proxy.example.invalid:8080\n",
        )
        .unwrap();
        let blank_file = NamedTempFile::new().unwrap();
        std::fs::write(blank_file.path(), "  \n ").unwrap();
        let bad_scheme_file = NamedTempFile::new().unwrap();
        std::fs::write(
            bad_scheme_file.path(),
            "socks5://secret-user:secret-pass@proxy:1080",
        )
        .unwrap();

        let base = test_provider_config(ProviderWire::OpenAi);
        let invalid_cases = [
            (
                "no_proxy with proxy_url",
                ProviderConfig {
                    no_proxy: true,
                    proxy_url: Some("http://proxy.example.invalid:8080".into()),
                    ..base.clone()
                },
                "no_proxy cannot be combined",
            ),
            (
                "no_proxy with proxy_url_file",
                ProviderConfig {
                    no_proxy: true,
                    proxy_url_file: Some(proxy_file.path().to_path_buf()),
                    ..base.clone()
                },
                "no_proxy cannot be combined",
            ),
            (
                "blank proxy_url",
                ProviderConfig {
                    proxy_url: Some("  \t\n ".into()),
                    ..base.clone()
                },
                "proxy_url must be non-empty",
            ),
            (
                "unsupported proxy_url scheme",
                ProviderConfig {
                    proxy_url: Some("socks5://user:secret-pass@proxy.example.invalid:1080".into()),
                    ..base.clone()
                },
                "http:// or https://",
            ),
            (
                "empty proxy_url_file path",
                ProviderConfig {
                    proxy_url_file: Some(PathBuf::from("  ")),
                    ..base.clone()
                },
                "proxy_url_file path must be non-empty",
            ),
            (
                "blank proxy_url_file contents",
                ProviderConfig {
                    proxy_url_file: Some(blank_file.path().to_path_buf()),
                    ..base.clone()
                },
                "must be non-empty",
            ),
            (
                "unsupported proxy_url_file scheme",
                ProviderConfig {
                    proxy_url_file: Some(bad_scheme_file.path().to_path_buf()),
                    ..base
                },
                "http:// or https://",
            ),
        ];

        for (label, cfg, expected) in invalid_cases {
            let err = cfg.resolve_proxy_url().expect_err(label);
            let rendered = format!("{err} / {err:?}");
            assert!(
                matches!(err, ConfigError::ProxyConfig(ref msg) if msg.contains(expected)),
                "case `{label}` got unexpected {err:?}"
            );
            assert!(
                !rendered.contains("secret-pass"),
                "case `{label}` leaked proxy credentials: {rendered}"
            );
        }
    }

    async fn resolve_token(cfg: &ProviderConfig) -> Result<Option<String>, ConfigError> {
        Ok(cfg
            .resolve_credential_with_source()
            .await?
            .and_then(|(cred, _)| cred.token))
    }
}
