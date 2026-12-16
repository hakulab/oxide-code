//! Agent Client Protocol (ACP) stdio frontend for `oxide-code`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio and bridges ACP sessions onto
//! [`ox_core::agent::Agent`].

mod permissions;
mod prompt;
mod server;

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_core::agent::{Agent, PermissionHandler};
use ox_core::session::SessionStore;
use tokio::io::{AsyncRead, AsyncWrite};

/// Configuration for the ACP JSON-RPC 2.0 stdio server.
#[derive(Clone)]
pub struct AcpServerConfig {
    /// Maximum decoded byte size allowed for inline or file-backed prompt attachments.
    pub attachment_max_bytes: usize,
    /// Optional SQLite session store enabling persisted sessions and `session/load`.
    pub session_store: Option<Arc<Mutex<SessionStore>>>,
}

impl AcpServerConfig {
    /// Creates an ephemeral server configuration with no persistent [`SessionStore`].
    #[must_use]
    pub const fn new(attachment_max_bytes: usize) -> Self {
        Self {
            attachment_max_bytes,
            session_store: None,
        }
    }

    /// Attaches a persistent [`SessionStore`], enabling `loadSession` and `session/load`.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<Mutex<SessionStore>>) -> Self {
        self.session_store = Some(store);
        self
    }
}

/// Inputs supplied to the `session/new` and `session/load` factory callback.
pub struct AcpSessionRequest {
    /// ACP session identifier being created or loaded.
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
/// The `factory` closure builds an [`AcpSession`] for each `session/new` or `session/load`
/// request, receiving the session identifier, optional working directory override, and ACP
/// permission handler.
pub async fn run_stdio<F, Fut>(config: AcpServerConfig, factory: F) -> Result<()>
where
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    serve_stdio(tokio::io::stdin(), tokio::io::stdout(), config, factory).await
}

/// Runs the ACP JSON-RPC 2.0 server over arbitrary async streams.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from `reader` and writes responses,
/// `session/request_permission` requests, and `session/update` notifications to `writer` until
/// `shutdown` is received or `reader` reaches EOF.
pub async fn serve_stdio<R, W, F, Fut>(
    reader: R,
    writer: W,
    config: AcpServerConfig,
    factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    server::serve_stdio(reader, writer, config, factory).await
}
