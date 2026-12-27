//! Shared test helpers for `ox-plugin-auth-openai`.

use std::ops::Deref;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ox_jsonrpc::{
    ConcurrentAction, ParsedFrame, Response, parse_frame, read_line, serve_ndjson_concurrent,
};
use ox_protocol::plugin::{AuthChallengeParams, METHOD_AUTH_CHALLENGE};
use serde_json::json;
use tokio::io::{BufReader, DuplexStream, duplex};
use tokio::sync::mpsc;

use crate::oauth::ChallengeEmitter;

/// Guard around [`ChallengeEmitter`] that closes the underlying test JSON-RPC stream on drop so
/// receivers can deterministically drain all emitted challenges until EOF.
pub(crate) struct TestChallengeEmitter {
    emitter: ChallengeEmitter,
    _client_write: DuplexStream,
}

impl Deref for TestChallengeEmitter {
    type Target = ChallengeEmitter;

    fn deref(&self) -> &Self::Target {
        &self.emitter
    }
}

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

/// Constructs a live [`TestChallengeEmitter`] backed by an in-memory JSON-RPC stream.
pub(crate) async fn dummy_emitter() -> TestChallengeEmitter {
    recording_emitter().await.0
}

/// Constructs a live [`TestChallengeEmitter`] and a channel receiving every emitted
/// `auth/challenge` payload in order. Dropping the emitter flushes the JSON-RPC writer and closes
/// the channel.
pub(crate) async fn recording_emitter() -> (
    TestChallengeEmitter,
    mpsc::UnboundedReceiver<AuthChallengeParams>,
) {
    let (tx_ready, rx_ready) = tokio::sync::oneshot::channel();
    let (tx_challenges, rx_challenges) = mpsc::unbounded_channel();
    let (server_read, mut client_write) = duplex(4096);
    let (client_read, server_write) = duplex(4096);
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
    (
        TestChallengeEmitter {
            emitter,
            _client_write: client_write,
        },
        rx_challenges,
    )
}
