//! Local Unix-socket client for `ox mcp` subcommands.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, Result, anyhow, bail};
use ox_core::plugin::PluginConfig;
use ox_core::trust::TrustDecision;
use ox_jsonrpc::unix::connect_verified;
use ox_jsonrpc::{Request, send_request};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ox_sys::xdg;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::Command;

use crate::runtime::{resolve_config_source, resolve_default_config_path, resolve_workdir};
use crate::workspace::{
    PluginDiscoveryContext, merge_inline_plugin_tables, resolve_effective_plugins_with_ctx,
    resolve_official_plugin_binary, resolve_workspace_trust,
};

/// Resolves the MCP Unix socket path from `--socket` or `OX_MCP_SOCK`.
pub(crate) fn resolve_socket_path(socket: Option<PathBuf>) -> Result<PathBuf> {
    socket.ok_or_else(|| {
        anyhow!("MCP socket path is required. Pass --socket <path> or set OX_MCP_SOCK")
    })
}

/// Authenticates with an OAuth-enabled remote MCP server via a live Unix socket or standalone
/// `ox-plugin-mcp auth <server>` invocation.
pub(crate) async fn run_mcp_auth(
    socket: Option<&Path>,
    server: &str,
    cwd: Option<PathBuf>,
    config_path: Option<PathBuf>,
    mut stdout: impl Write,
) -> Result<()> {
    if let Some(socket_path) = socket {
        let result = call_mcp(
            socket_path,
            "command/invoke",
            json!({
                "name": "mcp",
                "args": format!("auth {server}"),
            }),
        )
        .await?;
        let content = result
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !content.is_empty() {
            stdout.write_all(content.as_bytes())?;
            if !content.ends_with('\n') {
                stdout.write_all(b"\n")?;
            }
            stdout.flush()?;
        }
        return Ok(());
    }

    let workdir = resolve_workdir(cwd)?;
    let trust = resolve_workspace_trust(&workdir, false, false);
    run_mcp_auth_standalone(server, &workdir, trust, config_path, stdout).await
}

async fn run_mcp_auth_standalone(
    server: &str,
    workdir: &Path,
    trust: TrustDecision,
    config_path: Option<PathBuf>,
    stdout: impl Write,
) -> Result<()> {
    let invocation = resolve_standalone_mcp_auth_invocation(workdir, trust, config_path)?;
    execute_standalone_mcp_auth(&invocation, server, stdout).await
}

async fn execute_standalone_mcp_auth(
    invocation: &StandaloneMcpAuthInvocation,
    server: &str,
    mut stdout: impl Write,
) -> Result<()> {
    let payload = match &invocation.inline_config {
        Some(inline_config) => Some(
            serde_json::to_vec(inline_config)
                .context("failed to serialize inline MCP configuration")?,
        ),
        None => None,
    };

    let mut cmd = Command::new(&invocation.binary);
    cmd.args(&invocation.config_args);
    if payload.is_some() {
        cmd.arg("--config-stdin").stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg("auth")
        .arg(server)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child = ProcessGroupChild::spawn(&mut cmd)
        .with_context(|| format!("failed to spawn `{}`", invocation.binary.display()))?;

    let output = match child
        .wait_with_output(payload.as_deref(), None, None)
        .await
        .context("failed to wait for `ox-plugin-mcp auth`")?
    {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut => bail!("`ox-plugin-mcp auth {server}` timed out"),
        ProcessOutput::Cancelled => bail!("`ox-plugin-mcp auth {server}` cancelled"),
    };

    if !output.stdout.is_empty() {
        stdout.write_all(&output.stdout)?;
        stdout.flush()?;
    }

    if !output.status.success() {
        bail!(
            "`ox-plugin-mcp auth {server}` exited with {}",
            output.status
        );
    }

    Ok(())
}

struct StandaloneMcpAuthInvocation {
    binary: PathBuf,
    config_args: Vec<String>,
    inline_config: Option<Value>,
}

fn resolve_standalone_mcp_auth_invocation(
    workdir: &Path,
    trust: TrustDecision,
    config_path: Option<PathBuf>,
) -> Result<StandaloneMcpAuthInvocation> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let xdg_config_home = xdg::config_home();
    let ctx = PluginDiscoveryContext {
        workdir,
        trust,
        exe_dir: exe_dir.as_deref(),
        path_env: path_env.as_deref(),
        xdg_config_home: xdg_config_home.as_deref(),
    };
    let default_config_path = resolve_default_config_path();
    resolve_standalone_mcp_auth_invocation_with_ctx(&ctx, config_path, default_config_path)
}

