//! NDJSON JSON-RPC 2.0 server loop for private stdio and shared Unix-socket daemon modes.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ox_jsonrpc::{DispatchAction, IncomingRequest, Response, RpcError, parse_params, serve_ndjson};
use ox_sys::socket::{bind_private_unix_listener, serve_unix_socket};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;

use crate::protocol::StatusLineInput;
use crate::render::StatuslineEngine;

/// Default idle timeout before the shared Unix-socket daemon exits with zero active clients.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs the private stdio NDJSON JSON-RPC 2.0 server loop until `shutdown` or EOF.
pub async fn serve_stdio<R, W>(
    reader: R,
    writer: W,
    engine: Arc<StatuslineEngine>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_connection(reader, writer, engine, true).await
}

/// Runs the shared Unix-socket daemon, exiting cleanly if a live daemon already owns `path` or
/// after `idle_timeout` elapses with zero connected clients.
pub async fn serve_socket(
    path: PathBuf,
    idle_timeout: Duration,
    engine: Arc<StatuslineEngine>,
) -> io::Result<()> {
    serve_socket_with_ready(path, idle_timeout, engine, None).await
}

async fn serve_socket_with_ready(
    path: PathBuf,
    idle_timeout: Duration,
    engine: Arc<StatuslineEngine>,
    ready: Option<oneshot::Sender<()>>,
) -> io::Result<()> {
    let (listener, _guard) = match bind_private_unix_listener(&path) {
        Ok(bound) => bound,

        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            if let Some(tx) = ready {
                _ = tx.send(());
            }
            return Ok(());
        }

        Err(err) => return Err(err),
    };

    if let Some(tx) = ready {
        _ = tx.send(());
    }

    serve_unix_socket(listener, Some(idle_timeout), None, move |stream| {
        let engine = Arc::clone(&engine);
        async move {
            let (read_half, write_half) = stream.into_split();
            _ = serve_connection(read_half, write_half, engine, false).await;
        }
    })
    .await
}

async fn serve_connection<R, W>(
    reader: R,
    writer: W,
    engine: Arc<StatuslineEngine>,
    allow_shutdown: bool,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_ndjson(reader, writer, async move |req| {
        dispatch_request(&engine, req, allow_shutdown).await
    })
    .await
}

