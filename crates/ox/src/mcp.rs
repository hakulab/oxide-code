//! Local Unix-socket client for `ox mcp` subcommands.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use ox_jsonrpc::{Request, send_request};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::UnixStream;

/// Resolves the MCP Unix socket path from `--socket` or `OX_MCP_SOCK`.
pub(crate) fn resolve_socket_path(socket: Option<PathBuf>) -> Result<PathBuf> {
    socket.ok_or_else(|| {
        anyhow!("MCP socket path is required. Pass --socket <path> or set OX_MCP_SOCK")
    })
}

/// Lists available MCP tools over the given Unix socket.
pub(crate) async fn run_mcp_list(
    socket: &Path,
    json_output: bool,
    mut stdout: impl Write,
) -> Result<()> {
    let mut stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("failed to connect to MCP socket {}", socket.display()))?;
    let result = send_rpc_request(&mut stream, "tools/list", json!({})).await?;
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
    stdin: impl Read,
    mut stdout: impl Write,
) -> Result<()> {
    let args = parse_tool_arguments(arguments, stdin)?;
    let mut stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("failed to connect to MCP socket {}", socket.display()))?;
    let result = send_rpc_request(
        &mut stream,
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
    use indoc::indoc;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    use tokio::net::UnixListener;

    use super::*;

    #[test]
    fn resolve_socket_path_requires_value() {
        assert!(resolve_socket_path(None).is_err());
        assert_eq!(
            resolve_socket_path(Some(PathBuf::from("/tmp/mcp.sock"))).expect("path"),
            PathBuf::from("/tmp/mcp.sock")
        );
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
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read");
                let req: Value = serde_json::from_str(line.trim()).expect("parse");
                let resp = match req["method"].as_str() {
                    Some("tools/list") => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "tools": [
                                {"name": "demo__echo", "description": "Echo input", "input_schema": {}}
                            ]
                        }
                    }),

                    Some("tool/call") if req["params"]["name"] == "demo__echo" => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "content": req["params"]["arguments"]["text"].as_str().unwrap_or(""),
                            "is_error": false
                        }
                    }),

                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "content": "tool failed",
                            "is_error": true
                        }
                    }),
                };
                let mut out = serde_json::to_string(&resp).expect("serialize");
                out.push('\n');
                stream.write_all(out.as_bytes()).await.expect("write");
            }
        })
    }
}
