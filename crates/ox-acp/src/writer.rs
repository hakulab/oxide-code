//! Single-owner outbound NDJSON writer task and cloneable channel handle for `ox-acp`.

use std::io;

use anyhow::Result;
use ox_core::agent::CancellationToken;
use ox_jsonrpc::{
    Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;

/// Result of queuing a serialized JSON-RPC frame onto the outbound stdio writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStatus {
    /// Frame was accepted by the outbound writer queue.
    Written,
    /// Outbound writer stream is closed.
    Closed,
}

/// Non-blocking result of attempting to enqueue a serialized JSON-RPC line onto an
/// [`OutboundWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrySendStatus {
    /// Frame was accepted without blocking.
    Sent,
    /// Outbound queue is full (slow client).
    Full,
    /// Outbound writer stream is closed.
    Closed,
}

/// Cloneable handle for queuing newline-delimited JSON-RPC frames to the writer task.
#[derive(Clone)]
pub struct OutboundWriter {
    tx: mpsc::Sender<String>,
    output_closed: CancellationToken,
}

impl OutboundWriter {
    /// Creates a paired [`OutboundWriter`], frame receiver, and output-closed token.
    pub fn channel() -> (Self, mpsc::Receiver<String>, CancellationToken) {
        Self::channel_with_capacity(OUTBOUND_CHANNEL_CAPACITY)
    }

    /// Creates a paired [`OutboundWriter`] with an explicit bounded channel capacity.
    pub fn channel_with_capacity(
        capacity: usize,
    ) -> (Self, mpsc::Receiver<String>, CancellationToken) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let output_closed = CancellationToken::new();
        let writer = Self {
            tx,
            output_closed: output_closed.clone(),
        };
        (writer, rx, output_closed)
    }

    /// Returns `true` when the writer loop has exited or encountered a closed pipe.
    pub fn is_closed(&self) -> bool {
        self.output_closed.is_cancelled() || self.tx.is_closed()
    }

    /// Returns a clone of the token cancelled when the outbound stream closes.
    pub fn closed_token(&self) -> CancellationToken {
        self.output_closed.clone()
    }

    /// Attempts to enqueue a pre-serialized JSON line without blocking.
    pub(crate) fn try_send_line(&self, line: String) -> TrySendStatus {
        if self.is_closed() {
            return TrySendStatus::Closed;
        }
        match self.tx.try_send(line) {
            Ok(()) => TrySendStatus::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => TrySendStatus::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => TrySendStatus::Closed,
        }
    }

    /// Enqueues a pre-serialized JSON line, awaiting capacity if the channel is full.
    pub async fn send_raw_line(&self, line: String) -> WriteStatus {
        if self.is_closed() {
            return WriteStatus::Closed;
        }
        tokio::select! {
            biased;
            () = self.output_closed.cancelled() => WriteStatus::Closed,
            res = self.tx.send(line) => if res.is_ok() {
                WriteStatus::Written
            } else {
                WriteStatus::Closed
            },
        }
    }

    /// Serializes `payload` on the caller task and enqueues the JSON line for writing.
    pub async fn send_wire<T: Serialize + ?Sized>(&self, payload: &T) -> Result<WriteStatus> {
        if self.is_closed() {
            return Ok(WriteStatus::Closed);
        }
        let line = serde_json::to_string(payload)?;
        Ok(self.send_raw_line(line).await)
    }

    /// Sends a JSON-RPC success response for `id`.
    pub async fn send_result(&self, id: Value, result: Value) -> Result<WriteStatus> {
        let response = RpcResponse::ok(id, result);
        self.send_wire(&response).await
    }

    /// Sends a JSON-RPC error response when `id` is present, and ignores notifications.
    pub async fn send_error(&self, id: Option<Value>, error: RpcError) -> Result<WriteStatus> {
        let Some(id) = id else {
            return Ok(if self.is_closed() {
                WriteStatus::Closed
            } else {
                WriteStatus::Written
            });
        };
        let response = RpcResponse::err(id, error);
        self.send_wire(&response).await
    }

    /// Sends a `session/update` notification for `session_id`.
    pub async fn send_session_update(
        &self,
        session_id: &str,
        update: Value,
    ) -> Result<WriteStatus> {
        let notification = RpcNotification::new(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": update,
            }),
        );
        self.send_wire(&notification).await
    }

    /// Sends a server-to-client JSON-RPC request.
    pub async fn send_request(&self, request: &RpcRequest) -> Result<WriteStatus> {
        self.send_wire(request).await
    }
}

/// Parses required JSON-RPC method parameters, sending an `-32602` (`invalid_params`) error
/// response via `writer` when `params` is missing or fails to deserialize.
pub async fn parse_required_params<T: DeserializeOwned>(
    writer: &OutboundWriter,
    id: Option<&Value>,
    params: Option<Value>,
) -> Result<Option<T>> {
    let Some(value) = params else {
        _ = writer
            .send_error(id.cloned(), RpcError::invalid_params("missing params"))
            .await?;
        return Ok(None);
    };
    match serde_json::from_value(value) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(err) => {
            _ = writer
                .send_error(
                    id.cloned(),
                    RpcError::invalid_params(format!("invalid params: {err}")),
                )
                .await?;
            Ok(None)
        }
    }
}

