use std::path::Path;
use std::process::Command;
use std::time::Duration;

use ox_core::plugin::PluginConfig;
use ox_sys::process::is_pid_alive;
use tempfile::TempDir;

use super::super::lifecycle::{MAX_CONCURRENT_PLUGIN_SPAWNS, spawn_plugins};
use super::super::{shutdown_plugins, spawn_plugins_best_effort};
use super::{plugin_entry, test_callback};
use crate::test_support::mock_plugin_command;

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
async fn spawn_plugins_spawns_enabled_plugins_concurrently_in_config_order() {
    let dir = TempDir::new().expect("create temp dir");
    let fifo = dir.path().join("init-barrier.fifo");
    make_fifo(&fifo);
    let shutdown_first = dir.path().join("shutdown-first");
    let shutdown_second = dir.path().join("shutdown-second");
    let callback = test_callback(dir.path());

    let mut plugins = vec![PluginConfig {
        command: named_mock_plugin_command(
            "barrier_wait_init",
            &[&fifo, &shutdown_first],
            "first-manifest",
        ),
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(5_000),
        ..plugin_entry("first")
    }];
    for idx in 0..MAX_CONCURRENT_PLUGIN_SPAWNS {
        plugins.push(PluginConfig {
            enabled: Some(false),
            ..plugin_entry(&format!("disabled-{idx}"))
        });
    }
    plugins.push(PluginConfig {
        command: named_mock_plugin_command(
            "barrier_signal_init",
            &[&fifo, &shutdown_second],
            "second-manifest",
        ),
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(5_000),
        ..plugin_entry("second")
    });

    let clients = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, callback, None),
    )
    .await
    .expect("concurrent plugin spawns should unblock each other")
    .expect("enabled plugins should spawn");

    let names: Vec<String> = clients.iter().map(|client| client.name()).collect();
    assert_eq!(names, vec!["first-manifest", "second-manifest"]);

    shutdown_plugins(&clients).await;
    assert!(shutdown_first.exists());
    assert!(shutdown_second.exists());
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
async fn spawn_plugins_shuts_down_started_plugins_and_cancels_siblings_on_partial_failure() {
    let dir = TempDir::new().expect("create temp dir");
    let init_ack_fifo = dir.path().join("init-ack.fifo");
    let fail_trigger_fifo = dir.path().join("fail-trigger.fifo");
    make_fifo(&init_ack_fifo);
    make_fifo(&fail_trigger_fifo);
    let shutdown_marker = dir.path().join("first-plugin-shutdown");
    let healthy_pid_file = dir.path().join("healthy.pid");
    let slow_pid_file = dir.path().join("slow.pid");
    let callback = test_callback(dir.path());

    let plugins = vec![
        PluginConfig {
            command: named_mock_plugin_command(
                "init_ack_signal",
                &[&init_ack_fifo, &shutdown_marker, &healthy_pid_file],
                "healthy-first",
            ),
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            ..plugin_entry("healthy-first")
        },
        PluginConfig {
            command: mock_plugin_command("barrier_wait_fail_init", &[&fail_trigger_fifo]),
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            ..plugin_entry("broken-second")
        },
        PluginConfig {
            command: mock_plugin_command(
                "barrier_relay_hang_init",
                &[&init_ack_fifo, &fail_trigger_fifo, &slow_pid_file],
            ),
            timeout_ms: Some(30_000),
            startup_timeout_ms: Some(30_000),
            ..plugin_entry("slow-third")
        },
    ];

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, callback, None),
    )
    .await
    .expect("sibling failure should cancel slow initializing plugin promptly")
    .expect_err("second plugin failure should abort spawn_plugins");

    assert!(
        err.to_string()
            .contains("failed to start plugin `broken-second`"),
        "unexpected error: {err:#}"
    );
    assert!(
        shutdown_marker.exists(),
        "already-started plugin must be cleanly shut down when a sibling fails"
    );
    let healthy_pid = read_pid(&healthy_pid_file);
    let slow_pid = read_pid(&slow_pid_file);
    assert!(
        !is_pid_alive(healthy_pid),
        "already-started plugin process {healthy_pid} must be exited and reaped"
    );
    assert!(
        !is_pid_alive(slow_pid),
        "cancelled sibling plugin process {slow_pid} must be exited and reaped"
    );
}

#[tokio::test]
async fn spawn_plugins_returns_first_error_in_config_order_when_later_plugin_fails_faster() {
    let dir = TempDir::new().expect("create temp dir");
    let first_failed_fifo = dir.path().join("first-failed.fifo");
    let second_failed_fifo = dir.path().join("second-failed.fifo");
    make_fifo(&first_failed_fifo);
    make_fifo(&second_failed_fifo);
    let callback = test_callback(dir.path());

    let mut first_cmd = mock_plugin_command(
        "fail_init_then_relay_eof",
        &[&first_failed_fifo, &second_failed_fifo],
    );
    first_cmd.push("first failure".to_owned());

    let mut second_cmd = mock_plugin_command(
        "wait_then_fail_init_signal_eof",
        &[&first_failed_fifo, &second_failed_fifo],
    );
    second_cmd.push("second failure".to_owned());

    let plugins = vec![
        PluginConfig {
            command: first_cmd,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            ..plugin_entry("broken-first")
        },
        PluginConfig {
            command: second_cmd,
            timeout_ms: Some(5_000),
            startup_timeout_ms: Some(5_000),
            ..plugin_entry("broken-second")
        },
    ];

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, callback, None),
    )
    .await
    .expect("failing plugins should finish promptly")
    .expect_err("failing plugins should error");

    let chain = format!("{err:#}");
    assert!(
        chain.contains("failed to start plugin `broken-first`"),
        "expected first plugin in config order, got: {chain}"
    );
    assert!(
        chain.contains("first failure"),
        "expected first plugin's error message, got: {chain}"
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

fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

fn named_mock_plugin_command(mode: &str, args: &[&Path], plugin_name: &str) -> Vec<String> {
    let mut command = mock_plugin_command(mode, args);
    command.push("--plugin-name".to_owned());
    command.push(plugin_name.to_owned());
    command
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("parse pid")
}