async fn dispatch_request(
    engine: &StatuslineEngine,
    req: IncomingRequest,
    allow_shutdown: bool,
) -> DispatchAction {
    let IncomingRequest { id, method, params } = req;

    match method.as_str() {
        "render" => {
            let input: StatusLineInput = match parse_params("render", params) {
                Ok(parsed) => parsed,
                Err(err) => return DispatchAction::Reply(Response::err(id, err)),
            };
            match engine.render(&input).await {
                Ok(output) => DispatchAction::Reply(Response::ok_serialize(id, &output)),
                Err(msg) => DispatchAction::Reply(Response::err(id, RpcError::invalid_params(msg))),
            }
        }

        "shutdown" => {
            if allow_shutdown {
                DispatchAction::Shutdown(Response::ok(id, json!({})))
            } else {
                DispatchAction::Reply(Response::err(
                    id,
                    RpcError::invalid_request("shutdown is not permitted over Unix socket"),
                ))
            }
        }

        other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use indoc::formatdoc;
    use ox_jsonrpc::{
        INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, Request, Response, send_request,
    };
    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tokio::io::BufReader;
    use tokio::net::UnixStream;
    use tokio::sync::oneshot;

    use super::{serve_socket, serve_socket_with_ready, serve_stdio};
    use crate::commands::CommandCache;
    use crate::render::StatuslineEngine;

    #[tokio::test]
    async fn stdio_serves_render_unknown_method_and_shutdown() {
        let engine = Arc::new(StatuslineEngine::new());
        let render_req = serde_json::to_string(&Request::new(
            1,
            "render",
            sample_render_params("", &Value::Null),
        ))
        .expect("serialize render");
        let unknown_req = serde_json::to_string(&Request::new(2, "unknown", json!({})))
            .expect("serialize unknown");
        let shutdown_req = serde_json::to_string(&Request::new(3, "shutdown", json!({})))
            .expect("serialize shutdown");
        let input = formatdoc! {"
            {render_req}
            {unknown_req}
            {shutdown_req}
        "};

        let mut output = Vec::new();
        serve_stdio(input.as_bytes(), &mut output, engine)
            .await
            .expect("serve_stdio succeeds");

        let responses: Vec<Response> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse response"))
            .collect();
        assert_eq!(responses.len(), 3);
        let render_result = responses[0].result.as_ref().expect("render result");
        let lines = render_result
            .get("lines")
            .and_then(Value::as_array)
            .expect("lines array");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].as_str().expect("line str").contains("Test Model"));
        assert_eq!(
            render_result.get("regions"),
            Some(&json!([
                {
                    "row": 0,
                    "col": 0,
                    "width": 12,
                    "height": 1,
                    "action": {
                        "type": "slash_command",
                        "command": "/model"
                    }
                },
                {
                    "row": 0,
                    "col": 13,
                    "width": 7,
                    "height": 1,
                    "action": {
                        "type": "slash_command",
                        "command": "/context"
                    }
                }
            ]))
        );
        assert_eq!(
            responses[1].error.as_ref().map(|e| e.code),
            Some(METHOD_NOT_FOUND)
        );
        assert_eq!(responses[2].result, Some(json!({})));
    }

    #[tokio::test]
    async fn stdio_rejects_invalid_render_params_and_config() {
        let engine = Arc::new(StatuslineEngine::new());
        let cases = [
            (
                "invalid_params",
                1,
                json!({ "width": "wide" }),
                "invalid render params",
            ),
            (
                "invalid_config",
                2,
                sample_render_params("", &json!({ "left": ["unknown_segment"] })),
                "invalid statusline config",
            ),
        ];

        let mut input = String::new();
        for &(_, id, ref params, _) in &cases {
            input.push_str(
                &serde_json::to_string(&Request::new(id, "render", params.clone()))
                    .expect("serialize request"),
            );
            input.push('\n');
        }

        let mut output = Vec::new();
        serve_stdio(input.as_bytes(), &mut output, engine)
            .await
            .expect("serve_stdio succeeds");

        let responses: Vec<Response> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse response"))
            .collect();
        assert_eq!(responses.len(), cases.len());

        for ((name, _, _, expected_needle), resp) in cases.iter().zip(responses) {
            let err = resp
                .error
                .unwrap_or_else(|| panic!("case `{name}` should error"));
            assert_eq!(err.code, INVALID_PARAMS, "case `{name}`");
            assert!(
                err.message.contains(expected_needle),
                "case `{name}` expected `{expected_needle}` in `{}`",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn socket_shares_command_cache_rejects_shutdown_and_auto_exits_when_idle() {
        let dir = tempdir().expect("tempdir");
        let sock_dir = dir.path().join("nested");
        let sock_path = sock_dir.join("statusline.sock");
        let counter_file = dir.path().join("hits.txt");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counter.sh");
        let config = json!({
            "left": [
                "model",
                { "command": ["sh", fixture, counter_file, "git"] }
            ],
            "right": []
        });

        let engine = Arc::new(StatuslineEngine::with_cache(
            CommandCache::with_ttl_and_timeout(Duration::from_secs(5), Duration::from_millis(500)),
        ));
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_sock = sock_path.clone();
        let server_task = tokio::spawn(async move {
            serve_socket_with_ready(
                server_sock,
                Duration::from_millis(200),
                engine,
                Some(ready_tx),
            )
            .await
        });

        ready_rx.await.expect("server ready");

        let dir_mode = std::fs::metadata(&sock_dir)
            .expect("sock dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let sock_mode = std::fs::metadata(&sock_path)
            .expect("sock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);

        let cwd = dir.path().to_string_lossy().into_owned();
        let mut client1 = UnixStream::connect(&sock_path)
            .await
            .expect("connect client 1");
        let mut client2 = UnixStream::connect(&sock_path)
            .await
            .expect("connect client 2");

        let render_req = Request::new(1, "render", sample_render_params(&cwd, &config));
        let resp1 = rpc_call(&mut client1, &render_req).await;
        let resp2 = rpc_call(&mut client2, &render_req).await;

        let line1 = resp1.result.expect("result 1")["lines"][0]
            .as_str()
            .expect("line 1")
            .to_owned();
        let line2 = resp2.result.expect("result 2")["lines"][0]
            .as_str()
            .expect("line 2")
            .to_owned();
        assert!(line1.contains("git-1"), "expected git-1 in {line1:?}");
        assert!(
            line2.contains("git-1"),
            "expected cached git-1 in {line2:?}"
        );

        let shutdown_resp = rpc_call(&mut client1, &Request::new(2, "shutdown", json!({}))).await;
        assert_eq!(
            shutdown_resp.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );

        let probe_engine = Arc::new(StatuslineEngine::new());
        serve_socket(sock_path.clone(), Duration::from_secs(5), probe_engine)
            .await
            .expect("second daemon detects live socket and exits cleanly");

        drop(client1);
        drop(client2);

        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("daemon exits after idle timeout")
            .expect("join server task")
            .expect("server exited cleanly");
        assert!(
            !sock_path.exists(),
            "SocketGuard should clean up socket file"
        );
    }

    #[tokio::test]
    async fn serve_socket_rejects_non_socket_path() {
        let dir = tempdir().expect("tempdir");
        let regular_file = dir.path().join("not-a-socket");
        std::fs::write(&regular_file, b"keep").expect("write regular file");

        let engine = Arc::new(StatuslineEngine::new());
        let err = serve_socket(regular_file.clone(), Duration::from_secs(5), engine)
            .await
            .expect_err("non-socket path must return an error");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(regular_file.exists());
    }

    async fn rpc_call(stream: &mut UnixStream, req: &Request) -> Response {
        let (read_half, mut write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        send_request(&mut reader, &mut write_half, req)
            .await
            .expect("send request")
    }

    fn sample_render_params(cwd: &str, config: &Value) -> Value {
        json!({
            "cwd": cwd,
            "model": { "id": "test-model", "display_name": "Test Model" },
            "context": { "used_tokens": 42_000, "window_size": 200_000 },
            "status": "idle",
            "width": 80,
            "expanded": false,
            "config": config,
        })
    }
}
