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
        env_commands: BTreeMap::new(),
        clear_proxy: false,
        timeout_ms: None,
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    };
    assert_eq!(single.argv(), vec!["npx", "-y", "mcp-server"]);
    assert_eq!(single.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));
    assert_eq!(
        single.startup_timeout(),
        Duration::from_millis(DEFAULT_STARTUP_TIMEOUT_MS)
    );
    assert_eq!(single.max_list_pages(), DEFAULT_MAX_LIST_PAGES);

    let list = StdioServerConfig {
        command: CommandSpec::List(vec!["python3".to_owned(), "-m".to_owned()]),
        args: vec!["server".to_owned()],
        env: BTreeMap::new(),
        env_files: BTreeMap::new(),
        env_commands: BTreeMap::new(),
        clear_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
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

    let McpServerConfig::Stdio(override_stdio) = cfg.resolve_server(&cfg.servers["override_stdio"])
    else {
        panic!("expected stdio");
    };
    assert_eq!(override_stdio.timeout(), Duration::from_secs(20));
    assert_eq!(override_stdio.startup_timeout(), Duration::from_secs(5));

    let McpServerConfig::Http(inherited_http) = cfg.resolve_server(&cfg.servers["inherited_http"])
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
    assert_eq!(local.max_list_pages(), DEFAULT_MAX_LIST_PAGES);

    let paginated: McpConfig = toml::from_str(indoc! {r#"
        max_list_pages = 12

        [servers.inherited_stdio]
        command = ["mcp-local"]

        [servers.override_http]
        url = "https://mcp.example.com/rpc"
        max_list_pages = 3
    "#})
    .expect("parse pagination config");
    assert_eq!(
        paginated
            .resolve_server(&paginated.servers["inherited_stdio"])
            .max_list_pages(),
        12
    );
    assert_eq!(
        paginated
            .resolve_server(&paginated.servers["override_http"])
            .max_list_pages(),
        3
    );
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
            env_commands = { DYNAMIC_TOKEN = ["corp-auth", "print-token"] }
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
    assert_eq!(
        stdio.env_commands.get("DYNAMIC_TOKEN"),
        Some(&vec!["corp-auth".to_owned(), "print-token".to_owned()])
    );
    assert!(stdio.clear_proxy);
}

#[test]
fn validate_rejects_invalid_stdio_configs() {
    let base_stdio = StdioServerConfig {
        command: CommandSpec::Single("echo".to_owned()),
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
            "empty_env_command_key",
            McpServerConfig::Stdio(StdioServerConfig {
                env_commands: BTreeMap::from([(" ".to_owned(), vec!["echo".to_owned()])]),
                ..base_stdio.clone()
            }),
        ),
        (
            "empty_env_command_argv",
            McpServerConfig::Stdio(StdioServerConfig {
                env_commands: BTreeMap::from([("TOKEN".to_owned(), Vec::new())]),
                ..base_stdio.clone()
            }),
        ),
        (
            "blank_env_command_exec",
            McpServerConfig::Stdio(StdioServerConfig {
                env_commands: BTreeMap::from([("TOKEN".to_owned(), vec!["  ".to_owned()])]),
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
                ..base_stdio.clone()
            }),
        ),
        (
            "zero_max_list_pages",
            McpServerConfig::Stdio(StdioServerConfig {
                max_list_pages: Some(0),
                ..base_stdio
            }),
        ),
    ]);
}

