//! Shared test helpers for `ox-plugin-auth-openai`.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ox_jsonrpc::{
    ConcurrentAction, ParsedFrame, Response, parse_frame, read_line, serve_ndjson_concurrent,
};
use ox_protocol::plugin::{AuthChallengeParams, METHOD_AUTH_CHALLENGE};
use serde_json::json;
use tokio::io::BufReader;
use tokio::sync::mpsc;

use crate::oauth::ChallengeEmitter;

/// Builds an unsigned JWT containing `chatgpt_account_id`, `email`, and `chatgpt_plan_type`
/// claims matching OpenAI's OAuth token format.
pub(crate) fn make_jwt(account_id: &str, email: &str, plan: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        json!({
            "email": email,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": plan,
            }
        })
        .to_string(),
    );
    format!("{header}.{payload}.sig")
}

/// Constructs a live [`ChallengeEmitter`] backed by an in-memory JSON-RPC duplex stream.
pub(crate) async fn dummy_emitter() -> ChallengeEmitter {
    recording_emitter().await.0
}

/// Constructs a live [`ChallengeEmitter`] and a channel receiving every emitted `auth/challenge`
/// payload in order.
pub(crate) async fn recording_emitter() -> (
    ChallengeEmitter,
    mpsc::UnboundedReceiver<AuthChallengeParams>,
) {
    let (tx_ready, rx_ready) = tokio::sync::oneshot::channel();
    let (tx_challenges, rx_challenges) = mpsc::unbounded_channel();
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (server_read, server_write) = tokio::io::split(server_io);
    let mut tx_slot = Some(tx_ready);
    _ = tokio::spawn(serve_ndjson_concurrent(
        server_read,
        server_write,
        Duration::from_millis(50),
        move |req, _cancel, notifications| {
            if let Some(tx) = tx_slot.take() {
                _ = tx.send(ChallengeEmitter::new(notifications.clone(), true));
            }
            let id = req.id.expect("id");
            ConcurrentAction::Reply(Response::ok(id, json!({})))
        },
    ));
    let (client_read, mut client_write) = tokio::io::split(client_io);
    _ = tokio::spawn(async move {
        let mut reader = BufReader::new(client_read);
        while let Ok(Some(line)) = read_line(&mut reader).await {
            if let Ok(ParsedFrame::Request(notification)) = parse_frame(&line)
                && notification.method == METHOD_AUTH_CHALLENGE
                && let Some(params) = notification.params
                && let Ok(challenge) = serde_json::from_value::<AuthChallengeParams>(params)
            {
                _ = tx_challenges.send(challenge);
            }
        }
    });
    ox_jsonrpc::write_message(
        &mut client_write,
        &ox_jsonrpc::Request::new(1, "ping", json!({})),
    )
    .await
    .expect("send ping");
    let emitter = rx_ready.await.expect("receive emitter");
    (emitter, rx_challenges)
}
