//! Shared test helpers for `ox-core` unit tests.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use async_trait::async_trait;
use futures_util::stream;

use crate::client::{ClientError, EventStream, Request, ResponseEvent, Wire};
use crate::config::{ProviderConfig, ProviderWire};

/// Scripted outcome for a single [`Wire::stream`] turn in [`ScriptedWire`].
pub(crate) type ScriptedTurn = Result<Vec<Result<ResponseEvent, ClientError>>, ClientError>;

/// Returns a [`ProviderConfig`] for `wire` with all optional fields cleared and `no_proxy` off.
pub(crate) fn test_provider_config(wire: ProviderWire) -> ProviderConfig {
    ProviderConfig {
        wire,
        base_url: None,
        api_key: None,
        api_key_file: None,
        auth_command: None,
        extra_headers: BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    }
}

/// Deterministic in-memory [`Wire`] that replays scripted turns and records requests.
pub(crate) struct ScriptedWire {
    turns: Mutex<VecDeque<ScriptedTurn>>,
    requests: Mutex<Vec<Request>>,
}

impl ScriptedWire {
    /// Creates a wire that yields each turn in `turns` on successive [`Wire::stream`] calls.
    pub(crate) fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Returns a snapshot of every [`Request`] received so far.
    pub(crate) fn recorded_requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests lock").clone()
    }
}

#[async_trait]
impl Wire for ScriptedWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        self.requests.lock().expect("requests lock").push(req);
        let turn = self
            .turns
            .lock()
            .expect("turns lock")
            .pop_front()
            .expect("scripted wire ran out of turns");
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}
