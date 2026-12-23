//! ACP `elicitation/create` handler implementing [`ox_core::elicitation::ElicitationHandler`].

use std::collections::BTreeMap;

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::elicitation::{
    ElicitationError, ElicitationHandler, ElicitationMode, ElicitationOutcome, ElicitationRequest,
    validate_form_schema,
};
use serde_json::{Value, json};

use crate::client_rpc::{ClientRpcError, ClientRpcHandle};

/// [`ElicitationHandler`] forwarding elicitation requests to the ACP client via
/// `elicitation/create`.
pub(crate) struct AcpElicitationHandler {
    rpc: ClientRpcHandle,
    supports_form: bool,
    supports_url: bool,
}

impl AcpElicitationHandler {
    /// Creates an ACP elicitation handler with the client's negotiated mode support.
    pub(crate) const fn new(rpc: ClientRpcHandle, supports_form: bool, supports_url: bool) -> Self {
        Self {
            rpc,
            supports_form,
            supports_url,
        }
    }
}

#[async_trait]
impl ElicitationHandler for AcpElicitationHandler {
    fn supports_form(&self) -> bool {
        self.supports_form
    }

    fn supports_url(&self) -> bool {
        self.supports_url
    }

    async fn elicit(
        &self,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError> {
        let params = match request.mode {
            ElicitationMode::Form { requested_schema } => {
                if !self.supports_form {
                    return Err(ElicitationError::UnsupportedMode("form"));
                }
                validate_form_schema(&requested_schema)?;
                json!({
                    "sessionId": self.rpc.session_id(),
                    "mode": "form",
                    "message": request.message,
                    "requestedSchema": requested_schema,
                })
            }
            ElicitationMode::Url {
                url,
                elicitation_id,
            } => {
                if !self.supports_url {
                    return Err(ElicitationError::UnsupportedMode("url"));
                }
                json!({
                    "sessionId": self.rpc.session_id(),
                    "mode": "url",
                    "message": request.message,
                    "url": url,
                    "elicitationId": elicitation_id,
                })
            }
        };

        let result = self
            .rpc
            .call("elicitation/create", params, &cancel, None)
            .await
            .map_err(map_rpc_error)?;

        parse_elicitation_outcome(&result)
    }
}

fn map_rpc_error(err: ClientRpcError) -> ElicitationError {
    match err {
        ClientRpcError::Cancelled => ElicitationError::Cancelled,
        ClientRpcError::Rpc(rpc) => ElicitationError::Rejected(rpc.message),
        ClientRpcError::Closed | ClientRpcError::Timeout(_) => {
            ElicitationError::Transport(err.to_string())
        }
    }
}

fn parse_elicitation_outcome(value: &Value) -> Result<ElicitationOutcome, ElicitationError> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use ox_core::agent::CancellationToken;
    use ox_core::elicitation::{
        ElicitationError, ElicitationHandler as _, ElicitationMode, ElicitationOutcome,
        ElicitationRequest,
    };
    use ox_jsonrpc::Response as RpcResponse;
    use serde_json::{Value, json};

    use super::{AcpElicitationHandler, parse_elicitation_outcome};
    use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
    use crate::writer::OutboundWriter;

    #[test]
    fn parse_elicitation_outcome_handles_all_actions_and_malformed_payloads() {
        let mut expected_content = BTreeMap::new();
        expected_content.insert("k".to_owned(), json!("v"));
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "accept", "content": { "k": "v" } })),
            Ok(ElicitationOutcome::Accept {
                content: Some(expected_content),
            })
        );
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "accept" })),
            Ok(ElicitationOutcome::Accept { content: None })
        );
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "decline" })),
            Ok(ElicitationOutcome::Decline)
        );
        assert_eq!(
            parse_elicitation_outcome(&json!({ "action": "cancel" })),
            Ok(ElicitationOutcome::Cancel)
        );

        for invalid in [
            json!("not-an-object"),
            json!({}),
            json!({ "action": "accept", "content": ["bad"] }),
            json!({ "action": "unknown" }),
        ] {
            assert!(
                matches!(
                    parse_elicitation_outcome(&invalid),
                    Err(ElicitationError::Transport(_))
                ),
                "expected transport error for {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn acp_elicitation_handler_roundtrips_url_mode() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-url".to_owned(), writer, Arc::clone(&registry));
        let handler = AcpElicitationHandler::new(rpc, false, true);

        assert!(!handler.supports_form());
        assert!(handler.supports_url());

        let url_task = tokio::spawn(async move {
            handler
                .elicit(
                    ElicitationRequest {
                        message: "Authorize in browser".to_owned(),
                        mode: ElicitationMode::Url {
                            url: "https://example.com/auth".to_owned(),
                            elicitation_id: "elicit-42".to_owned(),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });

        let raw = out_rx.recv().await.expect("outbound request");
        let parsed: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(parsed["method"], "elicitation/create");
        assert_eq!(parsed["params"]["mode"], "url");
        assert_eq!(parsed["params"]["url"], "https://example.com/auth");
        assert_eq!(parsed["params"]["elicitationId"], "elicit-42");

        assert!(registry.resolve(RpcResponse::ok(
            parsed["id"].clone(),
            json!({ "action": "accept" }),
        )));
        assert_eq!(
            url_task.await.expect("join"),
            Ok(ElicitationOutcome::Accept { content: None })
        );
    }

    #[tokio::test]
    async fn acp_elicitation_handler_roundtrips_form_and_checks_mode_support() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-1".to_owned(), writer, Arc::clone(&registry));
        let handler = AcpElicitationHandler::new(rpc, true, false);

        assert!(handler.supports_form());
        assert!(!handler.supports_url());

        let url_err = handler
            .elicit(
                ElicitationRequest {
                    message: "Login".to_owned(),
                    mode: ElicitationMode::Url {
                        url: "https://example.com".to_owned(),
                        elicitation_id: "e1".to_owned(),
                    },
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("url mode unsupported");
        assert_eq!(url_err, ElicitationError::UnsupportedMode("url"));

        let elicit_task = tokio::spawn(async move {
            handler
                .elicit(
                    ElicitationRequest {
                        message: "Confirm target".to_owned(),
                        mode: ElicitationMode::Form {
                            requested_schema: json!({
                                "type": "object",
                                "properties": { "ok": { "type": "boolean" } },
                                "required": ["ok"]
                            }),
                        },
                    },
                    CancellationToken::new(),
                )
                .await
        });

        let raw = out_rx.recv().await.expect("outbound request");
        let parsed: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(parsed["method"], "elicitation/create");
        assert_eq!(parsed["params"]["sessionId"], "session-1");
        assert_eq!(parsed["params"]["mode"], "form");
        assert_eq!(parsed["params"]["message"], "Confirm target");

        let id = parsed["id"].clone();
        assert!(registry.resolve(RpcResponse::ok(
            id,
            json!({ "action": "accept", "content": { "ok": true } })
        )));

        let outcome = elicit_task.await.expect("join").expect("accept");
        match outcome {
            ElicitationOutcome::Accept { content } => {
                let map = content.expect("content map");
                assert_eq!(map.get("ok"), Some(&json!(true)));
            }
            other => panic!("expected Accept, got {other:?}"),
        }
    }
}