fn resolve_standalone_mcp_auth_invocation_with_ctx(
    ctx: &PluginDiscoveryContext<'_>,
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> Result<StandaloneMcpAuthInvocation> {
    let mut configured_plugins: Vec<PluginConfig> = Vec::new();

    if let Some(source) = resolve_config_source(config_path, default_config_path) {
        let loaded = source.load().with_context(|| {
            format!(
                "failed to load configuration from {}",
                source.path().display()
            )
        })?;
        configured_plugins.extend(merge_inline_plugin_tables(
            &loaded.config.plugins,
            &loaded.config.mcp,
            &loaded.config.guard,
        )?);
    }

    let effective = resolve_effective_plugins_with_ctx(&configured_plugins, ctx);
    if let Some(mcp_plugin) = effective.into_iter().find(|entry| entry.name == "mcp") {
        let mut iter = mcp_plugin.command.into_iter();
        let binary = iter
            .next()
            .map(PathBuf::from)
            .or_else(|| resolve_official_plugin_binary("mcp"))
            .ok_or_else(|| anyhow!("official plugin binary `ox-plugin-mcp` not found"))?;
        let config_args: Vec<String> = iter.collect();
        let inline_config = (!mcp_plugin.config.is_null()).then_some(mcp_plugin.config);
        return Ok(StandaloneMcpAuthInvocation {
            binary,
            config_args,
            inline_config,
        });
    }

    if ctx.trust != TrustDecision::Allowed && has_project_mcp_config(ctx.workdir) {
        bail!(
            "project-local MCP configuration in `{}` is ignored because the workspace is not trusted; trust the workspace or configure the server in your user config",
            ctx.workdir.join(".ox").display()
        );
    }

    bail!(
        "no MCP configuration found; configure an MCP server in mcp.toml, mcp.json, or config.toml"
    )
}

fn has_project_mcp_config(workdir: &Path) -> bool {
    let dot_ox = workdir.join(".ox");
    dot_ox.join("mcp.toml").is_file() || dot_ox.join("mcp.json").is_file()
}

/// Lists available MCP tools over the given Unix socket.
pub(crate) async fn run_mcp_list(
    socket: &Path,
    json_output: bool,
    mut stdout: impl Write,
) -> Result<()> {
    let result = call_mcp(socket, "tools/list", json!({})).await?;
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("invalid `tools/list` response: missing `tools` array"))?;

    if json_output {
        writeln!(stdout, "{}", serde_json::to_string_pretty(tools)?)?;
        return Ok(());
    }

    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if description.is_empty() {
            writeln!(stdout, "{name}")?;
        } else {
            writeln!(stdout, "{name}\t{description}")?;
        }
    }
    Ok(())
}

/// Calls a single MCP tool over the given Unix socket and writes its output to `stdout`.
pub(crate) async fn run_mcp_call(
    socket: &Path,
    tool: &str,
    arguments: Option<&str>,
    stdin: impl Read + Send + 'static,
    mut stdout: impl Write,
) -> Result<()> {
    let args = match arguments {
        Some(raw) if raw != "-" => parse_tool_arguments(Some(raw), std::io::empty())?,
        _ => tokio::task::spawn_blocking(move || parse_tool_arguments(None, stdin))
            .await
            .context("MCP argument reader task failed")??,
    };
    let result = call_mcp(
        socket,
        "tool/call",
        json!({
            "name": tool,
            "arguments": args,
        }),
    )
    .await?;

    let content = result
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_error = result
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if is_error {
        bail!("{content}");
    }

    if !content.is_empty() {
        stdout.write_all(content.as_bytes())?;
        if !content.ends_with('\n') {
            stdout.write_all(b"\n")?;
        }
        stdout.flush()?;
    }
    Ok(())
}

/// Parses tool arguments from an inline JSON string or stdin when omitted or `-`.
fn parse_tool_arguments(raw: Option<&str>, mut stdin: impl Read) -> Result<Value> {
    let source = match raw {
        Some(arg) if arg != "-" => arg.to_owned(),

        _ => {
            let mut buf = String::new();
            stdin
                .read_to_string(&mut buf)
                .context("failed to read JSON arguments from stdin")?;
            buf
        }
    };

    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }

    let value: Value =
        serde_json::from_str(trimmed).context("MCP tool arguments must be valid JSON")?;
    if !value.is_object() {
        bail!("MCP tool arguments must be a JSON object");
    }
    Ok(value)
}

/// Connects to the MCP Unix socket, verifies peer UID ownership, and invokes a single
/// JSON-RPC 2.0 method.
async fn call_mcp(socket: &Path, method: &str, params: Value) -> Result<Value> {
    let mut stream = connect_verified(socket)
        .await
        .with_context(|| format!("failed to connect to MCP socket {}", socket.display()))?;
    send_rpc_request(&mut stream, method, params).await
}

