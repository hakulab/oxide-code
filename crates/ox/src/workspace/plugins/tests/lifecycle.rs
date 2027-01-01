use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{PluginConfig, PluginError};
use ox_sys::process::is_pid_alive;
use tempfile::TempDir;

use super::super::lifecycle::{
    MAX_CONCURRENT_PLUGIN_SPAWNS, PluginSpawnInputs, collect_spawn_outcomes, spawn_plugins,
    spawn_plugins_and_hooks,
};
use super::super::{shutdown_plugins, spawn_plugins_best_effort};
use super::{plugin_entry, test_callback};
use crate::test_support::{make_fifo, mock_plugin_command};

const INNER_TEST_TIMEOUT_MS: u64 = 30_000;

#[tokio::test]
async fn spawn_plugins_skips_disabled_entries_even_with_empty_command() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = test_callback(dir.path());
    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("disabled-plugin")
    }];
    let clients = spawn_plugins(&disabled, None, callback, None)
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
        command: InitStepsBuilder::new()
            .plugin_name("first-manifest")
            .wait(&fifo)
            .reply()
            .shutdown(&shutdown_first)
            .build(),
        timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
        startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
        ..plugin_entry("first")
    }];
    for idx in 0..MAX_CONCURRENT_PLUGIN_SPAWNS {
        plugins.push(PluginConfig {
            enabled: Some(false),
            ..plugin_entry(&format!("disabled-{idx}"))
        });
    }
    plugins.push(PluginConfig {
        command: InitStepsBuilder::new()
            .plugin_name("second-manifest")
            .reply()
            .ack_log()
            .signal(&fifo)
            .shutdown(&shutdown_second)
            .build(),
        timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
        startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
        ..plugin_entry("second")
    });

    let clients = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, None, callback, None),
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
    let err = spawn_plugins(&bad, None, callback, None)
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
            command: InitStepsBuilder::new()
                .plugin_name("healthy-first")
                .pid(&healthy_pid_file)
                .reply()
                .ack_log()
                .signal(&init_ack_fifo)
                .shutdown(&shutdown_marker)
                .build(),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("healthy-first")
        },
        PluginConfig {
            command: InitStepsBuilder::new()
                .pid(&slow_pid_file)
                .wait(&init_ack_fifo)
                .signal(&fail_trigger_fifo)
                .drain_stdin()
                .build(),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("slow-second")
        },
        PluginConfig {
            command: InitStepsBuilder::new()
                .wait(&fail_trigger_fifo)
                .fail("init failed")
                .build(),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("broken-third")
        },
    ];

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, None, callback, None),
    )
    .await
    .expect("sibling failure should cancel slow initializing plugin promptly")
    .expect_err("third plugin failure should abort spawn_plugins");

    let chain = format!("{err:#}");
    assert!(
        chain.contains("failed to start plugin `broken-third`"),
        "expected failing plugin instead of earlier cancelled sibling, got: {chain}"
    );
    assert!(
        chain.contains("init failed"),
        "expected root-cause init error, got: {chain}"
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
    let second_ready_fifo = dir.path().join("second-ready.fifo");
    let first_failed_fifo = dir.path().join("first-failed.fifo");
    let second_failed_fifo = dir.path().join("second-failed.fifo");
    make_fifo(&second_ready_fifo);
    make_fifo(&first_failed_fifo);
    make_fifo(&second_failed_fifo);
    let second_failed_marker = dir.path().join("second-failed.marker");
    let callback = test_callback(dir.path());

    let plugins = vec![
        PluginConfig {
            command: InitStepsBuilder::new()
                .wait(&second_ready_fifo)
                .fail("first failure")
                .drain_stdin()
                .signal(&first_failed_fifo)
                .wait(&second_failed_fifo)
                .build(),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("broken-first")
        },
        PluginConfig {
            command: InitStepsBuilder::new()
                .signal(&second_ready_fifo)
                .wait(&first_failed_fifo)
                .fail("second failure")
                .touch(&second_failed_marker)
                .drain_stdin()
                .signal(&second_failed_fifo)
                .build(),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            startup_timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("broken-second")
        },
    ];

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        spawn_plugins(&plugins, None, callback, None),
    )
    .await
    .expect("failing plugins should finish promptly")
    .expect_err("failing plugins should error");

    assert!(
        second_failed_marker.exists(),
        "second plugin must have failed before spawn_plugins returned"
    );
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

