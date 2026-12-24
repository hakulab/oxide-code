use ox_core::plugin::PluginConfig;
use tempfile::TempDir;

use super::super::lifecycle::spawn_plugins;
use super::{plugin_entry, test_callback};
use crate::test_support::mock_plugin_command;
use crate::workspace::plugins::spawn_plugins_best_effort;

#[tokio::test]
async fn spawn_plugins_skips_disabled_entries_even_with_empty_command() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("disabled-plugin")
    }];
    let clients = spawn_plugins(&disabled, callback, None)
        .await
        .expect("disabled plugin should be skipped");
    assert!(clients.is_empty());
}

#[tokio::test]
async fn spawn_plugins_reports_plugin_name_context_on_failure() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    let bad = vec![plugin_entry("broken-plugin")];
    let err = spawn_plugins(&bad, callback, None)
        .await
        .expect_err("empty command should fail");
    assert!(
        err.to_string()
            .contains("failed to start plugin `broken-plugin`")
    );
}

#[tokio::test]
async fn spawn_plugins_shuts_down_started_plugins_on_partial_failure() {
    let dir = TempDir::new().expect("create temp dir");
    let shutdown_marker = dir.path().join("first-plugin-shutdown");
    let callback = test_callback(dir.path());

    let plugins = vec![
        PluginConfig {
            command: mock_plugin_command("echo_shutdown", &[&shutdown_marker]),
            timeout_ms: Some(5_000),
            ..plugin_entry("healthy-first")
        },
        plugin_entry("broken-second"),
    ];

    let err = spawn_plugins(&plugins, callback, None)
        .await
        .expect_err("second plugin failure should abort spawn_plugins");
    assert!(
        err.to_string()
            .contains("failed to start plugin `broken-second`")
    );
    assert!(
        shutdown_marker.exists(),
        "first plugin must be shut down when a later plugin fails to start"
    );
}

#[tokio::test]
async fn spawn_plugins_best_effort_isolates_failures_and_preserves_config_order() {
    let dir = TempDir::new().expect("create temp dir");
    let marker_a = dir.path().join("shutdown-a");
    let marker_c = dir.path().join("shutdown-c");
    let callback = test_callback(dir.path());

    let plugins = vec![
        PluginConfig {
            command: mock_plugin_command("echo_shutdown", &[&marker_a]),
            timeout_ms: Some(5_000),
            ..plugin_entry("first-healthy")
        },
        plugin_entry("middle-broken"),
        PluginConfig {
            enabled: Some(false),
            ..plugin_entry("skipped-disabled")
        },
        PluginConfig {
            command: mock_plugin_command("echo_shutdown", &[&marker_c]),
            timeout_ms: Some(5_000),
            ..plugin_entry("last-healthy")
        },
    ];

    let (clients, failed) = spawn_plugins_best_effort(&plugins, callback, None).await;
    assert_eq!(clients.len(), 2);
    assert_eq!(clients[0].0, "first-healthy");
    assert_eq!(clients[1].0, "last-healthy");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, "middle-broken");

    _ = clients[0].1.shutdown().await;
    assert!(marker_a.exists());
    assert!(!marker_c.exists());

    _ = clients[1].1.shutdown().await;
    assert!(marker_c.exists());
}
