//! Bidirectional server-to-client JSON-RPC 2.0 request bridge for ACP capability calls.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ox_core::agent::CancellationToken;
use ox_jsonrpc::{
    Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::writer::{OutboundWriter, WriteStatus};

/// Prefix applied to all server-originated capability RPC request IDs.
pub(crate) const CLIENT_RPC_ID_PREFIX: &str = "ox-rpc-";

/// Default timeout for bounded client capability RPCs such as `fs/*` and `terminal/create`.
pub(crate) const DEFAULT_CLIENT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

const CANCEL_REQUEST_METHOD: &str = "$/cancel_request";

/// Errors produced by server-to-client ACP capability RPC calls.
#[derive(Debug, Error)]
pub(crate) enum ClientRpcError {
    /// The ACP client returned a JSON-RPC error response.
    #[error("client RPC error ({}): {}", .0.code, .0.message)]
    Rpc(RpcError),
    /// The call was cancelled locally or by session teardown.
    #[error("client RPC cancelled")]
    Cancelled,
    /// The call did not receive a response within its configured timeout.
    #[error("client RPC timed out after {}s", .0.as_secs())]
    Timeout(Duration),
    /// The ACP stdio connection closed before a response arrived.
    #[error("ACP connection closed")]
    Closed,
}

struct PendingRpcEntry {
    session_id: String,
    tx: oneshot::Sender<Result<Value, ClientRpcError>>,
}

/// Thread-safe registry matching incoming client JSON-RPC responses to in-flight server requests.
#[derive(Default)]
pub(crate) struct PendingClientRpcRegistry {
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, PendingRpcEntry>>,
}

impl PendingClientRpcRegistry {
    /// Creates an empty pending RPC registry.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn insert(
        &self,
        session_id: &str,
    ) -> (String, oneshot::Receiver<Result<Value, ClientRpcError>>) {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("{CLIENT_RPC_ID_PREFIX}{seq}");
        let (tx, rx) = oneshot::channel();
        lock_unpoisoned(&self.pending).insert(
            id.clone(),
            PendingRpcEntry {
                session_id: session_id.to_owned(),
                tx,
            },
        );
        (id, rx)
    }

    fn remove(&self, id: &str) {
        lock_unpoisoned(&self.pending).remove(id);
    }

    /// Resolves a matching pending request from an incoming client [`RpcResponse`].
    ///
    /// Returns `true` when `resp.id` matched a pending server-to-client RPC call.
    pub(crate) fn resolve(&self, resp: RpcResponse) -> bool {
        let Some(id_str) = resp.id.as_str() else {
            return false;
        };
        let Some(entry) = lock_unpoisoned(&self.pending).remove(id_str) else {
            return false;
        };
        let outcome = match resp.error {
            Some(err) => Err(ClientRpcError::Rpc(err)),
            None => Ok(resp.result.unwrap_or(Value::Null)),
        };
        _ = entry.tx.send(outcome);
        true
    }

    /// Cancels all pending RPC calls belonging to `session_id`.
    pub(crate) fn cancel_for_session(&self, session_id: &str) {
        let matching: Vec<PendingRpcEntry> = {
            let mut guard = lock_unpoisoned(&self.pending);
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, v)| v.session_id == session_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        for entry in matching {
            _ = entry.tx.send(Err(ClientRpcError::Cancelled));
        }
    }

    /// Fails all pending RPC calls with [`ClientRpcError::Closed`].
    pub(crate) fn cancel_all(&self) {
        let entries: Vec<PendingRpcEntry> = {
            let mut guard = lock_unpoisoned(&self.pending);
            guard.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            _ = entry.tx.send(Err(ClientRpcError::Closed));
        }
    }
}

struct PendingRpcGuard<'a> {
    registry: &'a PendingClientRpcRegistry,
    id: String,
}

impl Drop for PendingRpcGuard<'_> {
    fn drop(&mut self) {
        self.registry.remove(&self.id);
    }
}

/// Session-scoped handle for sending JSON-RPC 2.0 requests to the ACP client.
#[derive(Clone)]
pub(crate) struct ClientRpcHandle {
    session_id: String,
    writer: OutboundWriter,
    registry: std::sync::Arc<PendingClientRpcRegistry>,
}

impl ClientRpcHandle {
    /// Creates a new handle bound to `session_id`.
    pub(crate) fn new(
        session_id: String,
        writer: OutboundWriter,
        registry: std::sync::Arc<PendingClientRpcRegistry>,
    ) -> Self {
        Self {
            session_id,
            writer,
            registry,
        }
    }

