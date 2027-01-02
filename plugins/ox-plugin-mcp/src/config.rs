//! Configuration loading for `ox-plugin-mcp`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{COMMAND_NAME_SEPARATOR, TOOL_NAME_SEPARATOR};

/// Default per-request timeout for MCP server calls (120 seconds).
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Default per-server startup timeout for connecting and discovery (30 seconds).
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 30_000;
/// Default maximum number of paginated `tools/list` or `prompts/list` pages fetched per call.
const DEFAULT_MAX_LIST_PAGES: usize = 64;

const fn default_defer_tools() -> bool {
    true
}

/// Errors returned while loading or validating MCP bridge configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to read a configuration file from disk.
    #[error("failed to read config file `{path}`: {source}")]
    ReadFile {
        /// Path that failed to open.
        path: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse a JSON configuration file.
    #[error("failed to parse JSON config: {0}")]
    ParseJson(String),
    /// Failed to parse a TOML configuration file.
    #[error("failed to parse TOML config: {0}")]
    ParseToml(String),
    /// A top-level configuration field was invalid.
    #[error("invalid config: {0}")]
    InvalidConfig(String),
    /// A server specification was invalid.
    #[error("invalid server `{name}`: {reason}")]
    InvalidServer {
        /// Server identifier.
        name: String,
        /// Validation failure description.
        reason: String,
    },
    /// A CLI flag value did not match `NAME=VALUE`.
    #[error("invalid CLI server spec `{0}`: expected NAME=VALUE")]
    InvalidCliSpec(String),
}

/// Top-level MCP bridge configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    /// Whether discovered MCP tools are marked `deferred: true` by default.
    #[serde(default = "default_defer_tools")]
    pub defer_tools: bool,
    /// Default per-request timeout in milliseconds for servers that omit `timeout_ms`.
    pub timeout_ms: Option<u64>,
    /// Default startup timeout in milliseconds for servers that omit `startup_timeout_ms`.
    pub startup_timeout_ms: Option<u64>,
    /// Default maximum number of pages fetched for paginated list requests.
    pub max_list_pages: Option<usize>,
    /// Configured MCP servers keyed by namespace name.
    #[serde(default, alias = "mcpServers")]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            defer_tools: default_defer_tools(),
            timeout_ms: None,
            startup_timeout_ms: None,
            max_list_pages: None,
            servers: BTreeMap::new(),
        }
    }
}

/// Configuration for a single MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpServerConfig {
    /// Stdio transport spawning a local command.
    Stdio(StdioServerConfig),
    /// Streamable HTTP transport connecting to a remote URL.
    Http(HttpServerConfig),
}

impl McpServerConfig {
    /// Returns the per-server `defer_tools` override, if configured.
    pub const fn defer_tools(&self) -> Option<bool> {
        match self {
            Self::Stdio(stdio) => stdio.defer_tools,
            Self::Http(http) => http.defer_tools,
        }
    }

    /// Returns whether tools discovered from this server are scoped to subagents only.
    pub const fn subagent_only(&self) -> bool {
        match self {
            Self::Stdio(stdio) => stdio.subagent_only,
            Self::Http(http) => http.subagent_only,
        }
    }

    /// Returns the effective startup timeout duration for this server.
    pub fn startup_timeout(&self) -> Duration {
        match self {
            Self::Stdio(stdio) => stdio.startup_timeout(),
            Self::Http(http) => http.startup_timeout(),
        }
    }

    /// Returns the effective maximum page count for paginated list calls.
    pub const fn max_list_pages(&self) -> usize {
        match self {
            Self::Stdio(stdio) => stdio.max_list_pages(),
            Self::Http(http) => http.max_list_pages(),
        }
    }
}

/// Command specification accepting either a single executable string or an argv array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSpec {
    /// Full argv array (`["npx", "-y", "server"]`).
    List(Vec<String>),
    /// Single executable string (`"npx"`), typically paired with `args`.
    Single(String),
}

/// Configuration for a stdio MCP server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioServerConfig {
    /// Executable and optional inline arguments, or a single executable when `args` is used.
    pub command: CommandSpec,
    /// Additional arguments appended after `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the server process (redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variables loaded from secret files whose trimmed UTF-8 contents provide values.
    #[serde(default)]
    pub env_files: BTreeMap<String, PathBuf>,
    /// Commands whose trimmed UTF-8 stdout provides environment variable values (arguments
    /// redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub env_commands: BTreeMap<String, Vec<String>>,
    /// Strip `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and their lowercase
    /// counterparts from the child process environment before applying `env`, `env_files`, and
    /// `env_commands`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_proxy: bool,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Per-server startup timeout in milliseconds. Defaults to `timeout_ms`, or 30 seconds.
    pub startup_timeout_ms: Option<u64>,
    /// Maximum number of pages fetched for paginated list requests.
    pub max_list_pages: Option<usize>,
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
    /// When `true`, tools from this server are excluded from the root agent and exposed only to
    /// spawned subagents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent_only: bool,
}