#[test]
fn validate_rejects_zero_top_level_timeouts_and_max_list_pages() {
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

    let zero_pages = McpConfig {
        max_list_pages: Some(0),
        ..McpConfig::default()
    };
    assert!(matches!(
        zero_pages
            .validate()
            .expect_err("zero max_list_pages should fail"),
        ConfigError::InvalidConfig(ref msg) if msg.contains("max_list_pages")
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
        auth_command_ttl_secs: None,
        oauth: None,
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: None,
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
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
                ..base_http.clone()
            }),
        ),
        (
            "zero_max_list_pages",
            McpServerConfig::Http(HttpServerConfig {
                max_list_pages: Some(0),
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
        env_commands: BTreeMap::from([
            (
                "CMD_WITH_ARGS".to_owned(),
                vec![
                    "env-helper".to_owned(),
                    "--token".to_owned(),
                    "super-secret-cmd-arg".to_owned(),
                ],
            ),
            ("CMD_PROG_ONLY".to_owned(), vec!["bare-helper".to_owned()]),
        ]),
        clear_proxy: true,
        timeout_ms: None,
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    };
    let stdio_rendered = format!("{stdio:?}");
    assert!(!stdio_rendered.contains("super-secret-env"));
    assert!(!stdio_rendered.contains("super-secret-cmd-arg"));
    assert!(stdio_rendered.contains("API_TOKEN"));
    assert!(stdio_rendered.contains("CMD_WITH_ARGS"));
    assert!(stdio_rendered.contains("env-helper"));
    assert!(stdio_rendered.contains("bare-helper"));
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
        auth_command_ttl_secs: None,
        oauth: Some(OAuthConfig {
            client_id: Some("cid-visible".to_owned()),
            client_secret: Some("super-secret-oauth-client".to_owned()),
            client_secret_file: None,
            scopes: vec!["read".to_owned()],
            authorization_server: None,
        }),
        extra_ca_certs: vec![PathBuf::from("/etc/ssl/corp.pem")],
        no_proxy: true,
        timeout_ms: None,
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    };
    let http_rendered = format!("{http:?}");
    assert!(!http_rendered.contains("super-secret-header"));
    assert!(!http_rendered.contains("super-secret-arg"));
    assert!(!http_rendered.contains("super-secret-oauth-client"));
    assert!(http_rendered.contains("cid-visible"));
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
        oauth: None,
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

    let type_err = McpConfig::from_file(type_file.path()).expect_err("type error toml should fail");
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

#[test]
fn parses_and_validates_oauth_auth_command_ttl_and_subagent_only() {
    let valid_toml = NamedTempFile::with_suffix(".toml").expect("temp toml");
    std::fs::write(
        valid_toml.path(),
        indoc! {r#"
            [servers.remote]
            url = "https://mcp.example.com/rpc"
            auth_command = ["my-token-helper"]
            auth_command_ttl_secs = 300
            subagent_only = true

            [servers.remote.oauth]
            client_id = "ox-client"
            scopes = ["mcp:read", "mcp:write"]
            authorization_server = "https://auth.example.com"

            [servers.local]
            command = ["mock-mcp"]
            subagent_only = true
        "#},
    )
    .expect("write valid toml");

    let cfg =
        McpConfig::from_file(valid_toml.path()).expect("valid OAuth and subagent_only config");
    assert!(cfg.servers["remote"].subagent_only());
    assert!(cfg.servers["local"].subagent_only());
    match &cfg.servers["remote"] {
        McpServerConfig::Http(http) => {
            assert_eq!(http.auth_command_ttl_secs, Some(300));
            let oauth = http.oauth.as_ref().expect("oauth parsed");
            assert_eq!(oauth.client_id.as_deref(), Some("ox-client"));
            assert_eq!(oauth.scopes, vec!["mcp:read", "mcp:write"]);
            assert_eq!(
                oauth.authorization_server.as_deref(),
                Some("https://auth.example.com")
            );
        }
        McpServerConfig::Stdio(_) => panic!("expected http"),
    }

    for (label, body, expected) in [
        (
            "zero auth_command_ttl_secs",
            indoc! {r#"
                [servers.bad]
                url = "https://mcp.example.com/rpc"
                auth_command = ["tok"]
                auth_command_ttl_secs = 0
            "#},
            "auth_command_ttl_secs must be >= 1",
        ),
        (
            "blank oauth client_id",
            indoc! {r#"
                [servers.bad]
                url = "https://mcp.example.com/rpc"
                [servers.bad.oauth]
                client_id = "  "
            "#},
            "oauth.client_id must be non-empty",
        ),
        (
            "bad oauth issuer scheme",
            indoc! {r#"
                [servers.bad]
                url = "https://mcp.example.com/rpc"
                [servers.bad.oauth]
                authorization_server = "ftp://auth.example.com"
            "#},
            "oauth.authorization_server must start with http:// or https://",
        ),
    ] {
        let f = NamedTempFile::with_suffix(".toml").expect("temp invalid");
        std::fs::write(f.path(), body).expect("write invalid");
        let err = McpConfig::from_file(f.path()).expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "{label}: expected `{expected}`, got `{err}`"
        );
    }
}

#[test]
fn merge_json_overlay_preserves_defer_tools_when_omitted_and_redacts_errors() {
    let mut cfg = McpConfig {
        defer_tools: false,
        timeout_ms: Some(10_000),
        ..McpConfig::default()
    };
    cfg.merge_json_overlay(r#"{"servers":{"remote":{"url":"https://mcp.example.com/rpc"}}}"#)
        .expect("merge overlay without defer_tools");
    assert!(
        !cfg.defer_tools,
        "omitted defer_tools in JSON overlay must not overwrite existing false"
    );
    assert_eq!(cfg.timeout_ms, Some(10_000));
    assert!(cfg.servers.contains_key("remote"));

    cfg.merge_json_overlay(r#"{"defer_tools":true,"timeout_ms":20000}"#)
        .expect("merge overlay overriding defer_tools");
    assert!(cfg.defer_tools);
    assert_eq!(cfg.timeout_ms, Some(20_000));

    let err = cfg
        .merge_json_overlay(r#"{"timeout_ms":"super-secret-token"}"#)
        .expect_err("invalid type must fail");
    assert!(
        !err.to_string().contains("super-secret-token"),
        "JSON overlay error must redact string literals: {err}"
    );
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