    /// Returns the ACP session ID associated with this handle.
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Sends a server-to-client JSON-RPC request and awaits its response, cancellation, timeout,
    /// or stream closure.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
        timeout: Option<Duration>,
    ) -> Result<Value, ClientRpcError> {
        if cancel.is_cancelled() {
            return Err(ClientRpcError::Cancelled);
        }
        if self.writer.is_closed() {
            return Err(ClientRpcError::Closed);
        }

        let (id, mut rx) = self.registry.insert(&self.session_id);
        let _guard = PendingRpcGuard {
            registry: &self.registry,
            id: id.clone(),
        };

        let request = RpcRequest::new(Value::String(id.clone()), method, params);
        match self.writer.send_request(&request).await {
            Ok(WriteStatus::Written) => {}
            Ok(WriteStatus::Closed) | Err(_) => return Err(ClientRpcError::Closed),
        }

        let output_closed = self.writer.closed_token();
        tokio::select! {
            biased;
            () = output_closed.cancelled() => Err(ClientRpcError::Closed),
            () = cancel.cancelled() => {
                self.send_cancel_best_effort(&id).await;
                Err(ClientRpcError::Cancelled)
            }
            res = &mut rx => res.unwrap_or(Err(ClientRpcError::Cancelled)),
            () = sleep_or_pending(timeout) => {
                self.send_cancel_best_effort(&id).await;
                Err(ClientRpcError::Timeout(timeout.unwrap_or_default()))
            }
        }
    }

    async fn send_cancel_best_effort(&self, id: &str) {
        if self.writer.is_closed() {
            return;
        }
        let notification = RpcNotification::new(CANCEL_REQUEST_METHOD, json!({ "requestId": id }));
        _ = self.writer.send_wire(&notification).await;
    }
}

async fn sleep_or_pending(timeout: Option<Duration>) {
    match timeout {
        Some(duration) => tokio::time::sleep(duration).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use ox_core::agent::CancellationToken;
    use ox_jsonrpc::{Response as RpcResponse, RpcError};
    use serde_json::{Value, json};

    use super::{CLIENT_RPC_ID_PREFIX, ClientRpcError, ClientRpcHandle, PendingClientRpcRegistry};
    use crate::writer::OutboundWriter;

    #[tokio::test]
    async fn client_rpc_resolves_success_and_error_responses() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let handle = ClientRpcHandle::new("session-1".to_owned(), writer, Arc::clone(&registry));
        let cancel = CancellationToken::new();

        let call_task = tokio::spawn({
            let handle = handle.clone();
            let cancel = cancel.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({ "path": "a.txt" }),
                        &cancel,
                        None,
                    )
                    .await
            }
        });

        let raw = out_rx.recv().await.expect("outbound request");
        let parsed: Value = serde_json::from_str(&raw).expect("json");
        let id = parsed["id"].as_str().expect("string id").to_owned();
        assert!(id.starts_with(CLIENT_RPC_ID_PREFIX));
        assert_eq!(parsed["method"], "fs/read_text_file");

        assert!(registry.resolve(RpcResponse::ok(json!(id), json!({ "content": "hi" }))));
        let result = call_task.await.expect("join").expect("ok");
        assert_eq!(result, json!({ "content": "hi" }));

        let err_task = tokio::spawn({
            let handle = handle.clone();
            let cancel = cancel.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({ "path": "missing" }),
                        &cancel,
                        None,
                    )
                    .await
            }
        });

        let raw2 = out_rx.recv().await.expect("second outbound request");
        let parsed2: Value = serde_json::from_str(&raw2).expect("json");
        let id2 = parsed2["id"].as_str().expect("string id").to_owned();
        assert!(registry.resolve(RpcResponse::err(
            json!(id2),
            RpcError::invalid_params("not found")
        )));
        let err = err_task.await.expect("join").expect_err("rpc error");
        assert!(matches!(err, ClientRpcError::Rpc(rpc) if rpc.message == "not found"));
    }

    #[tokio::test]
    async fn client_rpc_sends_cancel_notification_on_cancel_and_timeout() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let handle = ClientRpcHandle::new("session-1".to_owned(), writer, Arc::clone(&registry));

        let cancel = CancellationToken::new();
        let call_task = tokio::spawn({
            let handle = handle.clone();
            let cancel = cancel.clone();
            async move {
                handle
                    .call("terminal/wait_for_exit", json!({}), &cancel, None)
                    .await
            }
        });

        let req_raw = out_rx.recv().await.expect("request");
        let req_id = serde_json::from_str::<Value>(&req_raw).expect("json")["id"]
            .as_str()
            .expect("id")
            .to_owned();

        cancel.cancel();
        let err = call_task.await.expect("join").expect_err("cancelled");
        assert!(matches!(err, ClientRpcError::Cancelled));

        let cancel_raw = out_rx.recv().await.expect("cancel notification");
        let cancel_json: Value = serde_json::from_str(&cancel_raw).expect("json");
        assert_eq!(cancel_json["method"], "$/cancel_request");
        assert_eq!(cancel_json["params"]["requestId"], req_id);

        let timeout_err = handle
            .call(
                "fs/read_text_file",
                json!({}),
                &CancellationToken::new(),
                Some(Duration::from_millis(20)),
            )
            .await
            .expect_err("timeout");
        assert!(matches!(timeout_err, ClientRpcError::Timeout(_)));
    }
}
