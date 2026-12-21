//! Configuration loading for `ox-plugin-mcp`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{COMMAND_NAME_SEPARATOR, TOOL_NAME_SEPARATOR};

/// Default per-request timeout for MCP server calls (30 seconds).
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Default per-server startup timeout for connecting and discovering tools and prompts (30 seconds).
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 30_000;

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

    /// Returns the effective startup timeout duration for this server.
    pub fn startup_timeout(&self) -> Duration {
        match self {
            Self::Stdio(stdio) => stdio.startup_timeout(),
            Self::Http(http) => http.startup_timeout(),
        }
    }
}

/// Configuration for a stdio MCP server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioServerConfig {
    /// Executable and optional inline arguments, or a single executable when `args` is used.
    pub command: CommandSpec,
    /// Additional arguments appended after `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the server process (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variables loaded from secret files whose trimmed UTF-8 contents provide values.
    #[serde(default)]
    pub env_files: BTreeMap<String, PathBuf>,
    /// Strip `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and their lowercase
    /// counterparts from the child process environment before applying `env` and `env_files`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_proxy: bool,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Per-server startup timeout in milliseconds. Defaults to `timeout_ms`, or 30 seconds.
    pub startup_timeout_ms: Option<u64>,
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
}

impl fmt::Debug for StdioServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .env
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();

        f.debug_struct("StdioServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env)
            .field("env_files", &self.env_files)
            .field("clear_proxy", &self.clear_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("defer_tools", &self.defer_tools)
            .finish()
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
    /// Command printing a bearer token to stdout (args redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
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
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
}

impl fmt::Debug for HttpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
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

        f.debug_struct("HttpServerConfig")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("header_files", &self.header_files)
            .field("bearer_token_file", &self.bearer_token_file)
            .field("auth_command", &redacted_auth_command)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("defer_tools", &self.defer_tools)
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

impl McpConfig {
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
            clear_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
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
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        });
        validate_server(name, &server)?;
        self.servers.insert(name.to_owned(), server);
        Ok(())
    }

    /// Returns whether tools discovered from `server` should be marked deferred.
    pub fn should_defer_tools(&self, server: &McpServerConfig) -> bool {
        server.defer_tools().unwrap_or(self.defer_tools)
    }

    /// Returns a copy of `server` with top-level timeout defaults applied.
    pub fn resolve_server(&self, server: &McpServerConfig) -> McpServerConfig {
        let mut resolved = server.clone();
        let (timeout_ms, startup_timeout_ms) = match &mut resolved {
            McpServerConfig::Stdio(stdio) => (&mut stdio.timeout_ms, &mut stdio.startup_timeout_ms),
            McpServerConfig::Http(http) => (&mut http.timeout_ms, &mut http.startup_timeout_ms),
        };
        *startup_timeout_ms = startup_timeout_ms
            .or(self.startup_timeout_ms)
            .or(*timeout_ms)
            .or(self.timeout_ms);
        *timeout_ms = timeout_ms.or(self.timeout_ms);
        resolved
    }

    /// Validates top-level settings and all configured server entries.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.timeout_ms == Some(0) {
            return Err(ConfigError::InvalidConfig(
                "timeout_ms must be >= 1".to_owned(),
            ));
        }
        if self.startup_timeout_ms == Some(0) {
            return Err(ConfigError::InvalidConfig(
                "startup_timeout_ms must be >= 1".to_owned(),
            ));
        }
        for (name, server) in &self.servers {
            validate_server(name, server)?;
        }
        Ok(())
    }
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

    if stdio.timeout_ms == Some(0) {
        return Err(invalid_server(name, "timeout_ms must be >= 1"));
    }
    if stdio.startup_timeout_ms == Some(0) {
        return Err(invalid_server(name, "startup_timeout_ms must be >= 1"));
    }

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

    for cert_path in &http.extra_ca_certs {
        if is_empty_path(cert_path) {
            return Err(invalid_server(
                name,
                "extra_ca_certs entries must be non-empty paths",
            ));
        }
    }

    if http.timeout_ms == Some(0) {
        return Err(invalid_server(name, "timeout_ms must be >= 1"));
    }
    if http.startup_timeout_ms == Some(0) {
        return Err(invalid_server(name, "startup_timeout_ms must be >= 1"));
    }

    Ok(())
}

