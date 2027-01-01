//! Headless `ox run --daemon` execution, `ox acp --daemon` stdio bridge, and stream frame handling.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use ox_acp::{CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL, encode_user_attachment_content};
use ox_core::attachments::load_attachment_from_path;
use ox_daemon::{DaemonClient, DaemonFrame, SessionForkParams};
use ox_jsonrpc::LineReader;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;

use crate::RunArgs;
use crate::runtime::{resolve_workdir, wait_for_shutdown_signal};
use crate::sessions::SessionMode;

/// Runs `ox run` through the local session host daemon (supporting `--detach`).
pub(crate) async fn run_headless_via_daemon(
    args: RunArgs,
    socket_path: &Path,
    attachment_max_bytes: usize,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
    let explicit_cwd = args.workspace.cwd.is_some();
    let workdir = resolve_workdir(args.workspace.cwd.clone())?;
    let prompt_blocks =
        build_daemon_prompt_blocks(&args.prompt, &args.attach, attachment_max_bytes)?;
    let mut client = DaemonClient::connect_or_autostart(socket_path, None, &[]).await?;
    _ = client.initialize(None).await?;

    let session_id = open_or_create_daemon_session(
        &mut client,
        args.session.to_mode(),
        &workdir,
        explicit_cwd,
        &mut stderr,
    )
    .await?;
    if let Err(err) = apply_daemon_run_config_options(&mut client, &session_id, &args).await {
        _ = client.session_close(&session_id, true).await;
        _ = client.close_connection().await;
        return Err(err);
    }

    let prompt_req_id = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }),
        )
        .await?;

    if args.detach {
        writeln!(stdout, "{session_id}")?;
        stdout.flush()?;
        writeln!(stderr, "[session] {session_id} (detached)")?;
        _ = client.detach(&session_id).await;
        _ = client.close_connection().await;
        return Ok(());
    }

    let mut stream = DaemonStreamOutput::new(stdout, stderr);
    let outcome = await_daemon_prompt(
        &mut client,
        &session_id,
        &prompt_req_id,
        &mut stream,
        wait_for_shutdown_signal(),
    )
    .await;

    _ = client.session_close(&session_id, true).await;
    _ = client.close_connection().await;
    outcome
}

fn build_daemon_prompt_blocks(
    prompt: &str,
    attach: &[PathBuf],
    attachment_max_bytes: usize,
) -> Result<Vec<Value>> {
    let mut blocks = vec![json!({ "type": "text", "text": prompt })];
    for attach_path in attach {
        let block = load_attachment_from_path(attach_path, attachment_max_bytes)?;
        if let ox_core::message::ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } = block
            && let Some(encoded) =
                encode_user_attachment_content(&media_type, filename.as_deref(), &source)
        {
            blocks.push(encoded);
        }
    }
    Ok(blocks)
}

async fn open_or_create_daemon_session(
    client: &mut DaemonClient,
    session_mode: Option<SessionMode>,
    workdir: &Path,
    explicit_cwd: bool,
    stderr: &mut impl Write,
) -> Result<String> {
    let cwd = workdir.display().to_string();
    let resolved = match session_mode {
        Some(SessionMode::Continue) => {
            let latest_id = latest_session_id_for_cwd(client, &cwd)
                .await?
                .ok_or_else(|| anyhow!("no prior session found for {cwd} to continue"))?;
            Some(SessionMode::Resume(latest_id))
        }
        Some(SessionMode::ForkLatest) => {
            let latest_id = latest_session_id_for_cwd(client, &cwd)
                .await?
                .ok_or_else(|| anyhow!("no prior session found for {cwd} to fork"))?;
            Some(SessionMode::Fork(latest_id))
        }
        other => other,
    };

    match resolved {
        Some(SessionMode::Resume(id)) => {
            let params = if explicit_cwd {
                json!({ "sessionId": id, "cwd": cwd })
            } else {
                json!({ "sessionId": id })
            };
            _ = client.call("session/resume", params).await?;
            writeln!(stderr, "[session] resumed {id}")?;
            Ok(id)
        }
        Some(SessionMode::Fork(id)) => {
            let res = client
                .session_fork(SessionForkParams {
                    cwd: Some(workdir.to_path_buf()),
                    ..SessionForkParams::new(id)
                })
                .await?;
            let new_id = res.session_id;
            writeln!(stderr, "[session] forked {new_id}")?;
            Ok(new_id)
        }
        _ => {
            let res = client.call("session/new", json!({ "cwd": cwd })).await?;
            let id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
                .to_owned();
            Ok(id)
        }
    }
}

