//! Configuration loading for `ox-plugin-mcp`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{COMMAND_NAME_SEPARATOR, TOOL_NAME_SEPARATOR};

/// Default per-request timeout for MCP server calls (30 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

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
    ParseJson(#[from] serde_json::Error),
    /// Failed to parse a TOML configuration file.
    #[error("failed to parse TOML config: {0}")]
    ParseToml(#[from] toml::de::Error),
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
    /// Configured MCP servers keyed by namespace name.
    #[serde(default, alias = "mcpServers")]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            defer_tools: default_defer_tools(),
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
}

/// Configuration for a stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioServerConfig {
    /// Executable and optional inline arguments, or a single executable when `args` is used.
    pub command: CommandSpec,
    /// Additional arguments appended after `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the server process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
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
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
    }
}

/// Configuration for a Streamable HTTP MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpServerConfig {
    /// HTTP(S) endpoint URL for JSON-RPC POST requests.
    pub url: String,
    /// Optional HTTP headers attached to every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Per-request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional per-server override for `defer_tools`.
    pub defer_tools: Option<bool>,
}

impl HttpServerConfig {
    /// Returns the effective timeout duration for this server.
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
    }
}

impl McpConfig {
    /// Loads configuration from a JSON or TOML file based on extension (falling back to content).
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
            serde_json::from_str(&raw)?
        } else {
            toml::from_str(&raw)?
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
            timeout_ms: None,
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
            timeout_ms: None,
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

    /// Validates all configured server entries.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, server) in &self.servers {
            validate_server(name, server)?;
        }
        Ok(())
    }
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<(), ConfigError> {
    if name.is_empty()
        || name.contains(TOOL_NAME_SEPARATOR)
        || name.contains(COMMAND_NAME_SEPARATOR)
    {
        return Err(ConfigError::InvalidServer {
            name: name.to_owned(),
            reason: format!(
                "server name must be non-empty and must not contain `{TOOL_NAME_SEPARATOR}` or `{COMMAND_NAME_SEPARATOR}`"
            ),
        });
    }
    match server {
        McpServerConfig::Stdio(stdio) => {
            let argv = stdio.argv();
            if argv.first().is_none_or(String::is_empty) {
                return Err(ConfigError::InvalidServer {
                    name: name.to_owned(),
                    reason: "stdio command must contain an executable".to_owned(),
                });
            }
        }

        McpServerConfig::Http(http) => {
            if !(http.url.starts_with("http://") || http.url.starts_with("https://")) {
                return Err(ConfigError::InvalidServer {
                    name: name.to_owned(),
                    reason: "HTTP server URL must start with http:// or https://".to_owned(),
                });
            }
        }
    }
    Ok(())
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
            timeout_ms: None,
            defer_tools: None,
        };
        assert_eq!(single.argv(), vec!["npx", "-y", "mcp-server"]);
        assert_eq!(single.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));

        let list = StdioServerConfig {
            command: CommandSpec::List(vec!["python3".to_owned(), "-m".to_owned()]),
            args: vec!["server".to_owned()],
            env: BTreeMap::new(),
            timeout_ms: Some(5_000),
            defer_tools: None,
        };
        assert_eq!(list.argv(), vec!["python3", "-m", "server"]);
        assert_eq!(list.timeout(), Duration::from_millis(5_000));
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
    fn from_file_returns_read_file_error_for_missing_path() {
        let missing = Path::new("/nonexistent/ox-plugin-mcp-missing-config.toml");
        let err = McpConfig::from_file(missing).expect_err("missing file should fail");
        assert!(matches!(err, ConfigError::ReadFile { .. }));
    }

    #[test]
    fn cli_helpers_add_and_validate_servers() {
        let mut config = McpConfig::default();
        config.add_stdio_cli("local=echo hello").expect("add stdio");
        config
            .add_http_cli("remote=http://127.0.0.1:8080/mcp")
            .expect("add http");
        assert_eq!(config.servers.len(), 2);

        assert!(config.add_stdio_cli("missing_equals").is_err());
        assert!(config.add_http_cli("bad=ftp://example.com").is_err());
        assert!(config.add_stdio_cli("bad__name=echo hi").is_err());
        assert!(config.add_stdio_cli("bad:name=echo hi").is_err());
        assert_eq!(config.servers.len(), 2);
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

    #[test]
    fn validate_rejects_invalid_server_configs() {
        let stdio = |command: CommandSpec| {
            McpServerConfig::Stdio(StdioServerConfig {
                command,
                args: Vec::new(),
                env: BTreeMap::new(),
                timeout_ms: None,
                defer_tools: None,
            })
        };
        let http = |url: &str| {
            McpServerConfig::Http(HttpServerConfig {
                url: url.to_owned(),
                headers: BTreeMap::new(),
                timeout_ms: None,
                defer_tools: None,
            })
        };

        let cases = [
            ("", stdio(CommandSpec::Single("echo".to_owned()))),
            ("bad__name", stdio(CommandSpec::Single("echo".to_owned()))),
            ("bad:name", stdio(CommandSpec::Single("echo".to_owned()))),
            ("empty_list", stdio(CommandSpec::List(Vec::new()))),
            ("empty_exec", stdio(CommandSpec::Single(String::new()))),
            ("bad_scheme", http("ftp://example.com")),
        ];

        for (name, server) in cases {
            let mut servers = BTreeMap::new();
            servers.insert(name.to_owned(), server);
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
}
