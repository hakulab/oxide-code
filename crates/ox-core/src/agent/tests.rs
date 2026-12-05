use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use super::PermissionHandler;
use crate::client::{ClientError, ResponseEvent, Wire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, PermissionDecision};

mod compaction;
mod core;
mod hooks;
mod session;
mod skills;
mod steering;

fn sh_hook(event: HookEvent, matcher: Option<&str>, script: impl Into<String>) -> HookConfig {
    HookConfig {
        event,
        matcher: matcher.map(str::to_owned),
        command: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
}

struct FixedPermissionHandler(PermissionDecision);

#[async_trait]
impl PermissionHandler for FixedPermissionHandler {
    async fn check(
        &self,
        _tool_name: &str,
        _arguments: &Value,
        _reason: Option<&str>,
    ) -> PermissionDecision {
        self.0
    }
}

struct GatedStreamWire {
    turns: Mutex<std::collections::VecDeque<Vec<ResponseEvent>>>,
    requests: Mutex<Vec<crate::client::Request>>,
    hold_first_turn: bool,
    first_chunk_sent: Arc<tokio::sync::Notify>,
}

impl GatedStreamWire {
    fn new(
        turns: Vec<Vec<ResponseEvent>>,
        hold_first_turn: bool,
        first_chunk_sent: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(Vec::new()),
            hold_first_turn,
            first_chunk_sent,
        }
    }

    fn recorded_requests(&self) -> Vec<crate::client::Request> {
        self.requests.lock().expect("lock requests").clone()
    }
}

#[async_trait]
impl Wire for GatedStreamWire {
    async fn stream(
        &self,
        request: crate::client::Request,
    ) -> Result<crate::client::EventStream, ClientError> {
        let turn_idx = {
            let mut requests = self.requests.lock().expect("lock requests");
            requests.push(request);
            requests.len() - 1
        };
        let events = self
            .turns
            .lock()
            .expect("lock turns")
            .pop_front()
            .expect("scripted turn");

        let hold = self.hold_first_turn && turn_idx == 0;
        let notify = Arc::clone(&self.first_chunk_sent);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            for event in events {
                if tx.send(Ok(event)).is_err() {
                    return;
                }
            }
            if hold {
                notify.notify_one();
                std::future::pending::<()>().await;
            }
        });

        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
        )))
    }
}
