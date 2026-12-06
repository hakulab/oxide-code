//! Local Unix-socket client for `ox mcp` subcommands.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(any(unix, test))]
use anyhow::Context as _;
use anyhow::{Result, anyhow, bail};
#[cfg(any(unix, test))]
use serde_json::{Value, json};
#[cfg(any(unix, test))]
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;

/// Resolves the MCP Unix socket path from `--socket` or `OX_MCP_SOCK`.
pub(crate) fn resolve_socket_path(socket: Option<PathBuf>) -> Result<PathBuf> {
    socket.ok_or_else(|| {
        anyhow!("MCP socket path is required. Pass --socket <path> or set OX_MCP_SOCK")
    })
}

/// Lists available MCP tools over the given Unix socket.
#[cfg(unix)]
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

/// Returns an error on non-Unix platforms where Unix domain sockets are unavailable.
#[cfg(not(unix))]
#[expect(clippy::unused_async, reason = "matches the async Unix signature")]
pub(crate) async fn run_mcp_list(
    socket: &Path,
    _json_output: bool,
    _stdout: impl Write,
) -> Result<()> {
    bail!(
        "Unix domain sockets are not supported on this platform: {}",
        socket.display()
    )
}

/// Calls a single MCP tool over the given Unix socket and writes its output to `stdout`.
#[cfg(unix)]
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

/// Returns an error on non-Unix platforms where Unix domain sockets are unavailable.
#[cfg(not(unix))]
#[expect(clippy::unused_async, reason = "matches the async Unix signature")]
pub(crate) async fn run_mcp_call(
    socket: &Path,
    _tool: &str,
    _arguments: Option<&str>,
    _stdin: impl Read,
    _stdout: impl Write,
) -> Result<()> {
    bail!(
        "Unix domain sockets are not supported on this platform: {}",
        socket.display()
    )
}

/// Parses tool arguments from an inline JSON string or stdin when omitted or `-`.
#[cfg(any(unix, test))]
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
#[cfg(any(unix, test))]
async fn send_rpc_request<S>(stream: &mut S, method: &str, params: Value) -> Result<Value>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_string(&request)?;
    encoded.push('\n');
    stream
        .write_all(encoded.as_bytes())
        .await
        .context("failed to write JSON-RPC request")?;
    stream
        .flush()
        .await
        .context("failed to flush JSON-RPC request")?;

    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    let read = reader
        .read_line(&mut line)
        .await
        .context("failed to read JSON-RPC response")?;
    if read == 0 {
        bail!("MCP socket closed before sending a response");
    }

    let response: Value =
        serde_json::from_str(line.trim()).context("invalid JSON-RPC response from MCP socket")?;
    if let Some(err) = response.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown RPC error");
        bail!("MCP RPC error ({code}): {message}");
    }

    response
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("JSON-RPC response missing `result` field"))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    #[cfg(unix)]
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

    #[test]
    fn parse_tool_arguments_handles_inline_stdin_empty_and_invalid() {
        assert_eq!(
            parse_tool_arguments(Some(r#"{"a":1}"#), &b""[..]).expect("inline"),
            json!({"a": 1})
        );
        assert_eq!(
            parse_tool_arguments(
                Some("-"),
                indoc! {r#"
                    {"b":2}
                "#}
                .as_bytes(),
            )
            .expect("dash stdin"),
            json!({"b": 2})
        );
        assert_eq!(
            parse_tool_arguments(None, &b"   \n"[..]).expect("empty stdin"),
            json!({})
        );
        assert!(parse_tool_arguments(Some("[1,2]"), &b""[..]).is_err());
        assert!(parse_tool_arguments(Some("not-json"), &b""[..]).is_err());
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

    #[cfg(unix)]
    #[tokio::test]
    async fn run_mcp_list_and_call_work_over_unix_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("test.sock");
        let listener = UnixListener::bind(&sock).expect("bind");

        let server_task = tokio::spawn(async move {
            for _ in 0..3 {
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
        });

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

        let mut call_out = Vec::new();
        run_mcp_call(
            &sock,
            "demo__echo",
            None,
            &br#"{"text":"piped"}"#[..],
            &mut call_out,
        )
        .await
        .expect("call");
        assert_eq!(String::from_utf8(call_out).expect("utf8"), "piped\n");

        let mut err_out = Vec::new();
        let err = run_mcp_call(&sock, "demo__fail", Some("{}"), &b""[..], &mut err_out)
            .await
            .expect_err("is_error fails");
        assert!(err.to_string().contains("tool failed"));

        server_task.await.expect("server");
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn run_mcp_commands_report_unsupported_on_non_unix() {
        let sock = Path::new("mcp.sock");
        let list_err = run_mcp_list(sock, false, Vec::new())
            .await
            .expect_err("list should fail on non-Unix");
        assert!(list_err.to_string().contains("not supported"));

        let call_err = run_mcp_call(sock, "demo__echo", Some("{}"), &b""[..], Vec::new())
            .await
            .expect_err("call should fail on non-Unix");
        assert!(call_err.to_string().contains("not supported"));
    }
}
