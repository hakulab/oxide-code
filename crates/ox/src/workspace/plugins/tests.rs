mod discovery;
mod lifecycle;
mod prompts;
mod registry;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::stream;
use ox_core::client::{ClientError, EventStream, Request, Wire};
use ox_core::plugin::PluginConfig;
use ox_core::test_support::TEST_MODEL;
use serde_json::Value;

use crate::workspace::callback::WorkspaceHostCallback;

fn test_callback(workdir: &Path) -> Arc<WorkspaceHostCallback> {
    Arc::new(WorkspaceHostCallback::new(
        workdir.to_path_buf(),
        Arc::new(EmptyWire),
        TEST_MODEL.to_owned(),
        None,
        None,
    ))
}

fn plugin_entry(name: &str) -> PluginConfig {
    PluginConfig {
        name: name.to_owned(),
        command: Vec::new(),
        enabled: None,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    }
}

struct EmptyWire;

#[async_trait]
impl Wire for EmptyWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        Ok(Box::pin(stream::empty()))
    }
}
