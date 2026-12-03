//! Offline integration tests for `PluginClient::spawn` over real OS subprocesses.

use std::collections::BTreeMap;
use std::sync::Arc;

use indoc::indoc;
use serde_json::{Value, json};

use ox_core::plugin::{NoopHostCallback, PluginClient, PluginConfig, PluginError};

/// POSIX shell plugin script that handles `initialize`, `tool/call`, and `shutdown`.
const ECHO_PLUGIN_SCRIPT: &str = indoc! {r#"
    while IFS= read -r line; do
        case "$line" in
            *'"method":"initialize"'*)
                printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-echo","version":"0.1.0","tools":[{"name":"env_echo","description":"Echoes OX_TEST_ENV","input_schema":{"type":"object"}}]}}'
                ;;
            *'"method":"tool/call"'*)
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                printf '{"jsonrpc":"2.0","id":%s,"result":{"content":"env=%s","is_error":false}}\n' "$id" "$OX_TEST_ENV"
                ;;
            *'"method":"shutdown"'*)
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
                exit 0
                ;;
        esac
    done
"#};

/// POSIX shell plugin script that completes `initialize` and then exits immediately.
const CRASH_PLUGIN_SCRIPT: &str = indoc! {r#"
    IFS= read -r _
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-crash","version":"0.1.0","tools":[{"name":"boom","description":"Crashes","input_schema":{"type":"object"}}]}}'
    exit 1
"#};

/// POSIX shell plugin script that completes `initialize` and then hangs forever.
const HANG_PLUGIN_SCRIPT: &str = indoc! {r#"
    IFS= read -r _
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-hang","version":"0.1.0","tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}}]}}'
    exec sleep 60
"#};

#[tokio::test]
async fn spawn_tool_call_and_shutdown() {
    let mut env = BTreeMap::new();
    env.insert("OX_TEST_ENV".to_owned(), "forwarded-42".to_owned());

    let config = PluginConfig {
        name: "sh-echo".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            ECHO_PLUGIN_SCRIPT.to_owned(),
        ],
        timeout_ms: Some(5_000),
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
        .call_tool("env_echo", json!({}))
        .await
        .expect("call env_echo tool");
    assert_eq!(output.content, "env=forwarded-42");
    assert!(!output.is_error);

    client.shutdown().await.expect("shutdown sh-echo plugin");
}

#[tokio::test]
async fn spawn_crash_and_timeout_cleanup() {
    // 1. Unexpected child exit yields PluginError::Closed.
    let crash_config = PluginConfig {
        name: "sh-crash".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            CRASH_PLUGIN_SCRIPT.to_owned(),
        ],
        timeout_ms: Some(5_000),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let crash_client = PluginClient::spawn(&crash_config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-crash plugin");
    let crash_err = crash_client
        .call_tool("boom", json!({}))
        .await
        .expect_err("expected Closed error after child exit");
    assert!(
        matches!(crash_err, PluginError::Closed | PluginError::Io(_)),
        "unexpected error variant: {crash_err:?}"
    );

    // 2. Hung child yields PluginError::Timeout and is cleaned up on drop.
    let hang_config = PluginConfig {
        name: "sh-hang".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            HANG_PLUGIN_SCRIPT.to_owned(),
        ],
        timeout_ms: Some(200),
        env: BTreeMap::new(),
        config: Value::Null,
    };

    let hang_client = PluginClient::spawn(&hang_config, Arc::new(NoopHostCallback))
        .await
        .expect("spawn sh-hang plugin");
    let timeout_err = hang_client
        .call_tool("hang", json!({}))
        .await
        .expect_err("expected Timeout error on hung child");
    assert!(
        matches!(timeout_err, PluginError::Timeout(200)),
        "unexpected error variant: {timeout_err:?}"
    );
    drop(hang_client);
}
