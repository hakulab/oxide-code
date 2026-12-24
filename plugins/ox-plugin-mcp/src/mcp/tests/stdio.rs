use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use super::super::*;
use super::test_stdio_config;
use crate::config::{CommandSpec, StdioServerConfig};

#[tokio::test]
async fn resolve_stdio_env_and_clear_proxy_apply_precedence() {
    let mut token_file = NamedTempFile::new().expect("temp token file");
    writeln!(token_file, "  secret-from-file  ").expect("write token");

    let cfg = StdioServerConfig {
        env: BTreeMap::from([
            ("OVERRIDE_KEY".to_owned(), "from-env".to_owned()),
            (
                "HTTP_PROXY".to_owned(),
                "http://explicit-proxy:8080".to_owned(),
            ),
        ]),
        env_files: BTreeMap::from([
            ("FILE_KEY".to_owned(), token_file.path().to_path_buf()),
            (
                "OVERRIDE_KEY".to_owned(),
                PathBuf::from("/nonexistent/ignored"),
            ),
        ]),
        clear_proxy: true,
        ..test_stdio_config(CommandSpec::Single("echo".to_owned()))
    };

    let resolved = resolve_stdio_env(&cfg).await.expect("resolve stdio env");
    assert_eq!(
        resolved.get("FILE_KEY").map(String::as_str),
        Some("secret-from-file")
    );
    assert_eq!(
        resolved.get("OVERRIDE_KEY").map(String::as_str),
        Some("from-env")
    );

    let cmd = build_stdio_command("echo", &[], &cfg, resolved);
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.as_std().get_envs().collect();
    for var in PROXY_ENV_VARS {
        if var == "HTTP_PROXY" {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&Some(OsStr::new("http://explicit-proxy:8080")))
            );
        } else {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&None),
                "expected `{var}` to be removed"
            );
        }
    }
    assert_eq!(
        envs.get(OsStr::new("FILE_KEY")),
        Some(&Some(OsStr::new("secret-from-file")))
    );
}

#[tokio::test]
async fn stdio_client_ignores_notifications_and_blank_lines() {
    let mock_mcp = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mock_mcp.sh")
        .to_string_lossy()
        .into_owned();
    let noisy_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec![
        "sh".into(),
        mock_mcp,
        "noisy".into(),
    ])));

    let client = McpClient::connect("noisy", &noisy_cfg, None, &CancellationToken::new())
        .await
        .expect("noisy server handshake should succeed");
    client.shutdown().await;
}

#[tokio::test]
async fn stdio_client_fails_on_premature_eof() {
    let eof_cfg = McpServerConfig::Stdio(test_stdio_config(CommandSpec::List(vec!["true".into()])));

    let err = McpClient::connect("eof", &eof_cfg, None, &CancellationToken::new())
        .await
        .err()
        .expect("eof should fail");
    assert!(matches!(err, McpError::Initialize { .. }));
}

#[tokio::test]
async fn stdio_client_times_out_on_stalled_server() {
    let timeout_cfg = McpServerConfig::Stdio(StdioServerConfig {
        timeout_ms: Some(50),
        ..test_stdio_config(CommandSpec::List(vec!["sleep".into(), "5".into()]))
    });

    let err = McpClient::connect("timeout", &timeout_cfg, None, &CancellationToken::new())
        .await
        .err()
        .expect("stalled server should time out");
    assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "initialize"));
}

#[tokio::test]
async fn drain_child_stderr_skips_blank_bounds_tail_and_caps_oversized_lines() {
    let mut input = String::from("\n   \t  \n");
    for idx in 1..=(MAX_STDERR_TAIL_LINES + 2) {
        _ = writeln!(input, "line {idx}");
    }
    let oversized = format!(
        "{}{}\nafter-oversized\n",
        "x".repeat(MAX_STDERR_LINE_BYTES),
        "y".repeat(64)
    );
    input.push_str(&oversized);

    let (mut writer, reader) = tokio::io::duplex(MAX_STDERR_LINE_BYTES * 2);
    let write_task = tokio::spawn(async move {
        writer
            .write_all(input.as_bytes())
            .await
            .expect("write mock child stderr");
    });

    let tail = Arc::new(StdMutex::new(VecDeque::with_capacity(
        MAX_STDERR_TAIL_LINES,
    )));
    drain_child_stderr(reader, "demo".to_owned(), Arc::clone(&tail)).await;
    write_task.await.expect("writer task");

    let captured: Vec<String> = tail.lock().expect("lock tail").iter().cloned().collect();
    assert_eq!(captured.len(), MAX_STDERR_TAIL_LINES);
    assert_eq!(captured[0], "line 5");
    assert_eq!(captured[MAX_STDERR_TAIL_LINES - 3], "line 12");
    assert_eq!(
        captured[MAX_STDERR_TAIL_LINES - 2].len(),
        MAX_STDERR_LINE_BYTES
    );
    assert!(
        captured[MAX_STDERR_TAIL_LINES - 2]
            .bytes()
            .all(|b| b == b'x')
    );
    assert_eq!(captured[MAX_STDERR_TAIL_LINES - 1], "after-oversized");
}
