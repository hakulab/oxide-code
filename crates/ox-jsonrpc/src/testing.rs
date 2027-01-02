//! Reusable in-memory duplex JSON-RPC 2.0 client harness for async server tests.

use std::fmt;
use std::io;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;

use crate::{LineReader, Notification, ParsedFrame, Request, Response, parse_frame, write_message};

const DEFAULT_DUPLEX_CAPACITY: usize = 64 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// In-memory duplex JSON-RPC 2.0 client for testing NDJSON server loops.
pub struct DuplexRpcClient {
    reader: LineReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
    timeout: Duration,
}

impl DuplexRpcClient {
    /// Creates a paired client and `(server_read, server_write)` duplex streams.
    #[must_use]
    pub fn pair() -> (Self, ReadHalf<DuplexStream>, WriteHalf<DuplexStream>) {
        let (client_io, server_io) = tokio::io::duplex(DEFAULT_DUPLEX_CAPACITY);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let client = Self {
            reader: LineReader::new(client_read),
            writer: client_write,
            next_id: 1,
            timeout: DEFAULT_TIMEOUT,
        };
        (client, server_read, server_write)
    }

    /// Overrides the per-read timeout used by [`Self::read_frame`] and [`Self::call`].
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Writes raw bytes directly to the server input stream.
    pub async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.write_all(bytes).await?;
        self.writer.flush().await
    }

    /// Serializes and writes any JSON-RPC frame to the server input stream.
    pub async fn write_frame<T: Serialize + ?Sized>(&mut self, frame: &T) -> io::Result<()> {
        write_message(&mut self.writer, frame).await
    }

    /// Sends a JSON-RPC 2.0 request with a freshly allocated ID and returns that ID.
    pub async fn send_request(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let id = json!(self.next_id);
        self.next_id += 1;
        self.send_request_with_id(id.clone(), method, params)
            .await?;
        Ok(id)
    }

    /// Sends a JSON-RPC 2.0 request with an explicit `id`.
    pub async fn send_request_with_id(
        &mut self,
        id: Value,
        method: &str,
        params: Value,
    ) -> io::Result<()> {
        write_message(&mut self.writer, &Request::new(id, method, params)).await
    }

    /// Sends a `$/cancelRequest` notification targeting `id`.
    pub async fn send_cancel(&mut self, id: impl Into<Value>) -> io::Result<()> {
        write_message(&mut self.writer, &Notification::cancel_request(id)).await
    }

    /// Closes the client write half (delivering EOF to the server reader) while keeping the read
    /// half open so the server can flush final frames without hitting `BrokenPipe`.
    pub async fn close_writer(&mut self) -> io::Result<()> {
        self.writer.shutdown().await
    }

    /// Reads the next NDJSON line from the server within the configured timeout, returning `None`
    /// on clean EOF.
    async fn read_line_opt(&mut self) -> io::Result<Option<String>> {
        tokio::time::timeout(self.timeout, self.reader.read_line())
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "timed out reading JSON-RPC frame")
            })?
    }

    /// Reads and parses the next JSON-RPC frame from the server within the configured timeout,
    /// returning `None` on clean EOF.
    pub async fn read_frame_opt(&mut self) -> io::Result<Option<Value>> {
        let Some(line) = self.read_line_opt().await? else {
            return Ok(None);
        };
        serde_json::from_str(&line)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Reads and parses the next JSON-RPC frame from the server within the configured timeout.
    pub async fn read_frame(&mut self) -> io::Result<Value> {
        self.read_frame_opt().await?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "server closed output stream")
        })
    }

    /// Reads the next JSON-RPC frame and classifies it as a [`ParsedFrame`] (request, notification,
    /// or response).
    pub async fn read_parsed_frame(&mut self) -> io::Result<ParsedFrame> {
        let line = self.read_line_opt().await?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "server closed output stream")
        })?;
        parse_frame(&line)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("{err:?}")))
    }

    /// Reads the next JSON-RPC frame and deserializes it as a [`Response`].
    pub async fn read_response(&mut self) -> io::Result<Response> {
        let frame = self.read_frame().await?;
        serde_json::from_value(frame).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Reads the next JSON-RPC frame and deserializes it as a [`Request`].
    pub async fn read_request(&mut self) -> io::Result<Request> {
        let frame = self.read_frame().await?;
        serde_json::from_value(frame).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Reads the next JSON-RPC frame and deserializes it as a [`Notification`].
    pub async fn read_notification(&mut self) -> io::Result<Notification> {
        let frame = self.read_frame().await?;
        serde_json::from_value(frame).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// Sends a JSON-RPC 2.0 request and waits for the matching [`Response`], ignoring intervening
    /// notifications or unrelated frames until the matching ID arrives.
    pub async fn call(&mut self, method: &str, params: Value) -> io::Result<Response> {
        let id = self.send_request(method, params).await?;
        loop {
            let frame = self.read_frame().await?;
            if frame.get("id") == Some(&id) && frame.get("method").is_none() {
                return serde_json::from_value(frame)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
            }
        }
    }

    /// Sends a `"shutdown"` request, awaits its response, drops the client stream, and joins
    /// `server`.
    pub async fn shutdown<E: fmt::Display>(
        mut self,
        server: JoinHandle<Result<(), E>>,
    ) -> io::Result<Response> {
        let timeout = self.timeout;
        let resp = self.call("shutdown", json!({})).await?;
        drop(self);
        tokio::time::timeout(timeout, server)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "server did not exit after shutdown",
                )
            })?
            .map_err(|err| io::Error::other(format!("server task panicked: {err}")))?
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(resp)
    }
}
