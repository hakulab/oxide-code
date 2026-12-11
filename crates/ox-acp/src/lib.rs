//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

mod prompt;
mod server;

use std::path::PathBuf;

use anyhow::Result;
use ox_core::agent::Agent;
use tokio::io::{AsyncRead, AsyncWrite};

/// Runs the ACP JSON-RPC 2.0 server on process stdin and stdout.
///
/// The `factory` closure builds an [`Agent`] once per `session/new` request, receiving the
/// session's optional working directory override.
pub async fn run_stdio<F>(attachment_max_bytes: usize, factory: F) -> Result<()>
where
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    serve_stdio(
        tokio::io::stdin(),
        tokio::io::stdout(),
        attachment_max_bytes,
        factory,
    )
    .await
}

/// Runs the ACP JSON-RPC 2.0 server over arbitrary async streams.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses and
/// `session/update` notifications to `writer` until `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F>(
    reader: R,
    writer: W,
    attachment_max_bytes: usize,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Option<PathBuf>) -> Result<Agent>,
{
    server::serve_stdio(reader, writer, attachment_max_bytes, factory).await
}
