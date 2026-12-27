//! Offline stdio integration tests for the `ox-plugin-schedule` binary.

use std::process::Stdio;

use ox_jsonrpc::{LineReader, ParsedFrame, Request, Response, parse_frame, write_message};
use ox_protocol::plugin::{
    CommandListResult, HOST_METHOD_STANDING_STATE, HostStandingStateParams, PluginCommandOutput,
    PluginManifest, ToolCallResult,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::process::Command;

#[test]
fn version_flag_prints_package_version() {
    let output = std::process::Command::new(schedule_bin())
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ox-plugin-schedule"));
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")));
}

#[tokio::test]
async fn stdio_binary_handles_lifecycle_commands_tools_and_eof_shutdown() {
    let dir = TempDir::new().expect("tempdir");
    let store_path = dir.path().join("schedules.json");

    let mut child = Command::new(schedule_bin())
        .env("OX_SCHEDULE_STORE", &store_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ox-plugin-schedule");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = LineReader::new(stdout);

    let (init_resp, init_notifs) = rpc_call(
        &mut stdin,
        &mut reader,
        &Request::new(1, "initialize", json!({ "protocol_version": 1 })),
    )
    .await;
    assert_eq!(init_notifs, Vec::new());
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.into_result().expect("init ok")).expect("manifest");
    assert_eq!(manifest.name, "ox-plugin-schedule");
    assert!(manifest.capabilities.standing_hooks);

    let (cmd_list_resp, _) = rpc_call(
        &mut stdin,
        &mut reader,
        &Request::new(2, "command/list", json!({})),
    )
    .await;
    let cmd_list: CommandListResult =
        serde_json::from_value(cmd_list_resp.into_result().expect("cmd list ok"))
            .expect("decode command/list");
    assert_eq!(cmd_list.commands.len(), 1);
    assert_eq!(cmd_list.commands[0].name, "schedule");

    let (add_out, add_notifs) = invoke_schedule_cmd(
        &mut stdin,
        &mut reader,
        3,
        "add every 10m Check status",
        Some("session-1"),
    )
    .await;
    assert!(add_out.content.contains("schedule-1"));
    assert_standing_state(&add_notifs, 1);

    let (pause_out, pause_notifs) =
        invoke_schedule_cmd(&mut stdin, &mut reader, 4, "pause schedule-1", None).await;
    assert!(pause_out.content.contains("Paused schedule `schedule-1`"));
    assert_standing_state(&pause_notifs, 0);

    let (resume_out, resume_notifs) =
        invoke_schedule_cmd(&mut stdin, &mut reader, 5, "resume schedule-1", None).await;
    assert!(resume_out.content.contains("Resumed schedule `schedule-1`"));
    assert_standing_state(&resume_notifs, 1);

    let (cancel_resp, cancel_notifs) = rpc_call(
        &mut stdin,
        &mut reader,
        &Request::new(
            6,
            "tool/call",
            json!({
                "name": "schedule_cancel",
                "arguments": { "id": "schedule-1" },
                "session_id": "session-1"
            }),
        ),
    )
    .await;
    let cancel_out: ToolCallResult =
        serde_json::from_value(cancel_resp.into_result().expect("cancel ok"))
            .expect("decode cancel");
    assert!(!cancel_out.is_error);
    assert_standing_state(&cancel_notifs, 0);

    // Closing stdin (EOF) shuts down cleanly without hanging.
    drop(stdin);
    let status = child.wait().await.expect("wait child");
    assert!(status.success());
}

fn schedule_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ox-plugin-schedule")
}

async fn rpc_call(
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut LineReader<tokio::process::ChildStdout>,
    req: &Request,
) -> (Response, Vec<Request>) {
    write_message(stdin, req).await.expect("write request");
    let mut notifications = Vec::new();
    loop {
        let line = reader
            .read_line()
            .await
            .expect("read line")
            .expect("unexpected EOF");
        match parse_frame(&line).expect("parse frame") {
            ParsedFrame::Response(resp) => return (resp, notifications),
            ParsedFrame::Request(frame) => notifications.push(frame),
        }
    }
}

async fn invoke_schedule_cmd(
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut LineReader<tokio::process::ChildStdout>,
    id: i64,
    args: &str,
    session_id: Option<&str>,
) -> (PluginCommandOutput, Vec<Request>) {
    let params = match session_id {
        Some(sid) => json!({ "name": "schedule", "args": args, "context": { "session_id": sid } }),
        None => json!({ "name": "schedule", "args": args }),
    };
    let (resp, notifs) = rpc_call(stdin, reader, &Request::new(id, "command/invoke", params)).await;
    let out = serde_json::from_value(resp.into_result().expect("command ok")).expect("decode out");
    (out, notifs)
}

fn assert_standing_state(notifs: &[Request], expected_active: usize) {
    assert_eq!(notifs.len(), 1, "expected 1 standing_state notification");
    assert_eq!(notifs[0].method, HOST_METHOD_STANDING_STATE);
    let parsed: HostStandingStateParams =
        serde_json::from_value(notifs[0].params.clone().expect("standing params"))
            .expect("decode standing_state");
    assert_eq!(parsed.active_count, expected_active);
}