async fn latest_session_id_for_cwd(client: &mut DaemonClient, cwd: &str) -> Result<Option<String>> {
    let res = client.call("session/list", json!({ "cwd": cwd })).await?;
    Ok(res
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

async fn apply_daemon_run_config_options(
    client: &mut DaemonClient,
    session_id: &str,
    args: &RunArgs,
) -> Result<()> {
    if let Some(model) = &args.workspace.provider.model {
        _ = client
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": CONFIG_ID_MODEL,
                    "value": model,
                }),
            )
            .await?;
    }
    if let Some(effort) = args.workspace.provider.reasoning_effort {
        _ = client
            .call(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": CONFIG_ID_THOUGHT_LEVEL,
                    "value": serde_json::to_value(effort)?,
                }),
            )
            .await?;
    }
    if let Some(mode) = args.workspace.mode {
        _ = client
            .call(
                "session/set_mode",
                json!({
                    "sessionId": session_id,
                    "modeId": mode.as_str(),
                }),
            )
            .await?;
    }
    Ok(())
}

async fn await_daemon_prompt<W1: Write, W2: Write>(
    client: &mut DaemonClient,
    session_id: &str,
    prompt_req_id: &Value,
    stream: &mut DaemonStreamOutput<W1, W2>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                stream.finish_line()?;
                _ = client
                    .send_notification("$/cancel_request", json!({ "requestId": prompt_req_id }))
                    .await;
                bail!("interrupted");
            }
            frame = client.next_frame() => {
                let Some(frame) = frame? else {
                    stream.finish_line()?;
                    bail!("daemon closed connection before prompt completed");
                };
                if let DaemonFrame::Response(resp) = &frame
                    && resp.id == *prompt_req_id
                {
                    stream.finish_line()?;
                    if let Some(err) = &resp.error {
                        bail!("{}", err.message);
                    }
                    writeln!(stream.stderr_mut(), "[session] {session_id}")?;
                    return Ok(());
                }
                stream.handle_frame(client, frame, false).await?;
            }
        }
    }
}

pub(super) struct DaemonStreamOutput<O, E> {
    stdout: O,
    stderr: E,
    wrote_text: bool,
    ends_with_newline: bool,
}

impl<O: Write, E: Write> DaemonStreamOutput<O, E> {
    pub(super) fn new(stdout: O, stderr: E) -> Self {
        Self {
            stdout,
            stderr,
            wrote_text: false,
            ends_with_newline: false,
        }
    }

    pub(super) fn stderr_mut(&mut self) -> &mut E {
        &mut self.stderr
    }

    pub(super) fn finish_line(&mut self) -> Result<()> {
        if self.wrote_text && !self.ends_with_newline {
            writeln!(self.stdout)?;
            self.ends_with_newline = true;
        }
        Ok(())
    }

    pub(super) async fn handle_frame(
        &mut self,
        client: &mut DaemonClient,
        frame: DaemonFrame,
        observer: bool,
    ) -> Result<()> {
        match frame {
            DaemonFrame::Notification(notification) if notification.method == "session/update" => {
                let Some(update) = notification.params.as_ref().and_then(|p| p.get("update"))
                else {
                    return Ok(());
                };
                match update.get("sessionUpdate").and_then(Value::as_str) {
                    Some("agent_message_chunk") => {
                        if let Some(text) = update
                            .get("content")
                            .and_then(|c| c.get("text"))
                            .and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            write!(self.stdout, "{text}")?;
                            self.stdout.flush()?;
                            self.wrote_text = true;
                            self.ends_with_newline = text.ends_with('\n');
                        }
                    }
                    Some("tool_call") => {
                        self.finish_line()?;
                        let name = update.get("name").and_then(Value::as_str).unwrap_or("tool");
                        writeln!(self.stderr, "[tool] {name}")?;
                    }
                    Some("tool_call_update")
                        if update.get("status").and_then(Value::as_str) == Some("failed") =>
                    {
                        let title = update
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let raw = update
                            .get("rawOutput")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        writeln!(self.stderr, "[tool:error] {title}: {raw}")?;
                    }
                    _ => {}
                }
            }

            DaemonFrame::Request(req) if req.method == "session/request_permission" => {
                if !observer && let Some(id) = req.id {
                    let title = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("toolCall"))
                        .and_then(|tc| tc.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    writeln!(
                        self.stderr,
                        "[permission] auto-denying non-interactive prompt: {title}"
                    )?;
                    client
                        .send_response(
                            id,
                            json!({
                                "outcome": {
                                    "outcome": "selected",
                                    "optionId": "reject_once",
                                }
                            }),
                        )
                        .await?;
                }
            }

            DaemonFrame::Request(_) | DaemonFrame::Notification(_) | DaemonFrame::Response(_) => {}
        }
        Ok(())
    }
}

/// Runs `ox acp --daemon`: a thin stdio to Unix-socket NDJSON-RPC 2.0 bridge.
///
/// Client EOF or `shutdown` closes only this client connection on the daemon without killing live
/// hosted sessions.
pub(crate) async fn run_acp_daemon_bridge(socket_path: &Path) -> Result<()> {
    let stream = DaemonClient::connect_or_autostart_stream(socket_path, None, &[]).await?;
    bridge_stdio_to_unix(tokio::io::stdin(), tokio::io::stdout(), stream).await
}

