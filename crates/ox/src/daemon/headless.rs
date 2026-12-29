//! Headless `ox run --daemon` execution, `ox acp --daemon` stdio bridge, and stream frame handling.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use ox_acp::{CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL, encode_user_attachment_content};
use ox_core::attachments::load_attachment_from_path;
use ox_daemon::{DaemonClient, DaemonFrame};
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
    let workdir = resolve_workdir(args.workspace.cwd.clone())?;
    let prompt_blocks =
        build_daemon_prompt_blocks(&args.prompt, &args.attach, attachment_max_bytes)?;
    let mut client = DaemonClient::connect_or_autostart(socket_path, None, &[]).await?;
    _ = client.initialize(None).await?;

    let (session_id, created_new) =
        open_or_create_daemon_session(&mut client, args.session.to_mode(), &workdir, &mut stderr)
            .await?;
    if let Err(err) = apply_daemon_run_config_options(&mut client, &session_id, &args).await {
        if created_new {
            _ = client
                .call("session/close", json!({ "sessionId": session_id }))
                .await;
        }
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

    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    let mut stream = DaemonStreamOutput::new(stdout, stderr);

    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                stream.finish_line()?;
                _ = client.detach(&session_id).await;
                _ = client.close_connection().await;
                bail!("interrupted");
            }
            frame = client.next_frame() => {
                let Some(frame) = frame? else {
                    stream.finish_line()?;
                    bail!("daemon closed connection before prompt completed");
                };
                if let DaemonFrame::Response(resp) = &frame
                    && resp.id == prompt_req_id
                {
                    stream.finish_line()?;
                    if let Some(err) = &resp.error {
                        _ = client.detach(&session_id).await;
                        _ = client.close_connection().await;
                        bail!("{}", err.message);
                    }
                    writeln!(stream.stderr_mut(), "[session] {session_id}")?;
                    _ = client.detach(&session_id).await;
                    _ = client.close_connection().await;
                    return Ok(());
                }
                stream.handle_frame(&mut client, frame, false).await?;
            }
        }
    }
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
    stderr: &mut impl Write,
) -> Result<(String, bool)> {
    let cwd = workdir.display().to_string();
    let resolved = match session_mode {
        Some(SessionMode::Continue) => latest_session_id_for_cwd(client, &cwd)
            .await?
            .map(SessionMode::Resume),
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
            _ = client
                .call("session/resume", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            writeln!(stderr, "[session] resumed {id}")?;
            Ok((id, false))
        }
        Some(SessionMode::Fork(id)) => {
            let res = client
                .call("session/fork", json!({ "sessionId": id, "cwd": cwd }))
                .await?;
            let new_id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/fork response missing sessionId"))?
                .to_owned();
            writeln!(stderr, "[session] forked {new_id}")?;
            Ok((new_id, true))
        }
        _ => {
            let res = client.call("session/new", json!({ "cwd": cwd })).await?;
            let id = res["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("session/new response missing sessionId"))?
                .to_owned();
            Ok((id, true))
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
