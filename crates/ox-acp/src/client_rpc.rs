//! Bidirectional server-to-client JSON-RPC 2.0 request bridge for ACP capability calls.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ox_core::agent::CancellationToken;
use ox_jsonrpc::{
    Notification as RpcNotification, Request as RpcRequest, Response as RpcResponse, RpcError,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::ACP_CANCEL_REQUEST_METHOD;
use crate::writer::{OutboundWriter, WriteStatus};

/// Prefix applied to all server-originated capability RPC request IDs.
pub(crate) const CLIENT_RPC_ID_PREFIX: &str = "ox-rpc-";

/// Default timeout for bounded client capability RPCs such as `fs/*` and `terminal/create`.
pub(crate) const DEFAULT_CLIENT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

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
    closed: AtomicBool,
    closed_sessions: Mutex<HashSet<String>>,
    pending: Mutex<HashMap<String, PendingRpcEntry>>,
}

impl PendingClientRpcRegistry {
    /// Creates an empty pending RPC registry.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Re-enables client RPCs for `session_id` when a previously closed session is reopened.
    pub(crate) fn reopen_session(&self, session_id: &str) {
        lock_unpoisoned(&self.closed_sessions).remove(session_id);
    }

    fn insert(
        &self,
        session_id: &str,
    ) -> Result<(String, oneshot::Receiver<Result<Value, ClientRpcError>>), ClientRpcError> {
        if self.closed.load(Ordering::Acquire)
            || lock_unpoisoned(&self.closed_sessions).contains(session_id)
        {
            return Err(ClientRpcError::Closed);
        }
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("{CLIENT_RPC_ID_PREFIX}{seq}");
        let (tx, rx) = oneshot::channel();
        let mut guard = lock_unpoisoned(&self.pending);
        if self.closed.load(Ordering::Acquire)
            || lock_unpoisoned(&self.closed_sessions).contains(session_id)
        {
            return Err(ClientRpcError::Closed);
        }
        guard.insert(
            id.clone(),
            PendingRpcEntry {
                session_id: session_id.to_owned(),
                tx,
            },
        );
        Ok((id, rx))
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
        self.fail_for_session(session_id, || ClientRpcError::Cancelled);
    }

    /// Marks `session_id` closed so future RPC calls fail fast with [`ClientRpcError::Closed`],
    /// and fails any pending RPC calls for that session.
    pub(crate) fn close_session(&self, session_id: &str) {
        lock_unpoisoned(&self.closed_sessions).insert(session_id.to_owned());
        self.fail_for_session(session_id, || ClientRpcError::Closed);
    }

    /// Marks the registry closed so future RPC calls fail fast, and fails all pending RPC calls
    /// with [`ClientRpcError::Closed`].
    pub(crate) fn cancel_all(&self) {
        self.closed.store(true, Ordering::Release);
        let entries: Vec<PendingRpcEntry> = {
            let mut guard = lock_unpoisoned(&self.pending);
            guard.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            _ = entry.tx.send(Err(ClientRpcError::Closed));
        }
    }

