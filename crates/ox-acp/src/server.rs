//! Thin single-connection stdio wrapper around [`SessionHost`].

pub(crate) mod protocol;
pub(crate) mod replay;

use std::future::Future;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::host::{SessionFactory, SessionHost, SessionHostConfig};
use crate::{AcpServerConfig, AcpSession, AcpSessionRequest};

struct ChannelSessionFactory {
    tx: mpsc::UnboundedSender<(AcpSessionRequest, oneshot::Sender<Result<AcpSession>>)>,
}

#[async_trait]
impl SessionFactory for ChannelSessionFactory {
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send((req, reply_tx))
            .map_err(|_| anyhow!("session factory closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("session factory dropped"))?
    }
}

pub(crate) async fn serve_stdio<R, W, F, Fut>(
    reader: R,
    writer: W,
    config: AcpServerConfig,
    mut factory: F,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(AcpSessionRequest) -> Fut,
    Fut: Future<Output = Result<AcpSession>>,
{
    let mut host_config = SessionHostConfig::stdio(config.attachment_max_bytes);
    host_config.proxy_client_capabilities = config.proxy_client_capabilities;
    host_config.session_store = config.session_store;

    let (factory_tx, mut factory_rx) = mpsc::unbounded_channel();
    let host = SessionHost::new(
        host_config,
        Arc::new(ChannelSessionFactory { tx: factory_tx }),
    );
    let plugin_lifecycle_rx = config.plugin_lifecycle_rx;

    let serve_fut = async move {
        let res = host
            .serve_connection(reader, writer, None, plugin_lifecycle_rx)
            .await;
        drop(host);
        res
    };
    let pump_fut = async move {
        while let Some((req, reply_tx)) = factory_rx.recv().await {
            _ = reply_tx.send(factory(req).await);
        }
    };

    let (serve_res, ()) = tokio::join!(serve_fut, pump_fut);
    serve_res
}
