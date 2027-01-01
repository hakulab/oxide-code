//! Elicitation request routing and pending-elicitation payloads for [`AttachedClientRouter`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::elicitation::{
    ElicitationError, ElicitationHandler, ElicitationMode, ElicitationOutcome, ElicitationRequest,
    validate_form_schema,
};
use ox_jsonrpc::{Request as RpcRequest, Response as RpcResponse};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::pending::RegisterOutcome;
use super::{
    AttachMode, AttachedClient, AttachedClientRouter, BroadcastKind, send_cancel_notifications,
};
use crate::event_bus::ClientId;
use crate::server::protocol::AcpClientCapabilities;

/// Prefix applied to all server-originated elicitation request IDs.
pub(crate) const ELICITATION_RPC_ID_PREFIX: &str = "ox-elicit-";

pub(super) struct ElicitationPayload {
    mode: ElicitationKind,
    pub(super) reply_tx: oneshot::Sender<Result<ElicitationOutcome, ElicitationError>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElicitationKind {
    Form,
    Url,
}

impl ElicitationKind {
    const fn is_supported_by(self, caps: AcpClientCapabilities) -> bool {
        match self {
            Self::Form => caps.elicitation.form,
            Self::Url => caps.elicitation.url,
        }
    }
}

pub(super) fn is_elicitation_eligible(
    client: &AttachedClient,
    payload: &ElicitationPayload,
) -> bool {
    client.mode == AttachMode::Interactive
        && !client.writer.is_closed()
        && payload.mode.is_supported_by(client.caps)
}

impl AttachedClientRouter {
    /// Broadcasts an `elicitation/create` request to all attached interactive clients supporting
    /// the requested mode, parking with timeout or cancelling if detached.
    pub async fn request_elicitation(
        self: &Arc<Self>,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        if cancel.is_cancelled() {
            return Err(ElicitationError::Cancelled);
        }

        let (kind, params) = match request.mode {
            ElicitationMode::Form { requested_schema } => {
                validate_form_schema(&requested_schema)?;
                (
                    ElicitationKind::Form,
                    json!({
                        "sessionId": self.session_id,
                        "mode": "form",
                        "message": request.message,
                        "requestedSchema": requested_schema,
                    }),
                )
            }
            ElicitationMode::Url {
                url,
                elicitation_id,
            } => (
                ElicitationKind::Url,
                json!({
                    "sessionId": self.session_id,
                    "mode": "url",
                    "message": request.message,
                    "url": url,
                    "elicitationId": elicitation_id,
                }),
            ),
        };

        let id_num = self.elicit_id_counter.fetch_add(1, Ordering::Relaxed);
        let req_id = format!("{ELICITATION_RPC_ID_PREFIX}{id_num}");
        let rpc_req = RpcRequest::new(req_id.clone(), "elicitation/create", params);
        let (reply_tx, mut reply_rx) = oneshot::channel();

        let outcome = {
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            let router = Arc::clone(self);
            let timeout_req_id = req_id.clone();
            state.pending_elicitations.register(
                req_id.clone(),
                rpc_req.clone(),
                ElicitationPayload {
                    mode: kind,
                    reply_tx,
                },
                &state.clients,
                is_elicitation_eligible,
                move |dur| spawn_elicitation_timeout(router, timeout_req_id, dur),
            )
        };

        match outcome {
            RegisterOutcome::DeniedDetached(_) => return Err(ElicitationError::Cancelled),
            RegisterOutcome::Parked => {}
            RegisterOutcome::Broadcast(targets) => {
                let router = Arc::clone(self);
                let timeout_req_id = req_id.clone();
                if !self
                    .broadcast_and_reconcile(
                        BroadcastKind::Elicitation,
                        &req_id,
                        &rpc_req,
                        targets,
                        move |dur| spawn_elicitation_timeout(router, timeout_req_id, dur),
                    )
                    .await
                {
                    return Err(ElicitationError::Cancelled);
                }
            }
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.cancel_elicitation(&req_id).await;
                Err(ElicitationError::Cancelled)
            }
            res = &mut reply_rx => res.unwrap_or(Err(ElicitationError::Cancelled)),
        }
    }