impl fmt::Debug for StdioServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .env
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_env_commands: BTreeMap<&str, Vec<&str>> = self
            .env_commands
            .iter()
            .map(|(k, cmd)| (k.as_str(), redact_command_args(cmd)))
            .collect();

        f.debug_struct("StdioServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env)
            .field("env_files", &self.env_files)
            .field("env_commands", &redacted_env_commands)
            .field("clear_proxy", &self.clear_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("max_list_pages", &self.max_list_pages)
            .field("defer_tools", &self.defer_tools)
            .field("subagent_only", &self.subagent_only)
            .finish()
    }
}

impl StdioServerConfig {
    /// Returns the flattened argv vector (`program` followed by arguments).
    pub fn argv(&self) -> Vec<String> {
        let mut argv = match &self.command {
            CommandSpec::List(items) => items.clone(),
            CommandSpec::Single(program) => vec![program.clone()],
        };
        argv.extend(self.args.iter().cloned());
        argv
    }

    /// Returns the effective timeout duration for this server.
    pub fn timeout(&self) -> Duration {
        resolve_timeout(self.timeout_ms)
    }

    /// Returns the effective startup timeout duration for this server.
    pub fn startup_timeout(&self) -> Duration {
        resolve_startup_timeout(self.startup_timeout_ms, self.timeout_ms)
    }

    /// Returns the effective maximum page count for paginated list calls.
    pub const fn max_list_pages(&self) -> usize {
        resolve_max_list_pages(self.max_list_pages)
    }
}

/// OAuth 2.1 + PKCE configuration for a Streamable HTTP MCP server.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthConfig {
    /// Pre-registered OAuth client identifier. When omitted, Dynamic Client Registration (RFC
    /// 7591) is attempted against the authorization server.
    pub client_id: Option<String>,
    /// Optional inline OAuth client secret (redacted in [`fmt::Debug`]).
    pub client_secret: Option<String>,
    /// Optional path to a secret file whose trimmed UTF-8 contents provide the OAuth client secret.
    pub client_secret_file: Option<PathBuf>,
    /// Optional OAuth scopes requested during authorization.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Optional authorization server issuer URL override (skips RFC 9728 protected resource
    /// discovery when set).
    pub authorization_server: Option<String>,
}

impl fmt::Debug for OAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("client_secret_file", &self.client_secret_file)
            .field("scopes", &self.scopes)
            .field("authorization_server", &self.authorization_server)
            .finish()
    }
}

/// Configuration for a Streamable HTTP MCP server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpServerConfig {
    /// HTTP(S) endpoint URL for JSON-RPC POST requests.
    pub url: String,
    /// Optional HTTP headers attached to every request (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// HTTP headers loaded from secret files whose trimmed UTF-8 contents provide header values.
    #[serde(default)]
    pub header_files: BTreeMap<String, PathBuf>,
    /// Path to a secret file whose trimmed UTF-8 contents set `Authorization: Bearer <token>`.
    pub bearer_token_file: Option<PathBuf>,
    /// Command printing a bearer token or JSON token object to stdout (redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Cache TTL in seconds for tokens returned by `auth_command` when the command does not emit
    /// an explicit expiry.
    pub auth_command_ttl_secs: Option<u64>,
    /// OAuth 2.1 + PKCE authentication configuration for this server.
    pub oauth: Option<OAuthConfig>,
    /// PEM CA certificate bundles. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies for this server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_proxy: bool,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Per-server startup timeout in milliseconds. Defaults to `timeout_ms`, or 30 seconds.
    pub startup_timeout_ms: Option<u64>,
    /// Maximum number of pages fetched for paginated list requests.
    pub max_list_pages: Option<usize>,
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
    /// When `true`, tools from this server are excluded from the root agent and exposed only to
    /// spawned subagents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent_only: bool,
}

impl fmt::Debug for HttpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_auth_command = self.auth_command.as_deref().map(redact_command_args);

        f.debug_struct("HttpServerConfig")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("header_files", &self.header_files)
            .field("bearer_token_file", &self.bearer_token_file)
            .field("auth_command", &redacted_auth_command)
            .field("auth_command_ttl_secs", &self.auth_command_ttl_secs)
            .field("oauth", &self.oauth)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("max_list_pages", &self.max_list_pages)
            .field("defer_tools", &self.defer_tools)
            .field("subagent_only", &self.subagent_only)
            .finish()
    }
}