/// Bridges NDJSON-RPC lines bidirectionally between `(stdin, stdout)` and a daemon `UnixStream`.
pub(super) async fn bridge_stdio_to_unix<R, W>(
    stdin: R,
    mut stdout: W,
    stream: UnixStream,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let (sock_read, mut sock_write) = stream.into_split();
    let mut stdin_reader = LineReader::new(stdin);
    let mut sock_reader = LineReader::new(sock_read);

    let to_daemon = async {
        while let Some(mut line) = stdin_reader.read_line().await? {
            line.push('\n');
            sock_write.write_all(line.as_bytes()).await?;
            sock_write.flush().await?;
        }
        _ = sock_write.shutdown().await;
        Ok::<(), anyhow::Error>(())
    };

    let from_daemon = async {
        while let Some(mut line) = sock_reader.read_line().await? {
            line.push('\n');
            stdout.write_all(line.as_bytes()).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    };

    tokio::pin!(to_daemon);
    tokio::pin!(from_daemon);

    tokio::select! {
        res_out = &mut from_daemon => res_out,
        res_in = &mut to_daemon => {
            res_in?;
            from_daemon.await
        }
    }
}

#[cfg(test)]
mod tests {
    use ox_jsonrpc::LineReader;
    use tokio::net::UnixListener;

    use super::*;

    #[tokio::test]
    async fn continue_mode_errors_when_no_prior_session_exists_for_cwd() {
        let (_dir, mut client, server) = spawn_fake_daemon(|stream| async move {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            let line = reader.read_line().await.expect("read").expect("request");
            let req: Value = serde_json::from_str(&line).expect("parse request");
            assert_eq!(req["method"], "session/list");
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "sessions": [] },
            });
            write_half
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .expect("write response");
            write_half.flush().await.expect("flush");
        })
        .await;

        let mut stderr = Vec::new();
        let err = open_or_create_daemon_session(
            &mut client,
            Some(SessionMode::Continue),
            Path::new("/home/u/src/app"),
            false,
            &mut stderr,
        )
        .await
        .expect_err("continue without prior session must error");
        assert!(
            err.to_string().contains("no prior session found"),
            "unexpected error: {err}"
        );
        drop(client);
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn resume_omits_cwd_without_explicit_flag_and_includes_it_when_explicit() {
        for explicit_cwd in [false, true] {
            let (_dir, mut client, server) = spawn_fake_daemon(move |stream| async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = LineReader::new(read_half);
                let line = reader.read_line().await.expect("read").expect("request");
                let req: Value = serde_json::from_str(&line).expect("parse request");
                assert_eq!(req["method"], "session/resume");
                assert_eq!(req["params"]["sessionId"], "s-live");
                if explicit_cwd {
                    assert_eq!(req["params"]["cwd"], "/home/u/src/app");
                } else {
                    assert!(
                        req["params"].get("cwd").is_none(),
                        "resume without -C must omit cwd: {req}"
                    );
                }
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "modes": {}, "configOptions": [] },
                });
                write_half
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .expect("write response");
                write_half.flush().await.expect("flush");
            })
            .await;

            let mut stderr = Vec::new();
            let sid = open_or_create_daemon_session(
                &mut client,
                Some(SessionMode::Resume("s-live".to_owned())),
                Path::new("/home/u/src/app"),
                explicit_cwd,
                &mut stderr,
            )
            .await
            .expect("resume session");
            assert_eq!(sid, "s-live");
            drop(client);
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn await_daemon_prompt_sends_scoped_cancel_request_on_shutdown() {
        let (_dir, mut client, server) = spawn_fake_daemon(|stream| async move {
            let (read_half, _write_half) = stream.into_split();
            let mut reader = LineReader::new(read_half);
            let line = reader
                .read_line()
                .await
                .expect("read")
                .expect("cancel notification");
            let frame: Value = serde_json::from_str(&line).expect("parse notification");
            assert_eq!(frame["method"], "$/cancel_request");
            assert_eq!(frame["params"]["requestId"], json!(7));
            assert!(frame.get("id").is_none());
        })
        .await;

        let mut stream = DaemonStreamOutput::new(Vec::new(), Vec::new());
        let err = await_daemon_prompt(
            &mut client,
            "s-interrupt",
            &json!(7),
            &mut stream,
            std::future::ready(()),
        )
        .await
        .expect_err("shutdown must return interrupted error");
        assert!(err.to_string().contains("interrupted"));
        drop(client);
        server.await.expect("server task");
    }

    async fn spawn_fake_daemon<F, Fut>(
        handler: F,
    ) -> (tempfile::TempDir, DaemonClient, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(UnixStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&sock).expect("bind fake daemon");
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            handler(stream).await;
        });
        let client = DaemonClient::connect(&sock)
            .await
            .expect("connect fake daemon");
        (dir, client, task)
    }
}