    fn fail_for_session(&self, session_id: &str, make_err: impl Fn() -> ClientRpcError) {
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
            _ = entry.tx.send(Err(make_err()));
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
    registry: Arc<PendingClientRpcRegistry>,
}

impl ClientRpcHandle {
    /// Creates a new handle bound to `session_id`.
    pub(crate) fn new(
        session_id: String,
        writer: OutboundWriter,
        registry: Arc<PendingClientRpcRegistry>,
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

        let (id, mut rx) = self.registry.insert(&self.session_id)?;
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
        let notification =
            RpcNotification::new(ACP_CANCEL_REQUEST_METHOD, json!({ "requestId": id }));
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
    use crate::ACP_CANCEL_REQUEST_METHOD;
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
            RpcError::invalid_params("not found"),
        )));
        let err = err_task.await.expect("join").expect_err("rpc error");
        assert!(matches!(err, ClientRpcError::Rpc(rpc) if rpc.message == "not found"));
    }

    #[tokio::test(start_paused = true)]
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
        assert_eq!(cancel_json["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(cancel_json["params"]["requestId"], req_id);

        let timeout_task = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({}),
                        &CancellationToken::new(),
                        Some(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let timeout_req_raw = out_rx.recv().await.expect("timeout request");
        let timeout_req_id = serde_json::from_str::<Value>(&timeout_req_raw).expect("json")["id"]
            .as_str()
            .expect("id")
            .to_owned();

        tokio::time::advance(Duration::from_secs(5)).await;
        let timeout_err = timeout_task.await.expect("join").expect_err("timeout");
        assert!(matches!(timeout_err, ClientRpcError::Timeout(_)));

        let timeout_cancel_raw = out_rx.recv().await.expect("timeout cancel notification");
        let timeout_cancel: Value = serde_json::from_str(&timeout_cancel_raw).expect("json");
        assert_eq!(timeout_cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        assert_eq!(timeout_cancel["params"]["requestId"], timeout_req_id);
    }

    #[tokio::test]
    async fn client_rpc_isolates_session_cancellation_and_fails_fast_when_closed() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let handle_a = ClientRpcHandle::new(
            "session-a".to_owned(),
            writer.clone(),
            Arc::clone(&registry),
        );
        let handle_b = ClientRpcHandle::new("session-b".to_owned(), writer, Arc::clone(&registry));

        let task_a = tokio::spawn({
            let handle = handle_a.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({}),
                        &CancellationToken::new(),
                        None,
                    )
                    .await
            }
        });
        let task_b = tokio::spawn({
            let handle = handle_b.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({}),
                        &CancellationToken::new(),
                        None,
                    )
                    .await
            }
        });

        let req_1 =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("req 1")).expect("json");
        let req_2 =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("req 2")).expect("json");

        registry.cancel_for_session("session-a");
        assert!(matches!(
            task_a.await.expect("join a"),
            Err(ClientRpcError::Cancelled)
        ));

        // Session B's in-flight request must remain unaffected and resolve cleanly.
        let id_b = if registry.resolve(RpcResponse::ok(req_1["id"].clone(), json!({ "ok": 1 }))) {
            req_1["id"].clone()
        } else {
            assert!(registry.resolve(RpcResponse::ok(req_2["id"].clone(), json!({ "ok": 1 }))));
            req_2["id"].clone()
        };
        assert!(id_b.is_string());
        assert_eq!(
            task_b.await.expect("join b").expect("b ok"),
            json!({ "ok": 1 })
        );

        // Closing session A fails future calls fast until reopened.
        registry.close_session("session-a");
        let closed_err = handle_a
            .call(
                "fs/read_text_file",
                json!({}),
                &CancellationToken::new(),
                None,
            )
            .await
            .expect_err("closed session fails fast");
        assert!(matches!(closed_err, ClientRpcError::Closed));

        registry.reopen_session("session-a");
        let reopened_task = tokio::spawn({
            let handle = handle_a.clone();
            async move {
                handle
                    .call(
                        "fs/read_text_file",
                        json!({}),
                        &CancellationToken::new(),
                        None,
                    )
                    .await
            }
        });
        let req_3 =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("req 3")).expect("json");
        assert!(registry.resolve(RpcResponse::ok(req_3["id"].clone(), json!({ "ok": 2 }))));
        assert_eq!(
            reopened_task
                .await
                .expect("join reopened")
                .expect("reopened ok"),
            json!({ "ok": 2 })
        );

        // cancel_all permanently closes the registry so subsequent calls fail fast.
        registry.cancel_all();
        let after_all = handle_b
            .call(
                "fs/read_text_file",
                json!({}),
                &CancellationToken::new(),
                None,
            )
            .await
            .expect_err("closed registry fails fast");
        assert!(matches!(after_all, ClientRpcError::Closed));
    }
}