    /// Resolves a pending elicitation from `responding_client`, sending `$/cancel_request` to all
    /// other interactive clients that received it.
    pub async fn resolve_elicitation_response(
        &self,
        responding_client: ClientId,
        resp: &RpcResponse,
    ) -> bool {
        let Some(id_str) = resp.id.as_str() else {
            return false;
        };

        let Some((payload, cancel_targets)) = ({
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            state
                .pending_elicitations
                .take_response(id_str, responding_client, &state.clients)
        }) else {
            return false;
        };

        let outcome = match &resp.error {
            Some(err) => Err(ElicitationError::Rejected(err.message.clone())),
            None => parse_elicitation_outcome(resp.result.as_ref().unwrap_or(&Value::Null)),
        };
        _ = payload.reply_tx.send(outcome);

        send_cancel_notifications(id_str, &cancel_targets, self.drop_on_full).await;
        true
    }

    /// Cancels a pending elicitation and dismisses it on all interactive clients.
    pub async fn cancel_elicitation(&self, req_id: &str) {
        self.cancel_matching_elicitations(|id| id == req_id).await;
    }

    /// Cancels all pending elicitations on this session.
    pub async fn cancel_all_elicitations(&self) {
        self.cancel_matching_elicitations(|_| true).await;
    }

    async fn cancel_matching_elicitations(&self, predicate: impl Fn(&str) -> bool) {
        let to_cancel = {
            let mut guard = lock_unpoisoned(&self.state);
            let state = &mut *guard;
            state
                .pending_elicitations
                .drain_matching(&state.clients, true, |id, _| predicate(id))
        };
        for (id, payload, targets) in to_cancel {
            _ = payload.reply_tx.send(Err(ElicitationError::Cancelled));
            send_cancel_notifications(&id, &targets, self.drop_on_full).await;
        }
    }
}

/// [`ElicitationHandler`] backed by an [`AttachedClientRouter`].
pub struct SessionElicitationHandler {
    router: Arc<AttachedClientRouter>,
    always_advertise_form: bool,
    always_advertise_url: bool,
}

impl SessionElicitationHandler {
    /// Creates a new router-backed elicitation handler.
    pub const fn new(
        router: Arc<AttachedClientRouter>,
        always_advertise_form: bool,
        always_advertise_url: bool,
    ) -> Self {
        Self {
            router,
            always_advertise_form,
            always_advertise_url,
        }
    }
}

#[async_trait]
impl ElicitationHandler for SessionElicitationHandler {
    fn supports_form(&self) -> bool {
        self.always_advertise_form || self.router.supports_elicitation_form()
    }

    fn supports_url(&self) -> bool {
        self.always_advertise_url || self.router.supports_elicitation_url()
    }

    async fn elicit(
        &self,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        match &request.mode {
            ElicitationMode::Form { .. } if !self.supports_form() => {
                return Err(ElicitationError::UnsupportedMode("form"));
            }
            ElicitationMode::Url { .. } if !self.supports_url() => {
                return Err(ElicitationError::UnsupportedMode("url"));
            }
            _ => {}
        }
        self.router.request_elicitation(request, cancel).await
    }
}

pub(super) fn spawn_elicitation_timeout(
    router: Arc<AttachedClientRouter>,
    req_id: String,
    timeout: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        router.cancel_elicitation(&req_id).await;
    })
}

pub(super) fn parse_elicitation_outcome(
    value: &Value,
) -> Result<ElicitationOutcome, ElicitationError> {
    let Some(obj) = value.as_object() else {
        return Err(ElicitationError::Transport(
            "elicitation/create response must be a JSON object".to_owned(),
        ));
    };

    let Some(action) = obj.get("action").and_then(Value::as_str) else {
        return Err(ElicitationError::Transport(
            "elicitation/create response missing string `action`".to_owned(),
        ));
    };

    match action {
        "accept" => {
            let content = match obj.get("content") {
                None | Some(Value::Null) => None,
                Some(Value::Object(map)) => {
                    let mut out = BTreeMap::new();
                    for (k, v) in map {
                        out.insert(k.clone(), v.clone());
                    }
                    Some(out)
                }
                Some(_) => {
                    return Err(ElicitationError::Transport(
                        "elicitation/create response `content` must be a JSON object".to_owned(),
                    ));
                }
            };
            Ok(ElicitationOutcome::Accept { content })
        }
        "decline" => Ok(ElicitationOutcome::Decline),
        "cancel" => Ok(ElicitationOutcome::Cancel),
        other => Err(ElicitationError::Transport(format!(
            "unexpected elicitation/create action `{other}`"
        ))),
    }
}