/// Parses optional JSON-RPC method parameters, sending an `-32602` (`invalid_params`) error
/// response via `writer` when `params` fails to deserialize.
pub async fn parse_optional_params<T: DeserializeOwned + Default>(
    writer: &OutboundWriter,
    method: &str,
    id: Option<&Value>,
    params: Option<Value>,
) -> Result<Option<T>> {
    match ox_jsonrpc::parse_optional_params(method, params.unwrap_or(Value::Null)) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(err) => {
            _ = writer.send_error(id.cloned(), err).await?;
            Ok(None)
        }
    }
}

/// Drains serialized JSON lines from `rx` into `writer`, flushing after every frame.
///
/// Treats [`io::ErrorKind::BrokenPipe`] and [`io::ErrorKind::ConnectionReset`] as a clean shutdown,
/// cancelling `output_closed` and dropping `rx` so callers stop promptly. Once `close_after_drain`
/// is cancelled, flushes any frames already queued in `rx`, marks `output_closed`, and exits even
/// if background workers still hold cloned [`OutboundWriter`] handles.
pub(crate) async fn run_writer_loop_until<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut rx: mpsc::Receiver<String>,
    output_closed: CancellationToken,
    close_after_drain: CancellationToken,
) -> Result<()> {
    loop {
        let next = tokio::select! {
            biased;
            line = rx.recv() => line,
            () = close_after_drain.cancelled() => {
                while let Ok(line) = rx.try_recv() {
                    if let Err(err) = write_frame(&mut writer, line).await {
                        output_closed.cancel();
                        drop(rx);
                        return classify_writer_error(err);
                    }
                }
                output_closed.cancel();
                drop(rx);
                return Ok(());
            }
        };

        let Some(line) = next else {
            return Ok(());
        };
        if let Err(err) = write_frame(&mut writer, line).await {
            output_closed.cancel();
            drop(rx);
            return classify_writer_error(err);
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, mut line: String) -> io::Result<()> {
    line.push('\n');
    write_and_flush(writer, line.as_bytes()).await
}

fn classify_writer_error(err: io::Error) -> Result<()> {
    if matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    ) {
        return Ok(());
    }
    Err(err.into())
}

async fn write_and_flush<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use ox_core::agent::CancellationToken;
    use serde_json::{Value, json};
    use tokio::io::AsyncWrite;

    use super::{OutboundWriter, WriteStatus, run_writer_loop_until};

    struct BrokenPipeWriter;

    impl AsyncWrite for BrokenPipeWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn writer_loop_drains_queued_frames_on_drop() {
        let (outbound, rx, closed) = OutboundWriter::channel();
        let mut buf = Vec::new();

        let status = outbound
            .send_result(json!(1), json!({ "ok": true }))
            .await
            .expect("send result");
        assert_eq!(status, WriteStatus::Written);
        drop(outbound);

        run_writer_loop_until(&mut buf, rx, closed, CancellationToken::new())
            .await
            .expect("writer exits cleanly");
        let lines: Vec<Value> = String::from_utf8(buf)
            .expect("utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], json!(1));
        assert_eq!(lines[0]["result"], json!({ "ok": true }));
    }

    #[tokio::test]
    async fn writer_loop_marks_output_closed_on_broken_pipe() {
        let (outbound, rx, closed) = OutboundWriter::channel();
        let writer_task = tokio::spawn(run_writer_loop_until(
            BrokenPipeWriter,
            rx,
            closed.clone(),
            CancellationToken::new(),
        ));

        _ = outbound.send_result(json!(1), json!({})).await;
        writer_task.await.expect("join").expect("clean broken pipe");

        assert!(outbound.is_closed());
        assert_eq!(
            outbound
                .send_result(json!(2), json!({}))
                .await
                .expect("closed status"),
            WriteStatus::Closed
        );
    }

    #[tokio::test]
    async fn writer_loop_drains_and_exits_on_close_token_with_live_clones() {
        let (outbound, rx, closed) = OutboundWriter::channel();
        let leaked_clone = outbound.clone();
        let close_after_drain = CancellationToken::new();
        let mut buf = Vec::new();

        _ = outbound
            .send_result(json!(1), json!({ "ok": true }))
            .await
            .expect("send result");
        close_after_drain.cancel();

        run_writer_loop_until(&mut buf, rx, closed, close_after_drain)
            .await
            .expect("writer exits cleanly");
        assert!(leaked_clone.is_closed());
        let lines: Vec<Value> = String::from_utf8(buf)
            .expect("utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["result"], json!({ "ok": true }));
    }
}