impl HttpServerConfig {
    /// Returns the effective timeout duration for this server.
    pub fn timeout(&self) -> Duration {
        resolve_timeout(self.timeout_ms)
    }

    /// Returns the effective startup timeout duration for this server.
    pub fn startup_timeout(&self) -> Duration {
        resolve_startup_timeout(self.startup_timeout_ms, self.timeout_ms)
    }

    /// Returns the effective maximum page count for paginated list calls.
    pub const fn max_list_pages(&self) -> usize {
        resolve_max_list_pages(self.max_list_pages)
    }
}

fn resolve_timeout(timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
}

fn resolve_startup_timeout(startup_timeout_ms: Option<u64>, timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(
        startup_timeout_ms
            .or(timeout_ms)
            .unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS),
    )
}

const fn resolve_max_list_pages(max_list_pages: Option<usize>) -> usize {
    match max_list_pages {
        Some(limit) => limit,
        None => DEFAULT_MAX_LIST_PAGES,
    }
}

/// Partial MCP configuration overlay used for JSON file overlays and inline `initialize` config.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct McpConfigOverlay {
    defer_tools: Option<bool>,
    timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    max_list_pages: Option<usize>,
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfigOverlay {
    pub(crate) fn is_empty(&self) -> bool {
        self.defer_tools.is_none()
            && self.timeout_ms.is_none()
            && self.startup_timeout_ms.is_none()
            && self.max_list_pages.is_none()
            && self.servers.is_empty()
    }
}

impl McpConfig {
    /// Validates and merges `overlay` onto `self`, preserving fields omitted from `overlay`.
    pub(crate) fn apply_overlay(&mut self, overlay: McpConfigOverlay) -> Result<(), ConfigError> {
        let candidate = Self {
            defer_tools: overlay.defer_tools.unwrap_or(self.defer_tools),
            timeout_ms: overlay.timeout_ms.or(self.timeout_ms),
            startup_timeout_ms: overlay.startup_timeout_ms.or(self.startup_timeout_ms),
            max_list_pages: overlay.max_list_pages.or(self.max_list_pages),
            servers: overlay.servers,
        };
        candidate.validate()?;
        self.defer_tools = candidate.defer_tools;
        self.timeout_ms = candidate.timeout_ms;
        self.startup_timeout_ms = candidate.startup_timeout_ms;
        self.max_list_pages = candidate.max_list_pages;
        self.servers.extend(candidate.servers);
        Ok(())
    }

    /// Parses a JSON overlay and merges any explicitly set fields and server definitions onto
    /// `self` without overwriting `defer_tools` when omitted from the overlay.
    pub fn merge_json_overlay(&mut self, raw: &str) -> Result<(), ConfigError> {
        let overlay: McpConfigOverlay = serde_json::from_str(raw).map_err(|err| {
            ConfigError::ParseJson(redact_serde_string_literals(&err.to_string()))
        })?;
        self.apply_overlay(overlay)
    }