/// Sends a single NDJSON JSON-RPC 2.0 request and returns the `result` payload.
async fn send_rpc_request<S>(stream: &mut S, method: &str, params: Value) -> Result<Value>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let request = Request::new(1, method, params);
    let response = send_request(&mut reader, &mut write_half, &request)
        .await
        .context("MCP JSON-RPC request failed")?;
    response
        .into_result()
        .map_err(|err| anyhow!("MCP RPC error ({}): {}", err.code, err.message))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use indoc::indoc;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixListener;

    use super::{
        StandaloneMcpAuthInvocation, execute_standalone_mcp_auth, parse_tool_arguments,
        resolve_socket_path, resolve_standalone_mcp_auth_invocation_with_ctx, run_mcp_auth,
        run_mcp_call, run_mcp_list, send_rpc_request,
    };
    use crate::test_support::write_executable;
    use crate::workspace::PluginDiscoveryContext;

    #[tokio::test]
    async fn run_mcp_auth_sends_command_invoke_over_unix_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("auth.sock");
        let server_task = spawn_mock_mcp_server(&sock, 1);

        let mut out = Vec::new();
        run_mcp_auth(Some(&sock), "github", None, None, &mut out)
            .await
            .expect("socket auth");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "invoked mcp: auth github\n"
        );
        server_task.await.expect("server");
    }

    #[test]
    fn standalone_mcp_auth_gates_untrusted_project_and_resolves_trusted_and_inline_configs() {
        let workdir = tempfile::tempdir().expect("workdir");
        let xdg_dir = tempfile::tempdir().expect("xdg");
        let exe_dir = tempfile::tempdir().expect("exe");
        let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");

        let dot_ox = workdir.path().join(".ox");
        std::fs::create_dir_all(&dot_ox).expect("create .ox");
        let project_mcp = dot_ox.join("mcp.toml");
        std::fs::write(
            &project_mcp,
            indoc! {r#"
                [servers.project_srv]
                url = "https://project.example.com/mcp"
            "#},
        )
        .expect("write project mcp.toml");

        let untrusted_ctx = PluginDiscoveryContext {
            workdir: workdir.path(),
            trust: ox_core::trust::TrustDecision::Untrusted,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: Some(xdg_dir.path()),
        };
        let err = resolve_standalone_mcp_auth_invocation_with_ctx(&untrusted_ctx, None, None)
            .err()
            .expect("untrusted project mcp.toml must be rejected");
        assert!(
            err.to_string().contains("not trusted"),
            "expected untrusted workspace message, got: {err:#}"
        );

        let trusted_ctx = PluginDiscoveryContext {
            trust: ox_core::trust::TrustDecision::Allowed,
            ..untrusted_ctx
        };
        let trusted = resolve_standalone_mcp_auth_invocation_with_ctx(&trusted_ctx, None, None)
            .expect("trusted project mcp.toml resolves");
        assert_eq!(trusted.binary, mcp_bin);
        assert_eq!(
            trusted.config_args,
            vec![
                "--config".to_owned(),
                project_mcp.to_string_lossy().into_owned(),
            ]
        );
        assert_eq!(trusted.inline_config, None);

        let user_cfg = xdg_dir.path().join("config.toml");
        std::fs::write(
            &user_cfg,
            indoc! {r#"
                [mcp.servers.inline_srv]
                url = "https://inline.example.com/mcp"
                [mcp.servers.inline_srv.oauth]
                client_id = "cid"
                client_secret = "super-secret-never-in-argv"
            "#},
        )
        .expect("write user config");
        let inline =
            resolve_standalone_mcp_auth_invocation_with_ctx(&untrusted_ctx, Some(user_cfg), None)
                .expect("inline [mcp] config resolves");
        assert_eq!(inline.binary, mcp_bin);
        assert!(
            inline
                .config_args
                .iter()
                .all(|arg| !arg.contains("super-secret-never-in-argv")),
            "secrets must never appear in argv"
        );
        let inline_json = inline
            .inline_config
            .expect("inline config passed via stdin");
        assert_eq!(
            inline_json["servers"]["inline_srv"]["url"],
            "https://inline.example.com/mcp"
        );

        let empty_workdir = tempfile::tempdir().expect("empty workdir");
        let empty_ctx = PluginDiscoveryContext {
            workdir: empty_workdir.path(),
            trust: ox_core::trust::TrustDecision::Allowed,
            exe_dir: Some(exe_dir.path()),
            path_env: None,
            xdg_config_home: Some(xdg_dir.path()),
        };
        let err = resolve_standalone_mcp_auth_invocation_with_ctx(&empty_ctx, None, None)
            .err()
            .expect("missing mcp config must fail");
        assert!(err.to_string().contains("no MCP configuration found"));

        let bad_cfg = xdg_dir.path().join("broken.toml");
        std::fs::write(&bad_cfg, "[mcp\nbroken =").expect("write broken toml");
        let err = resolve_standalone_mcp_auth_invocation_with_ctx(&empty_ctx, Some(bad_cfg), None)
            .err()
            .expect("invalid config must fail");
        assert!(err.to_string().contains("failed to load configuration"));

        assert!(resolve_socket_path(None).is_err());
        assert_eq!(
            resolve_socket_path(Some(PathBuf::from("/tmp/mcp.sock"))).expect("sock"),
            PathBuf::from("/tmp/mcp.sock")
        );
    }

    #[tokio::test]
    async fn execute_standalone_mcp_auth_pipes_inline_config_forwards_stdout_and_reports_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake-mcp-plugin.sh");
        std::fs::write(
            &script,
            indoc! {r#"
                #!/bin/sh
                if [ "$1" = "--fail" ]; then
                  exit 2
                fi
                printf 'args:%s\n' "$*"
                if [ "$1" = "--config-stdin" ]; then
                  printf 'stdin:'
                  cat
                  printf '\n'
                fi
            "#},
        )
        .expect("write script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod script");

        let mut out = Vec::new();
        execute_standalone_mcp_auth(
            &StandaloneMcpAuthInvocation {
                binary: script.clone(),
                config_args: Vec::new(),
                inline_config: Some(json!({"servers": {"s": {"url": "https://s.example/mcp"}}})),
            },
            "s",
            &mut out,
        )
        .await
        .expect("inline config invocation succeeds");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("args:--config-stdin auth s"));
        assert!(text.contains(r#"stdin:{"servers":{"s":{"url":"https://s.example/mcp"}}}"#));

        let mut plain_out = Vec::new();
        execute_standalone_mcp_auth(
            &StandaloneMcpAuthInvocation {
                binary: script.clone(),
                config_args: vec!["--config".to_owned(), "/tmp/mcp.toml".to_owned()],
                inline_config: None,
            },
            "s",
            &mut plain_out,
        )
        .await
        .expect("file config invocation succeeds");
        assert!(
            String::from_utf8(plain_out)
                .expect("utf8")
                .contains("args:--config /tmp/mcp.toml auth s")
        );

        let err = execute_standalone_mcp_auth(
            &StandaloneMcpAuthInvocation {
                binary: script,
                config_args: vec!["--fail".to_owned()],
                inline_config: None,
            },
            "s",
            Vec::new(),
        )
        .await
        .expect_err("non-zero exit must fail");
        assert!(err.to_string().contains("exited with"));

        let missing_err = execute_standalone_mcp_auth(
            &StandaloneMcpAuthInvocation {
                binary: dir.path().join("does-not-exist"),
                config_args: Vec::new(),
                inline_config: None,
            },
            "s",
            Vec::new(),
        )
        .await
        .expect_err("missing binary must fail");
        assert!(missing_err.to_string().contains("failed to spawn"));
    }

    #[tokio::test]
    async fn run_mcp_list_formats_text_and_json_over_unix_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("list.sock");
        let server_task = spawn_mock_mcp_server(&sock, 2);

        let mut list_out = Vec::new();
        run_mcp_list(&sock, false, &mut list_out)
            .await
            .expect("list");
        assert_eq!(
            String::from_utf8(list_out).expect("utf8"),
            indoc! {"
                demo__echo\tEcho input
            "}
        );

        let mut list_json_out = Vec::new();
        run_mcp_list(&sock, true, &mut list_json_out)
            .await
            .expect("list --json");
        let parsed_tools: Value =
            serde_json::from_slice(&list_json_out).expect("valid pretty JSON array");
        assert_eq!(
            parsed_tools,
            json!([{"name": "demo__echo", "description": "Echo input", "input_schema": {}}])
        );

        server_task.await.expect("server");
    }

    #[tokio::test]
    async fn run_mcp_call_handles_newlines_empty_and_errors_over_unix_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("call.sock");
        let server_task = spawn_mock_mcp_server(&sock, 4);

        let mut call_out = Vec::new();
        run_mcp_call(
            &sock,
            "demo__echo",
            None,
            &br#"{"text":"piped"}"#[..],
            &mut call_out,
        )
        .await
        .expect("call without trailing newline");
        assert_eq!(String::from_utf8(call_out).expect("utf8"), "piped\n");

        let mut newline_out = Vec::new();
        run_mcp_call(
            &sock,
            "demo__echo",
            Some(r#"{"text":"already\n"}"#),
            &b""[..],
            &mut newline_out,
        )
        .await
        .expect("call with trailing newline");
        assert_eq!(String::from_utf8(newline_out).expect("utf8"), "already\n");

        let mut empty_out = Vec::new();
        run_mcp_call(
            &sock,
            "demo__echo",
            Some(r#"{"text":""}"#),
            &b""[..],
            &mut empty_out,
        )
        .await
        .expect("call with empty output");
        assert_eq!(empty_out, b"");

        let mut err_out = Vec::new();
        let err = run_mcp_call(&sock, "demo__fail", Some("{}"), &b""[..], &mut err_out)
            .await
            .expect_err("is_error fails");
        assert!(err.to_string().contains("tool failed"));

        server_task.await.expect("server");
    }

    #[test]
    fn parse_tool_arguments_handles_inline_stdin_empty_and_invalid() {
        let valid_cases = [
            ("inline object", Some(r#"{"a":1}"#), "", json!({"a": 1})),
            (
                "dash reads stdin",
                Some("-"),
                "{\"b\":2}\n",
                json!({"b": 2}),
            ),
            (
                "whitespace stdin defaults empty object",
                None,
                "   \n",
                json!({}),
            ),
        ];

        for (label, raw, stdin, expected) in valid_cases {
            assert_eq!(
                parse_tool_arguments(raw, stdin.as_bytes()).expect("valid arguments"),
                expected,
                "valid case: {label}"
            );
        }

        let invalid_cases = [
            ("array instead of object", Some("[1,2]"), "JSON object"),
            ("malformed json", Some("not-json"), "valid JSON"),
        ];

        for (label, raw, expected_err) in invalid_cases {
            let err =
                parse_tool_arguments(raw, &b""[..]).expect_err("invalid arguments should fail");
            assert!(
                err.to_string().contains(expected_err),
                "invalid case `{label}`: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn send_rpc_request_handles_ok_and_error_responses() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut server);
            let mut req = String::new();
            reader.read_line(&mut req).await.expect("read req");
            server
                .write_all(
                    indoc! {r#"
                        {"jsonrpc":"2.0","id":1,"result":{"ok":true}}
                    "#}
                    .as_bytes(),
                )
                .await
                .expect("write ok");
        });

        let result = send_rpc_request(&mut client, "ping", json!({}))
            .await
            .expect("ok response");
        assert_eq!(result, json!({"ok": true}));
        server_task.await.expect("server");

        let (mut client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut server);
            let mut req = String::new();
            reader.read_line(&mut req).await.expect("read req");
            server
                .write_all(
                    indoc! {r#"
                        {"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad params"}}
                    "#}
                    .as_bytes(),
                )
                .await
                .expect("write err");
        });

        let err = send_rpc_request(&mut client, "tool/call", json!({}))
            .await
            .expect_err("rpc error");
        assert!(err.to_string().contains("bad params"));
        server_task.await.expect("server");
    }

    fn spawn_mock_mcp_server(sock: &Path, requests: usize) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(sock).expect("bind");
        tokio::spawn(async move {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let (read_half, mut write_half) = tokio::io::split(&mut stream);
                let mut reader = BufReader::new(read_half);
                let line = ox_jsonrpc::read_line(&mut reader)
                    .await
                    .expect("read")
                    .expect("request line");
                let req = ox_jsonrpc::parse_request(&line).expect("parse request");
                let id = req.id.expect("request id");
                let params = req.params.unwrap_or(Value::Null);
                let result = match req.method.as_str() {
                    "tools/list" => json!({
                        "tools": [
                            {"name": "demo__echo", "description": "Echo input", "input_schema": {}}
                        ]
                    }),

                    "tool/call" if params["name"] == "demo__echo" => json!({
                        "content": params["arguments"]["text"].as_str().unwrap_or(""),
                        "is_error": false
                    }),

                    "command/invoke" => json!({
                        "content": format!("invoked {}: {}", params["name"].as_str().unwrap_or(""), params["args"].as_str().unwrap_or("")),
                        "mode": "markdown"
                    }),

                    _ => json!({
                        "content": "tool failed",
                        "is_error": true
                    }),
                };
                let resp = ox_jsonrpc::Response::ok(id, result);
                ox_jsonrpc::write_message(&mut write_half, &resp)
                    .await
                    .expect("write");
            }
        })
    }
}
