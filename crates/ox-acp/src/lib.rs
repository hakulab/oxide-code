//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

mod permissions;
mod prompt;
mod server;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use ox_core::agent::{Agent, PermissionHandler};
use tokio::io::{AsyncRead, AsyncWrite};

/// Inputs supplied to the `session/new` factory callback.
pub struct AcpSessionRequest {
    /// Newly allocated ACP session identifier.
    pub session_id: String,
    /// Optional working directory override supplied by the ACP client.
    pub cwd: Option<PathBuf>,
    /// Permission handler bridging tool approval requests back over ACP stdio.
    pub permission_handler: Arc<dyn PermissionHandler>,
}

/// Cached per-session [`Agent`] and optional pre-prompt activation callback.
pub struct AcpSession {
    agent: Agent,
    on_prompt: Option<Box<dyn FnMut() + Send>>,
}

impl AcpSession {
    /// Creates a session backed by `agent` with no per-prompt activation callback.
    pub fn new(agent: Agent) -> Self {
        Self {
            agent,
            on_prompt: None,
        }
    }

    /// Sets a callback invoked before the agent runs on each `session/prompt` turn.
    #[must_use]
    pub fn with_on_prompt<F>(mut self, on_prompt: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        self.on_prompt = Some(Box::new(on_prompt));
        self
    }

    pub(crate) fn activate(&mut self) {
        if let Some(hook) = &mut self.on_prompt {
            hook();
        }
    }

    pub(crate) const fn agent(&self) -> &Agent {
        &self.agent
    }

    pub(crate) const fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }
}

/// Runs the ACP JSON-RPC 2.0 server on process stdin and stdout.
///
/// The `factory` closure builds an [`AcpSession`] once per `session/new` request, receiving the
/// allocated session identifier, optional working directory override, and ACP permission handler.
pub async fn run_stdio<F, Fut>(attachment_max_bytes: usize, factory: F) -> Result<()>
where
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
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
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses,
/// `session/request_permission` requests, and `session/update` notifications to `writer` until
/// `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F, Fut>(
    reader: R,
    writer: W,
    attachment_max_bytes: usize,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    server::serve_stdio(reader, writer, attachment_max_bytes, factory).await
}