fn invalid_server(name: &str, reason: impl Into<String>) -> ConfigError {
    ConfigError::InvalidServer {
        name: name.to_owned(),
        reason: reason.into(),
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
mod tests {
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn stdio_argv_flattens_command_and_args() {
        let single = StdioServerConfig {
            command: CommandSpec::Single("npx".to_owned()),
            args: vec!["-y".to_owned(), "mcp-server".to_owned()],
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        };
        assert_eq!(single.argv(), vec!["npx", "-y", "mcp-server"]);
        assert_eq!(single.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));
        assert_eq!(
            single.startup_timeout(),
            Duration::from_millis(DEFAULT_STARTUP_TIMEOUT_MS)
        );

        let list = StdioServerConfig {
            command: CommandSpec::List(vec!["python3".to_owned(), "-m".to_owned()]),
            args: vec!["server".to_owned()],
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            defer_tools: None,
        };
        assert_eq!(list.argv(), vec!["python3", "-m", "server"]);
        assert_eq!(list.timeout(), Duration::from_millis(5_000));
        assert_eq!(list.startup_timeout(), Duration::from_millis(5_000));

        let custom_startup = StdioServerConfig {
            startup_timeout_ms: Some(2_500),
            ..list
        };
        assert_eq!(custom_startup.timeout(), Duration::from_millis(5_000));
        assert_eq!(
            custom_startup.startup_timeout(),
            Duration::from_millis(2_500)
        );
    }

    #[test]
    fn from_file_loads_toml_and_json() {
        let toml_file = NamedTempFile::with_suffix(".toml").expect("temp toml");
        std::fs::write(
            toml_file.path(),
            indoc! {r#"
                [servers.fs]
                command = ["mcp-fs", "--root", "/tmp"]

                [servers.remote]
                url = "https://mcp.example.com/rpc"
                timeout_ms = 12000
                headers = { Authorization = "Bearer token" }
            "#},
        )
        .expect("write toml");

        let config = McpConfig::from_file(toml_file.path()).expect("parse toml");
        assert_eq!(config.servers.len(), 2);
        assert!(matches!(config.servers["fs"], McpServerConfig::Stdio(_)));
        assert!(matches!(config.servers["remote"], McpServerConfig::Http(_)));

        let json_file = NamedTempFile::with_suffix(".json").expect("temp json");
        std::fs::write(
            json_file.path(),
            indoc! {r#"
                {
                  "mcpServers": {
                    "git": { "command": "uvx", "args": ["mcp-server-git"] }
                  }
                }
            "#},
        )
        .expect("write json");

        let json_config = McpConfig::from_file(json_file.path()).expect("parse json");
        assert_eq!(json_config.servers.len(), 1);
    }

    #[test]
    fn cli_helpers_add_and_validate_servers() {
        let mut config = McpConfig::default();
        config.add_stdio_cli("local=echo hello").expect("add stdio");
        config
            .add_stdio_cli("_docs=echo docs")
            .expect("leading underscore server name is valid");
        config
            .add_http_cli("remote=http://127.0.0.1:8080/mcp")
            .expect("add http");
        let keys: Vec<&str> = config.servers.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["_docs", "local", "remote"]);

        assert!(config.add_stdio_cli("missing_equals").is_err());
        let keys_after: Vec<&str> = config.servers.keys().map(String::as_str).collect();
        assert_eq!(keys_after, vec!["_docs", "local", "remote"]);
    }

    #[test]
    fn defer_tools_defaults_to_true_and_supports_overrides() {
        assert!(McpConfig::default().defer_tools);

        let default_toml: McpConfig = toml::from_str(indoc! {r#"
            [servers.fs]
            command = ["mcp-fs"]

            [servers.eager_http]
            url = "https://mcp.example.com/rpc"
            defer_tools = false
        "#})
        .expect("parse default toml");
        assert!(default_toml.defer_tools);
        assert_eq!(default_toml.servers["fs"].defer_tools(), None);
        assert!(default_toml.should_defer_tools(&default_toml.servers["fs"]));
        assert_eq!(
            default_toml.servers["eager_http"].defer_tools(),
            Some(false)
        );
        assert!(!default_toml.should_defer_tools(&default_toml.servers["eager_http"]));

        let eager_toml: McpConfig = toml::from_str(indoc! {r#"
            defer_tools = false

            [servers.fs]
            command = ["mcp-fs"]

            [servers.deferred_stdio]
            command = ["mcp-git"]
            defer_tools = true

            [servers.eager_http]
            url = "https://mcp.example.com/rpc"
        "#})
        .expect("parse eager toml");
        assert!(!eager_toml.defer_tools);
        assert!(!eager_toml.should_defer_tools(&eager_toml.servers["fs"]));
        assert!(eager_toml.should_defer_tools(&eager_toml.servers["deferred_stdio"]));
        assert!(!eager_toml.should_defer_tools(&eager_toml.servers["eager_http"]));

        let eager_json: McpConfig = serde_json::from_str(indoc! {r#"
            {
              "defer_tools": false,
              "mcpServers": {
                "git": { "command": "uvx", "args": ["mcp-server-git"] },
                "remote": { "url": "https://mcp.example.com/rpc", "defer_tools": true }
              }
            }
        "#})
        .expect("parse eager json");
        assert!(!eager_json.defer_tools);
        assert!(!eager_json.should_defer_tools(&eager_json.servers["git"]));
        assert!(eager_json.should_defer_tools(&eager_json.servers["remote"]));
    }

    #[test]
    fn resolve_server_applies_top_level_timeouts_and_respects_per_server_overrides() {
        let cfg: McpConfig = toml::from_str(indoc! {r#"
            timeout_ms = 60000
            startup_timeout_ms = 15000

            [servers.inherited_stdio]
            command = ["mcp-local"]

            [servers.override_stdio]
            command = ["mcp-local"]
            timeout_ms = 20000
            startup_timeout_ms = 5000

            [servers.inherited_http]
            url = "https://mcp.example.com/rpc"

            [servers.timeout_only_http]
            url = "https://mcp.example.com/rpc"
            timeout_ms = 12000
        "#})
        .expect("parse toml with top-level timeouts");

        let McpServerConfig::Stdio(inherited_stdio) =
            cfg.resolve_server(&cfg.servers["inherited_stdio"])
        else {
            panic!("expected stdio");
        };
        assert_eq!(inherited_stdio.timeout(), Duration::from_secs(60));
        assert_eq!(inherited_stdio.startup_timeout(), Duration::from_secs(15));

        let McpServerConfig::Stdio(override_stdio) =
            cfg.resolve_server(&cfg.servers["override_stdio"])
        else {
            panic!("expected stdio");
        };
        assert_eq!(override_stdio.timeout(), Duration::from_secs(20));
        assert_eq!(override_stdio.startup_timeout(), Duration::from_secs(5));

        let McpServerConfig::Http(inherited_http) =
            cfg.resolve_server(&cfg.servers["inherited_http"])
        else {
            panic!("expected http");
        };
        assert_eq!(inherited_http.timeout(), Duration::from_secs(60));
        assert_eq!(inherited_http.startup_timeout(), Duration::from_secs(15));

        let McpServerConfig::Http(timeout_only_http) =
            cfg.resolve_server(&cfg.servers["timeout_only_http"])
        else {
            panic!("expected http");
        };
        assert_eq!(timeout_only_http.timeout(), Duration::from_secs(12));
        assert_eq!(timeout_only_http.startup_timeout(), Duration::from_secs(15));

        let timeout_only_top: McpConfig = toml::from_str(indoc! {r#"
            timeout_ms = 45000

            [servers.local]
            command = ["mcp-local"]
        "#})
        .expect("parse top-level timeout_ms only");
        let McpServerConfig::Stdio(local) =
            timeout_only_top.resolve_server(&timeout_only_top.servers["local"])
        else {
            panic!("expected stdio");
        };
        assert_eq!(local.timeout(), Duration::from_secs(45));
        assert_eq!(local.startup_timeout(), Duration::from_secs(45));
    }

    #[test]
    fn from_file_parses_enterprise_tls_secret_files_and_proxy_fields() {
        let toml_file = NamedTempFile::with_suffix(".toml").expect("temp toml");
        std::fs::write(
            toml_file.path(),
            indoc! {r#"
                [servers.internal_http]
                url = "https://mcp.corp.internal/rpc"
                extra_ca_certs = ["/etc/ssl/corp-root.pem"]
                no_proxy = true
                bearer_token_file = "/run/secrets/mcp-token"
                header_files = { X-Api-Key = "/run/secrets/mcp-api-key" }
                auth_command = ["corp-auth", "token"]

                [servers.internal_stdio]
                command = ["mcp-local"]
                env_files = { API_TOKEN = "/run/secrets/stdio-token" }
                clear_proxy = true
            "#},
        )
        .expect("write toml");

        let config = McpConfig::from_file(toml_file.path()).expect("parse toml");
        let McpServerConfig::Http(http) = &config.servers["internal_http"] else {
            panic!("expected Http server config");
        };
        assert_eq!(
            http.extra_ca_certs,
            vec![PathBuf::from("/etc/ssl/corp-root.pem")]
        );
        assert!(http.no_proxy);
        assert_eq!(
            http.bearer_token_file,
            Some(PathBuf::from("/run/secrets/mcp-token"))
        );
        assert_eq!(
            http.header_files.get("X-Api-Key"),
            Some(&PathBuf::from("/run/secrets/mcp-api-key"))
        );
        assert_eq!(
            http.auth_command,
            Some(vec!["corp-auth".to_owned(), "token".to_owned()])
        );

        let McpServerConfig::Stdio(stdio) = &config.servers["internal_stdio"] else {
            panic!("expected Stdio server config");
        };
        assert_eq!(
            stdio.env_files.get("API_TOKEN"),
            Some(&PathBuf::from("/run/secrets/stdio-token"))
        );
        assert!(stdio.clear_proxy);
    }

    fn assert_invalid_servers(cases: &[(&str, McpServerConfig)]) {
        for (name, server) in cases {
            let mut servers = BTreeMap::new();
            servers.insert((*name).to_owned(), server.clone());
            let config = McpConfig {
                servers,
                ..McpConfig::default()
            };
            let err = config.validate().expect_err("invalid config should fail");
            assert!(
                matches!(err, ConfigError::InvalidServer { name: ref n, .. } if n == name),
                "unexpected error for `{name}`: {err:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_invalid_stdio_configs() {
        let base_stdio = StdioServerConfig {
            command: CommandSpec::Single("echo".to_owned()),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            clear_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        };

        assert_invalid_servers(&[
            ("", McpServerConfig::Stdio(base_stdio.clone())),
            ("docs_", McpServerConfig::Stdio(base_stdio.clone())),
            ("_", McpServerConfig::Stdio(base_stdio.clone())),
            ("bad__name", McpServerConfig::Stdio(base_stdio.clone())),
            ("bad:name", McpServerConfig::Stdio(base_stdio.clone())),
            (
                "empty_list",
                McpServerConfig::Stdio(StdioServerConfig {
                    command: CommandSpec::List(Vec::new()),
                    ..base_stdio.clone()
                }),
            ),
            (
                "empty_exec",
                McpServerConfig::Stdio(StdioServerConfig {
                    command: CommandSpec::Single(String::new()),
                    ..base_stdio.clone()
                }),
            ),
            (
                "empty_env_file_key",
                McpServerConfig::Stdio(StdioServerConfig {
                    env_files: BTreeMap::from([(" ".to_owned(), PathBuf::from("/tmp/secret"))]),
                    ..base_stdio.clone()
                }),
            ),
            (
                "empty_env_file_path",
                McpServerConfig::Stdio(StdioServerConfig {
                    env_files: BTreeMap::from([("TOKEN".to_owned(), PathBuf::new())]),
                    ..base_stdio.clone()
                }),
            ),
            (
                "zero_timeout_ms",
                McpServerConfig::Stdio(StdioServerConfig {
                    timeout_ms: Some(0),
                    ..base_stdio.clone()
                }),
            ),
            (
                "zero_startup_timeout_ms",
                McpServerConfig::Stdio(StdioServerConfig {
                    startup_timeout_ms: Some(0),
                    ..base_stdio
                }),
            ),
        ]);
    }

    #[test]
    fn validate_rejects_zero_top_level_timeouts() {
        let zero_timeout = McpConfig {
            timeout_ms: Some(0),
            ..McpConfig::default()
        };
        assert!(matches!(
            zero_timeout.validate().expect_err("zero timeout_ms should fail"),
            ConfigError::InvalidConfig(ref msg) if msg.contains("timeout_ms")
        ));

        let zero_startup = McpConfig {
            startup_timeout_ms: Some(0),
            ..McpConfig::default()
        };
        assert!(matches!(
            zero_startup
                .validate()
                .expect_err("zero startup_timeout_ms should fail"),
            ConfigError::InvalidConfig(ref msg) if msg.contains("startup_timeout_ms")
        ));
    }

    #[test]
    fn validate_rejects_invalid_http_configs() {
        let base_http = HttpServerConfig {
            url: "https://mcp.example.com/rpc".to_owned(),
            headers: BTreeMap::new(),
            header_files: BTreeMap::new(),
            bearer_token_file: None,
            auth_command: None,
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        };

        assert_invalid_servers(&[
            (
                "bad_scheme",
                McpServerConfig::Http(HttpServerConfig {
                    url: "ftp://example.com".to_owned(),
                    ..base_http.clone()
                }),
            ),
            (
                "empty_header_file_key",
                McpServerConfig::Http(HttpServerConfig {
                    header_files: BTreeMap::from([(String::new(), PathBuf::from("/tmp/secret"))]),
                    ..base_http.clone()
                }),
            ),
            (
                "empty_header_file_path",
                McpServerConfig::Http(HttpServerConfig {
                    header_files: BTreeMap::from([("X-Key".to_owned(), PathBuf::new())]),
                    ..base_http.clone()
                }),
            ),
            (
                "empty_bearer_token_file",
                McpServerConfig::Http(HttpServerConfig {
                    bearer_token_file: Some(PathBuf::from("  ")),
                    ..base_http.clone()
                }),
            ),
            (
                "empty_auth_command",
                McpServerConfig::Http(HttpServerConfig {
                    auth_command: Some(Vec::new()),
                    ..base_http.clone()
                }),
            ),
            (
                "blank_auth_command_exec",
                McpServerConfig::Http(HttpServerConfig {
                    auth_command: Some(vec!["  ".to_owned()]),
                    ..base_http.clone()
                }),
            ),
            (
                "empty_ca_cert_path",
                McpServerConfig::Http(HttpServerConfig {
                    extra_ca_certs: vec![PathBuf::new()],
                    ..base_http.clone()
                }),
            ),
            (
                "zero_timeout_ms",
                McpServerConfig::Http(HttpServerConfig {
                    timeout_ms: Some(0),
                    ..base_http.clone()
                }),
            ),
            (
                "zero_startup_timeout_ms",
                McpServerConfig::Http(HttpServerConfig {
                    startup_timeout_ms: Some(0),
                    ..base_http
                }),
            ),
        ]);
    }

    #[test]
    fn debug_redacts_inline_secrets_and_auth_command_args() {
        let stdio = StdioServerConfig {
            command: CommandSpec::Single("mcp-server".to_owned()),
            args: Vec::new(),
            env: BTreeMap::from([("API_TOKEN".to_owned(), "super-secret-env".to_owned())]),
            env_files: BTreeMap::from([(
                "OTHER_TOKEN".to_owned(),
                PathBuf::from("/run/secrets/other"),
            )]),
            clear_proxy: true,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        };
        let stdio_rendered = format!("{stdio:?}");
        assert!(!stdio_rendered.contains("super-secret-env"));
        assert!(stdio_rendered.contains("API_TOKEN"));
        assert!(stdio_rendered.contains("[REDACTED]"));
        assert!(stdio_rendered.contains("/run/secrets/other"));
        assert!(stdio_rendered.contains("clear_proxy: true"));

        let http = HttpServerConfig {
            url: "https://mcp.example.com/rpc".to_owned(),
            headers: BTreeMap::from([(
                "Authorization".to_owned(),
                "Bearer super-secret-header".to_owned(),
            )]),
            header_files: BTreeMap::from([(
                "X-Api-Key".to_owned(),
                PathBuf::from("/run/secrets/header"),
            )]),
            bearer_token_file: Some(PathBuf::from("/run/secrets/bearer")),
            auth_command: Some(vec![
                "my-auth-helper".to_owned(),
                "--secret-arg".to_owned(),
                "super-secret-arg".to_owned(),
            ]),
            extra_ca_certs: vec![PathBuf::from("/etc/ssl/corp.pem")],
            no_proxy: true,
            timeout_ms: None,
            startup_timeout_ms: None,
            defer_tools: None,
        };
        let http_rendered = format!("{http:?}");
        assert!(!http_rendered.contains("super-secret-header"));
        assert!(!http_rendered.contains("super-secret-arg"));
        assert!(http_rendered.contains("Authorization"));
        assert!(http_rendered.contains("my-auth-helper"));
        assert!(http_rendered.contains("[REDACTED]"));
        assert!(http_rendered.contains("/run/secrets/header"));
        assert!(http_rendered.contains("/run/secrets/bearer"));
        assert!(http_rendered.contains("/etc/ssl/corp.pem"));
        assert!(http_rendered.contains("no_proxy: true"));

        let prog_only_http = HttpServerConfig {
            headers: BTreeMap::new(),
            auth_command: Some(vec!["auth-helper".to_owned()]),
            ..http
        };
        let prog_only_rendered = format!("{prog_only_http:?}");
        assert!(prog_only_rendered.contains("auth-helper"));
        assert!(!prog_only_rendered.contains("[REDACTED]"));
    }

    #[test]
    fn from_file_redacts_toml_parse_errors() {
        let syntax_file = NamedTempFile::with_suffix(".toml").expect("temp toml");
        std::fs::write(
            syntax_file.path(),
            indoc! {r#"
                [servers.remote]
                url = "https://mcp.example.com/rpc"
                headers = { Authorization = "Bearer SYNTHETIC_SECRET_TOKEN_12345"
            "#},
        )
        .expect("write syntax error toml");

        let syntax_err =
            McpConfig::from_file(syntax_file.path()).expect_err("syntax error toml should fail");
        let syntax_rendered = format!("{syntax_err} / {syntax_err:?}");
        assert!(
            matches!(syntax_err, ConfigError::ParseToml(_)),
            "expected ParseToml, got {syntax_err:?}"
        );
        assert!(
            syntax_rendered.contains("line 3, column"),
            "expected line/col location in `{syntax_rendered}`"
        );
        assert!(
            !syntax_rendered.contains("SYNTHETIC_SECRET_TOKEN_12345"),
            "secret leaked into syntax error: `{syntax_rendered}`"
        );

        let type_file = NamedTempFile::with_suffix(".toml").expect("temp toml");
        std::fs::write(
            type_file.path(),
            indoc! {r#"
                timeout_ms = "SYNTHETIC_SECRET_TOKEN_12345"

                [servers.remote]
                url = "https://mcp.example.com/rpc"
            "#},
        )
        .expect("write type error toml");

        let type_err =
            McpConfig::from_file(type_file.path()).expect_err("type error toml should fail");
        let type_rendered = format!("{type_err} / {type_err:?}");
        assert!(
            matches!(type_err, ConfigError::ParseToml(_)),
            "expected ParseToml, got {type_err:?}"
        );
        assert!(
            type_rendered.contains("line 1, column"),
            "expected line/col location in `{type_rendered}`"
        );
        assert!(
            !type_rendered.contains("SYNTHETIC_SECRET_TOKEN_12345"),
            "secret leaked into type error: `{type_rendered}`"
        );
    }

    #[test]
    fn from_file_redacts_json_parse_errors() {
        let json_file = NamedTempFile::with_suffix(".json").expect("temp json");
        std::fs::write(
            json_file.path(),
            indoc! {r#"
                {
                  "timeout_ms": "SYNTHETIC_SECRET_TOKEN_12345",
                  "mcpServers": {
                    "remote": { "url": "https://mcp.example.com/rpc" }
                  }
                }
            "#},
        )
        .expect("write invalid json");

        let err = McpConfig::from_file(json_file.path()).expect_err("type error json should fail");
        let rendered = format!("{err} / {err:?}");
        assert!(
            matches!(err, ConfigError::ParseJson(_)),
            "expected ParseJson, got {err:?}"
        );
        assert!(
            !rendered.contains("SYNTHETIC_SECRET_TOKEN_12345"),
            "secret leaked into JSON error: `{rendered}`"
        );
        assert!(
            rendered.contains("<redacted>"),
            "expected redaction marker in `{rendered}`"
        );
    }

    #[test]
    fn split_cli_spec_rejects_empty_name_or_value() {
        let cases = ["=cmd", "name=", " = ", "missing_equals"];
        for spec in cases {
            let err = split_cli_spec(spec).expect_err("invalid cli spec should fail");
            assert!(
                matches!(err, ConfigError::InvalidCliSpec(ref raw) if raw == spec),
                "unexpected error for `{spec}`: {err:?}"
            );
        }
    }
}