    /// Loads configuration from a JSON or TOML file based on extension, falling back to content.
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
            path: path.display().to_string(),
            source,
        })?;
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            || raw.trim_start().starts_with('{');

        let config: Self = if is_json {
            serde_json::from_str(&raw).map_err(|err| {
                ConfigError::ParseJson(redact_serde_string_literals(&err.to_string()))
            })?
        } else {
            toml::from_str(&raw)
                .map_err(|err| ConfigError::ParseToml(format_toml_parse_error(&raw, &err)))?
        };
        config.validate()?;
        Ok(config)
    }

    /// Parses a `--stdio NAME=CMD [ARGS...]` CLI argument and inserts it into `servers`.
    pub fn add_stdio_cli(&mut self, spec: &str) -> Result<(), ConfigError> {
        let (name, cmd) = split_cli_spec(spec)?;
        let parts: Vec<String> = cmd.split_whitespace().map(str::to_owned).collect();
        let server = McpServerConfig::Stdio(StdioServerConfig {
            command: CommandSpec::List(parts),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_commands: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        });
        validate_server(name, &server)?;
        self.servers.insert(name.to_owned(), server);
        Ok(())
    }

    /// Parses an `--http NAME=URL` CLI argument and inserts it into `servers`.
    pub fn add_http_cli(&mut self, spec: &str) -> Result<(), ConfigError> {
        let (name, url) = split_cli_spec(spec)?;
        let server = McpServerConfig::Http(HttpServerConfig {
            url: url.trim().to_owned(),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            auth_command_ttl_secs: None,
            oauth: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            max_list_pages: None,
            defer_tools: None,
            subagent_only: false,
        });
        validate_server(name, &server)?;
        self.servers.insert(name.to_owned(), server);
        Ok(())
    }

    /// Returns whether tools discovered from `server` should be marked deferred.
    pub fn should_defer_tools(&self, server: &McpServerConfig) -> bool {
        server.defer_tools().unwrap_or(self.defer_tools)
    }

    /// Returns a copy of `server` with top-level timeout and pagination defaults applied.
    pub fn resolve_server(&self, server: &McpServerConfig) -> McpServerConfig {
        let mut resolved = server.clone();
        let (timeout_ms, startup_timeout_ms, max_list_pages) = match &mut resolved {
            McpServerConfig::Stdio(stdio) => (
                &mut stdio.timeout_ms,
                &mut stdio.startup_timeout_ms,
                &mut stdio.max_list_pages,
            ),
            McpServerConfig::Http(http) => (
                &mut http.timeout_ms,
                &mut http.startup_timeout_ms,
                &mut http.max_list_pages,
            ),
        };
        *startup_timeout_ms = startup_timeout_ms
            .or(self.startup_timeout_ms)
            .or(*timeout_ms)
            .or(self.timeout_ms);
        *timeout_ms = timeout_ms.or(self.timeout_ms);
        *max_list_pages = max_list_pages.or(self.max_list_pages);
        resolved
    }

    /// Formats an error message naming `server` alongside currently configured MCP servers.
    pub(crate) fn unknown_server_message(&self, server: &str) -> String {
        let configured: Vec<&str> = self.servers.keys().map(String::as_str).collect();
        let detail = if configured.is_empty() {
            "no MCP servers are configured".to_owned()
        } else {
            let names = configured.join(", ");
            format!("configured servers: {names}")
        };
        format!("unknown MCP server `{server}` ({detail})")
    }

    /// Validates top-level settings and all configured server entries.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_positive_limits(
            self.timeout_ms,
            self.startup_timeout_ms,
            self.max_list_pages,
        )
        .map_err(|reason| ConfigError::InvalidConfig(reason.to_owned()))?;
        for (name, server) in &self.servers {
            validate_server(name, server)?;
        }
        Ok(())
    }
}

fn validate_positive_limits(
    timeout_ms: Option<u64>,
    startup_timeout_ms: Option<u64>,
    max_list_pages: Option<usize>,
) -> Result<(), &'static str> {
    if timeout_ms == Some(0) {
        return Err("timeout_ms must be >= 1");
    }
    if startup_timeout_ms == Some(0) {
        return Err("startup_timeout_ms must be >= 1");
    }
    if max_list_pages == Some(0) {
        return Err("max_list_pages must be >= 1");
    }
    Ok(())
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<(), ConfigError> {
    if name.is_empty()
        || name.ends_with('_')
        || name.contains(TOOL_NAME_SEPARATOR)
        || name.contains(COMMAND_NAME_SEPARATOR)
    {
        return Err(ConfigError::InvalidServer {
            name: name.to_owned(),
            reason: format!(
                "server name must be non-empty, must not end with `_`, and must not contain `{TOOL_NAME_SEPARATOR}` or `{COMMAND_NAME_SEPARATOR}`"
            ),
        });
    }
    match server {
        McpServerConfig::Stdio(stdio) => validate_stdio_server(name, stdio),
        McpServerConfig::Http(http) => validate_http_server(name, http),
    }
}

fn validate_stdio_server(name: &str, stdio: &StdioServerConfig) -> Result<(), ConfigError> {
    let argv = stdio.argv();
    if argv.first().is_none_or(String::is_empty) {
        return Err(invalid_server(
            name,
            "stdio command must contain an executable",
        ));
    }

    for (key, path) in &stdio.env_files {
        if key.trim().is_empty() {
            return Err(invalid_server(name, "env_files keys must be non-empty"));
        }
        if is_empty_path(path) {
            return Err(invalid_server(
                name,
                format!("env_files path for `{key}` must be non-empty"),
            ));
        }
    }

    for (key, argv) in &stdio.env_commands {
        if key.trim().is_empty() {
            return Err(invalid_server(name, "env_commands keys must be non-empty"));
        }
        if argv.first().is_none_or(|program| program.trim().is_empty()) {
            return Err(invalid_server(
                name,
                format!("env_commands entry for `{key}` must contain a non-empty executable"),
            ));
        }
    }

    validate_positive_limits(
        stdio.timeout_ms,
        stdio.startup_timeout_ms,
        stdio.max_list_pages,
    )
    .map_err(|reason| invalid_server(name, reason))?;

    Ok(())
}

