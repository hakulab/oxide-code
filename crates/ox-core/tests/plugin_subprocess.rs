//! Offline integration tests for `PluginClient::spawn` over real OS subprocesses.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig, PluginError, ToolCallOptions};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use tempfile::tempdir;

#[tokio::test]
async fn spawn_tool_call_and_shutdown() {
    let mut env = BTreeMap::new();
    env.insert("OX_TEST_ENV".to_owned(), "forwarded-42".to_owned());

    let config = PluginConfig {
        name: "sh-echo".to_owned(),
        command: fixture_command("echo_plugin.sh"),
        enabled: None,
        timeout_ms: Some(5_000),
        env,
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback), None)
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
async fn spawn_crash_and_timeout_cleanup() {
    // Unexpected child exit yields PluginError::Closed.
    let crash_config = PluginConfig {
        name: "sh-crash".to_owned(),
        command: fixture_command("crash_plugin.sh"),
        enabled: None,
        timeout_ms: Some(5_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let crash_client = PluginClient::spawn(&crash_config, Arc::new(NoopHostCallback), None)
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

    // Hung child yields PluginError::Timeout and is cleaned up on drop.
    let hang_config = PluginConfig {
        name: "sh-hang".to_owned(),
        command: fixture_command("hang_plugin.sh"),
        enabled: None,
        timeout_ms: Some(200),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let hang_client = PluginClient::spawn(&hang_config, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn sh-hang plugin");
    let timeout_err = hang_client
        .call_tool("hang", json!({}), ToolCallOptions::default())
        .await
        .expect_err("expected Timeout error on hung child");
    assert!(
        matches!(timeout_err, PluginError::Timeout(200)),
        "unexpected error variant: {timeout_err:?}"
    );
    drop(hang_client);
}

#[tokio::test]
async fn subprocess_timeout_sends_cancel_and_keeps_transport_usable() {
    let dir = tempdir().expect("tempdir");
    let cancel_log = dir.path().join("cancel.log");

    let mut env = BTreeMap::new();
    env.insert(
        "OX_CANCEL_LOG".to_owned(),
        cancel_log.to_string_lossy().into_owned(),
    );

    let config = PluginConfig {
        name: "sh-cancel".to_owned(),
        command: fixture_command("cancel_plugin.sh"),
        enabled: None,
        timeout_ms: Some(300),
        env,
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn sh-cancel plugin");

    let err = client
        .call_tool("hang", json!({}), ToolCallOptions::default())
        .await
        .expect_err("expected Timeout error");
    assert!(matches!(err, PluginError::Timeout(300)));

    let pong = client
        .call_tool("ping", json!({}), ToolCallOptions::default())
        .await
        .expect("transport should remain usable after timeout");
    assert_eq!(pong.content, "pong-after-timeout");

    let recorded = std::fs::read_to_string(&cancel_log).expect("read cancel log");
    assert!(
        recorded.contains(r#""method":"$/cancelRequest""#) && recorded.contains(r#""id":2"#),
        "expected $/cancelRequest for id 2, got: {recorded:?}"
    );
    client.shutdown().await.expect("shutdown sh-cancel");
}

#[tokio::test]
async fn dropping_plugin_client_kills_grandchildren() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("plugin-drop.pid");

    let mut env = BTreeMap::new();
    env.insert(
        "OX_PID_FILE".to_owned(),
        pid_file.to_string_lossy().into_owned(),
    );

    let config = PluginConfig {
        name: "sh-drop-gc".to_owned(),
        command: fixture_command("grandchild_plugin.sh"),
        enabled: None,
        timeout_ms: Some(5_000),
        env,
        config: Value::Null,
    };

    let client = PluginClient::spawn(&config, Arc::new(NoopHostCallback), None)
        .await
        .expect("spawn sh-drop-gc plugin");
    let grandchild = read_pid_file(&pid_file).await;

    drop(client);
    assert_process_exits(grandchild, "dropping PluginClient should kill grandchild").await;
}

async fn read_pid_file(path: &Path) -> Pid {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(pid)
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_process_exits(pid: Pid, context: &str) {
    for _ in 0..40 {
        if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{context}: process {} still alive", pid.as_raw_nonzero());
}

fn fixture_command(script: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(script);
    vec!["sh".to_owned(), path.to_string_lossy().into_owned()]
}
