//! Offline integration tests for `PluginClient::spawn` over real OS subprocesses.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once};

use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig, PluginError, ToolCallOptions};
use ox_core::test_support::{assert_process_exits, fixture_script, wait_for_pid_file};
use serde_json::{Value, json};
use tempfile::tempdir;
use tracing::instrument::WithSubscriber as _;

#[tokio::test]
async fn spawn_tool_call_and_shutdown() {
    let mut env = BTreeMap::new();
    env.insert("OX_TEST_ENV".to_owned(), "forwarded-42".to_owned());

    let config = PluginConfig {
        name: "sh-echo".to_owned(),
        command: fixture_command("echo"),
        enabled: None,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        env,
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-echo plugin");
    assert_eq!(client.manifest().name, "sh-echo");
    assert_eq!(client.manifest().tools.len(), 1);
    assert_eq!(client.manifest().tools[0].name, "env_echo");

    let output = client
        .call_tool("env_echo", json!({}), ToolCallOptions::default())
        .await
        .expect("call env_echo tool");
    assert_eq!(output.content, "env=forwarded-42");
    assert!(!output.is_error);

    client.shutdown().await.expect("shutdown sh-echo plugin");
}

#[tokio::test]
async fn tool_calls_report_plugin_crashes_and_timeouts() {
    let crash_config = PluginConfig {
        name: "sh-crash".to_owned(),
        command: fixture_command("crash"),
        enabled: None,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let crash_client = PluginClient::spawn(&crash_config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-crash plugin");
    let crash_err = crash_client
        .call_tool("boom", json!({}), ToolCallOptions::default())
        .await
        .expect_err("expected Closed error after child exit");
    assert!(
        matches!(crash_err, PluginError::Closed | PluginError::Io(_)),
        "unexpected error variant: {crash_err:?}"
    );

    let hang_config = PluginConfig {
        name: "sh-hang".to_owned(),
        command: fixture_command("hang"),
        enabled: None,
        timeout_ms: Some(1_000),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let hang_client = PluginClient::spawn(&hang_config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-hang plugin");
    let timeout_err = hang_client
        .call_tool("hang", json!({}), ToolCallOptions::default())
        .await
        .expect_err("expected Timeout error on hung child");
    assert!(
        matches!(timeout_err, PluginError::Timeout(1_000)),
        "unexpected error variant: {timeout_err:?}"
    );
    ensure_global_tracing_enabled();
    let events = Arc::new(Mutex::new(Vec::new()));
    let subscriber = RecordingSubscriber(Some(Arc::clone(&events)));
    let shutdown_err = hang_client
        .shutdown()
        .with_subscriber(subscriber)
        .await
        .expect_err("expected Timeout error on hung child shutdown");
    assert!(
        matches!(shutdown_err, PluginError::Timeout(1_000)),
        "unexpected shutdown error variant: {shutdown_err:?}"
    );
    let recorded = events.lock().expect("lock events");
    assert!(
        recorded
            .iter()
            .any(|msg| msg.contains("escalating to forced termination")),
        "expected forced-termination warning event, got: {recorded:?}"
    );
}

#[tokio::test]
async fn subprocess_timeout_sends_cancel_and_keeps_transport_usable() {
    let dir = tempdir().expect("tempdir");
    let cancel_log = dir.path().join("cancel.log");

    let mut command = fixture_command("cancel");
    command.push(cancel_log.to_string_lossy().into_owned());

    let config = PluginConfig {
        name: "sh-cancel".to_owned(),
        command,
        enabled: None,
        timeout_ms: Some(1_000),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-cancel plugin");

    let err = client
        .call_tool("hang", json!({}), ToolCallOptions::default())
        .await
        .expect_err("expected Timeout error");
    assert!(matches!(err, PluginError::Timeout(1_000)));

    let pong = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("transport should remain usable after timeout");
    assert_eq!(pong.content, "pong-after-timeout");

    let recorded = std::fs::read_to_string(&cancel_log).expect("read cancel log");
    let mut messages = recorded
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("valid JSON-RPC message"));
    let request = messages.next().expect("hang request");
    let cancel = messages.next().expect("cancellation notification");

    assert_eq!(request["method"], "tool/call");
    assert_eq!(request["params"]["name"], "hang");
    assert!(!request["id"].is_null());
    assert_eq!(cancel["method"], "$/cancelRequest");
    assert!(cancel.get("id").is_none());
    assert_eq!(cancel["params"]["id"], request["id"]);

    client.shutdown().await.expect("shutdown sh-cancel");
}

#[tokio::test]
async fn dropping_plugin_client_kills_grandchildren() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("plugin-drop.pid");

    let mut command = fixture_command("grandchild");
    command.push(pid_file.to_string_lossy().into_owned());

    let config = PluginConfig {
        name: "sh-drop-gc".to_owned(),
        command,
        enabled: None,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-drop-gc plugin");
    let grandchild = wait_for_pid_file(&pid_file).await;

    drop(client);
    assert_process_exits(grandchild, "dropping PluginClient should kill grandchild").await;
}

#[tokio::test]
async fn spawn_honors_startup_timeout_ms_override_and_unbounded_init() {
    let within_budget = PluginConfig {
        name: "slow-init-ok".to_owned(),
        command: slow_init_command(),
        enabled: Some(true),
        timeout_ms: Some(100),
        startup_timeout_ms: Some(2_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };
    let client = PluginClient::spawn(&within_budget, Arc::new(NoopHostCallback))
        .await
        .expect("initialize should succeed within startup_timeout_ms");
    client.shutdown().await.expect("shutdown");

    let exceeds_budget = PluginConfig {
        name: "slow-init-timeout".to_owned(),
        command: slow_init_command(),
        enabled: Some(true),
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(50),
        env: BTreeMap::new(),
        config: Value::Null,
    };
    let err = PluginClient::spawn(&exceeds_budget, Arc::new(NoopHostCallback))
        .await
        .expect_err("initialize should time out when exceeding startup_timeout_ms");
    assert!(
        matches!(err, PluginError::Timeout(50)),
        "expected Timeout(50), got {err:?}"
    );

    let mut command = slow_init_command();
    command.push("--hang-shutdown".to_owned());
    let unbounded_init = PluginConfig {
        name: "slow-init-unbounded".to_owned(),
        command,
        enabled: Some(true),
        timeout_ms: Some(100),
        startup_timeout_ms: Some(0),
        env: BTreeMap::new(),
        config: Value::Null,
    };
    let client = PluginClient::spawn(&unbounded_init, Arc::new(NoopHostCallback))
        .await
        .expect("startup_timeout_ms = 0 should allow slow initialize");
    let shutdown_err = client
        .shutdown()
        .await
        .expect_err("shutdown should remain bounded by timeout_ms");
    assert!(
        matches!(shutdown_err, PluginError::Timeout(100)),
        "expected Timeout(100) on shutdown, got {shutdown_err:?}"
    );
}

fn fixture_command(mode: &str) -> Vec<String> {
    vec![
        "sh".to_owned(),
        fixture_script("mock_plugin.sh")
            .to_string_lossy()
            .into_owned(),
        mode.to_owned(),
    ]
}

fn slow_init_command() -> Vec<String> {
    vec![
        "sh".to_owned(),
        fixture_script("slow_init_plugin.sh")
            .to_string_lossy()
            .into_owned(),
    ]
}

// Install a global no-op subscriber so tracing-core's `has_just_one` callsite cache never caches
// `INTEREST_NEVER` from a parallel test's `&NONE` dispatcher while a scoped subscriber is active.
fn ensure_global_tracing_enabled() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        _ = tracing::subscriber::set_global_default(RecordingSubscriber(None));
    });
}

struct RecordingSubscriber(Option<Arc<Mutex<Vec<String>>>>);

impl tracing::Subscriber for RecordingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(String);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let Some(events) = &self.0 else {
            return;
        };
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        if !visitor.0.is_empty() {
            events.lock().expect("lock events").push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}