fn validate_http_server(name: &str, http: &HttpServerConfig) -> Result<(), ConfigError> {
    if !(http.url.starts_with("http://") || http.url.starts_with("https://")) {
        return Err(invalid_server(
            name,
            "HTTP server URL must start with http:// or https://",
        ));
    }

    for (key, path) in &http.header_files {
        if key.trim().is_empty() {
            return Err(invalid_server(name, "header_files keys must be non-empty"));
        }
        if is_empty_path(path) {
            return Err(invalid_server(
                name,
                format!("header_files path for `{key}` must be non-empty"),
            ));
        }
    }

    if let Some(path) = &http.bearer_token_file
        && is_empty_path(path)
    {
        return Err(invalid_server(
            name,
            "bearer_token_file path must be non-empty",
        ));
    }

    if let Some(argv) = &http.auth_command
        && argv.first().is_none_or(|program| program.trim().is_empty())
    {
        return Err(invalid_server(
            name,
            "auth_command must contain a non-empty executable",
        ));
    }

    if http.auth_command_ttl_secs == Some(0) {
        return Err(invalid_server(name, "auth_command_ttl_secs must be >= 1"));
    }

    if let Some(oauth) = &http.oauth {
        if let Some(client_id) = &oauth.client_id
            && client_id.trim().is_empty()
        {
            return Err(invalid_server(name, "oauth.client_id must be non-empty"));
        }
        if let Some(client_secret) = &oauth.client_secret
            && client_secret.trim().is_empty()
        {
            return Err(invalid_server(
                name,
                "oauth.client_secret must be non-empty",
            ));
        }
        if let Some(path) = &oauth.client_secret_file
            && is_empty_path(path)
        {
            return Err(invalid_server(
                name,
                "oauth.client_secret_file path must be non-empty",
            ));
        }
        if let Some(issuer) = &oauth.authorization_server
            && !(issuer.starts_with("http://") || issuer.starts_with("https://"))
        {
            return Err(invalid_server(
                name,
                "oauth.authorization_server must start with http:// or https://",
            ));
        }
        if oauth.scopes.iter().any(|scope| scope.trim().is_empty()) {
            return Err(invalid_server(
                name,
                "oauth.scopes entries must be non-empty",
            ));
        }
    }

    for cert_path in &http.extra_ca_certs {
        if is_empty_path(cert_path) {
            return Err(invalid_server(
                name,
                "extra_ca_certs entries must be non-empty paths",
            ));
        }
    }

    validate_positive_limits(
        http.timeout_ms,
        http.startup_timeout_ms,
        http.max_list_pages,
    )
    .map_err(|reason| invalid_server(name, reason))?;

    Ok(())
}

fn invalid_server(name: &str, reason: impl Into<String>) -> ConfigError {
    ConfigError::InvalidServer {
        name: name.to_owned(),
        reason: reason.into(),
    }
}

fn redact_command_args(cmd: &[String]) -> Vec<&str> {
    if let Some((program, args)) = cmd.split_first() {
        if args.is_empty() {
            vec![program.as_str()]
        } else {
            vec![program.as_str(), "[REDACTED]"]
        }
    } else {
        Vec::new()
    }
}

fn is_empty_path(path: &Path) -> bool {
    path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn format_toml_parse_error(input: &str, err: &toml::de::Error) -> String {
    let message = redact_serde_string_literals(err.message());
    match err.span() {
        Some(span) => {
            let (line, col) = line_col_at_offset(input, span.start);
            format!("line {line}, column {col}: {message}")
        }
        None => message,
    }
}

pub(crate) fn redact_serde_string_literals(message: &str) -> String {
    const PREFIX: &str = "string \"";
    let mut out = String::with_capacity(message.len());
    let mut rest = message;

    while let Some(pos) = rest.find(PREFIX) {
        out.push_str(&rest[..pos]);
        out.push_str("string \"<redacted>\"");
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

fn split_cli_spec(spec: &str) -> Result<(&str, &str), ConfigError> {
    let Some((name, value)) = spec.split_once('=') else {
        return Err(ConfigError::InvalidCliSpec(spec.to_owned()));
    };
    let name = name.trim();
    let value = value.trim();
    if name.is_empty() || value.is_empty() {
        return Err(ConfigError::InvalidCliSpec(spec.to_owned()));
    }
    Ok((name, value))
}

#[cfg(test)]
mod tests;