#[test]
fn collect_spawn_outcomes_prefers_first_non_cancelled_error_and_retains_started_clients() {
    let (clients, failure) = collect_spawn_outcomes(vec![
        ("healthy-a", Ok("a")),
        ("cancelled-b", Err(PluginError::Cancelled)),
        (
            "failed-c",
            Err(PluginError::Rpc {
                code: -32000,
                message: "first real".to_owned(),
            }),
        ),
        ("healthy-d", Ok("d")),
        (
            "failed-e",
            Err(PluginError::Rpc {
                code: -32000,
                message: "second real".to_owned(),
            }),
        ),
    ]);
    assert_eq!(clients, vec!["a", "d"]);
    let (name, err) = failure.expect("expected first non-cancelled failure");
    assert_eq!(name, "failed-c");
    assert!(err.to_string().contains("first real"), "got {err}");

    let (only_cancelled_clients, fallback) = collect_spawn_outcomes::<&str>(vec![
        ("first-cancelled", Err(PluginError::Cancelled)),
        ("second-cancelled", Err(PluginError::Cancelled)),
    ]);
    assert_eq!(only_cancelled_clients, [] as [&str; 0]);
    let (name, err) = fallback.expect("expected fallback cancelled error");
    assert_eq!(name, "first-cancelled");
    assert!(matches!(err, PluginError::Cancelled), "got {err:?}");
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
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("first-healthy")
        },
        plugin_entry("middle-broken"),
        PluginConfig {
            enabled: Some(false),
            ..plugin_entry("skipped-disabled")
        },
        PluginConfig {
            command: mock_plugin_command("echo_shutdown", &[&marker_c]),
            timeout_ms: Some(INNER_TEST_TIMEOUT_MS),
            ..plugin_entry("last-healthy")
        },
    ];

    let (clients, failed) = spawn_plugins_best_effort(&plugins, None, callback, None).await;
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

#[tokio::test]
async fn spawn_plugins_runs_child_in_specified_workspace_workdir() {
    let dir = TempDir::new().expect("create temp dir");
    let workspace_dir = dir.path().join("workspace-child");
    std::fs::create_dir_all(&workspace_dir).expect("create workspace child dir");
    let canonical = std::fs::canonicalize(&workspace_dir).expect("canonicalize workspace dir");
    let pwd_log = dir.path().join("pwd.log");
    let callback = test_callback(&workspace_dir);

    let plugins = vec![PluginConfig {
        command: mock_plugin_command("pwd", &[&pwd_log]),
        timeout_ms: Some(5_000),
        ..plugin_entry("pwd-plugin")
    }];

    let clients = spawn_plugins(&plugins, Some(&workspace_dir), callback, None)
        .await
        .expect("spawn plugin in workspace workdir");
    assert_eq!(clients.len(), 1);
    _ = clients[0].shutdown().await;

    let recorded = std::fs::read_to_string(&pwd_log).expect("read pwd log");
    assert_eq!(recorded.trim(), canonical.display().to_string());
}

#[tokio::test]
async fn spawn_plugins_and_hooks_drops_callback_after_shutdown() {
    let dir = TempDir::new().expect("create temp dir");
    let pwd_log = dir.path().join("pwd.log");
    let wire: Arc<dyn ox_core::client::Wire> =
        Arc::new(ox_core::test_support::ScriptedWire::from_turns([]));
    let plugins = vec![PluginConfig {
        command: mock_plugin_command("pwd", &[&pwd_log]),
        timeout_ms: Some(5_000),
        ..plugin_entry("pwd-plugin")
    }];

    let (callback, hook_runner, clients) = spawn_plugins_and_hooks(PluginSpawnInputs {
        workdir: dir.path(),
        plugin_workdir: Some(dir.path()),
        plugins: &plugins,
        hooks: Vec::new(),
        wire: &wire,
        wire_model: ox_core::test_support::TEST_MODEL,
        model_resolver: None,
        hint_tx: None,
        lifecycle_tx: None,
        task_event_tx: None,
    })
    .await
    .expect("spawn plugins and hooks");
    let weak_cb = Arc::downgrade(&callback);

    shutdown_plugins(&clients).await;
    drop(clients);
    drop(hook_runner);
    drop(callback);

    assert!(
        weak_cb.upgrade().is_none(),
        "WorkspaceHostCallback must not stay pinned by a ScopedHostCallback -> PluginClient cycle"
    );
}

struct InitStepsBuilder(Vec<String>);

impl InitStepsBuilder {
    fn new() -> Self {
        Self(mock_plugin_command("init_steps", &[]))
    }

    fn plugin_name(mut self, name: &str) -> Self {
        self.0.push("--plugin-name".to_owned());
        self.0.push(name.to_owned());
        self
    }

    fn pid(mut self, path: &Path) -> Self {
        self.push_path_flag("--pid", path);
        self
    }

    fn wait(mut self, fifo: &Path) -> Self {
        self.push_path_flag("--wait", fifo);
        self
    }

    fn signal(mut self, fifo: &Path) -> Self {
        self.push_path_flag("--signal", fifo);
        self
    }

    fn touch(mut self, path: &Path) -> Self {
        self.push_path_flag("--touch", path);
        self
    }

    fn reply(mut self) -> Self {
        self.0.push("--reply".to_owned());
        self
    }

    fn ack_log(mut self) -> Self {
        self.0.push("--ack-log".to_owned());
        self
    }

    fn fail(mut self, message: &str) -> Self {
        self.0.push("--fail".to_owned());
        self.0.push(message.to_owned());
        self
    }

    fn drain_stdin(mut self) -> Self {
        self.0.push("--drain-stdin".to_owned());
        self
    }

    fn shutdown(mut self, marker: &Path) -> Self {
        self.push_path_flag("--shutdown", marker);
        self
    }

    fn build(self) -> Vec<String> {
        self.0
    }

    fn push_path_flag(&mut self, flag: &str, path: &Path) {
        self.0.push(flag.to_owned());
        self.0.push(path.to_string_lossy().into_owned());
    }
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("parse pid")
}
