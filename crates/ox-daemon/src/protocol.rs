//! Wire constants, DTOs, and pure ACP prompt block encoding helpers for `daemon/*` and private
//! `_session/*` JSON-RPC 2.0 methods.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ox_protocol::session::{
    AcpPromptBlock, AgentContextMetadata as SessionContextMetadataResult,
    PromptTokenBreakdown as SessionPromptTokenBreakdown, RestoredFileEntry, SESSION_BTW_METHOD,
    SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD, SESSION_CONTEXT_METADATA_METHOD,
    SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD, SESSION_INJECT_CONTEXT_METHOD,
    SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD, SESSION_STEERING_METHOD,
    SessionBtwParams, SessionBtwResult, SessionCloseParams, SessionCloseResult,
    SessionCompactParams, SessionCompactResult, SessionContextMetadataParams,
    SessionDetachTaskParams, SessionDetachTaskResult, SessionForkParams, SessionForkPoint,
    SessionForkResult, SessionInjectContextParams, SessionInjectContextResult,
    SessionInvokePluginCommandParams, SessionInvokePluginCommandResult, SessionRewindParams,
    SessionRewindResult, decode_acp_content_block, decode_acp_content_blocks,
    encode_base64_attachment_block, encode_prompt_block, encode_prompt_blocks,
};

/// JSON-RPC method returning daemon runtime metadata and liveness counters.
pub const DAEMON_STATUS_METHOD: &str = "daemon/status";

/// JSON-RPC method listing live sessions hosted by the daemon.
pub const DAEMON_LIST_SESSIONS_METHOD: &str = "daemon/list_sessions";

/// JSON-RPC method attaching the calling client to a live session with replay.
pub const DAEMON_ATTACH_METHOD: &str = "daemon/attach";

/// JSON-RPC method detaching the calling client from a live session without closing it.
pub const DAEMON_DETACH_METHOD: &str = "daemon/detach";

/// JSON-RPC method initiating a graceful (or forced) daemon shutdown.
pub const DAEMON_SHUTDOWN_METHOD: &str = "daemon/shutdown";

/// Client attachment mode sent in `daemon/attach`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonAttachMode {
    /// Interactive client receiving updates and permission or elicitation prompts.
    #[default]
    Interactive,
    /// Read-only observer receiving updates without permission or elicitation prompts.
    Observer,
}

/// Response payload for `daemon/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusResult {
    /// Operating system process ID of the daemon.
    pub pid: u32,
    /// `oxide-code` version string.
    #[serde(default)]
    pub version: String,
    /// Canonical UTF-8 path to the daemon executable, if resolved at startup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    /// Unix domain socket path bound by the daemon.
    pub socket_path: String,
    /// RFC 3339 startup timestamp.
    pub started_at: String,
    /// Daemon uptime in seconds.
    pub uptime_secs: u64,
    /// Whether this daemon was transparently auto-started.
    pub auto_started: bool,
    /// Number of connected clients currently attached to at least one live session.
    pub attached_clients: usize,
    /// Number of currently live hosted sessions.
    pub live_sessions: usize,
    /// Number of active standing hooks keeping the daemon alive.
    pub active_standing_hooks: usize,
    /// Effective configuration file path loaded by the daemon, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
}

/// Request parameters for `daemon/list_sessions`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonListSessionsParams {
    /// Optional working directory filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Summary of one live session returned in `daemon/list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionInfo {
    /// Session identifier.
    pub session_id: String,
    /// Canonical working directory path.
    pub cwd: String,
    /// Optional session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Active model identifier.
    pub model: String,
    /// Active session mode (`"manual"`, `"plan"`, `"auto"`, `"yolo"`).
    pub mode: String,
    /// Current session activity state (`"idle"`, `"running"`, `"waiting_permission"`,
    /// `"waiting_elicitation"`).
    pub state: String,
    /// Number of currently attached clients.
    pub attached_clients: usize,
    /// Most recent `session/update` sequence number emitted on this session.
    pub latest_seq: u64,
    /// Optional RFC 3339 creation timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Optional RFC 3339 last-update timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Response payload for `daemon/list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonListSessionsResult {
    /// Live sessions ordered by last update time descending.
    pub sessions: Vec<DaemonSessionInfo>,
}

/// Request parameters for `daemon/attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAttachParams {
    /// Live session identifier to attach to.
    pub session_id: String,
    /// Attachment mode.
    #[serde(default)]
    pub mode: DaemonAttachMode,
    /// Optional last sequence number observed by this client for ring-buffer delta replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
}

/// Response payload for `daemon/attach`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAttachResult {
    /// Attached session identifier.
    pub session_id: String,
    /// Effective attachment mode.
    pub mode: DaemonAttachMode,
    /// Current session activity state.
    pub state: String,
    /// Latest sequence number at attach time.
    pub latest_seq: u64,
    /// Replay source used (`"delta"` or `"snapshot"`).
    pub replayed_from: String,
    /// Current ACP `modes` object.
    pub modes: Value,
    /// Current ACP `configOptions` array.
    pub config_options: Value,
}

/// Request parameters for `daemon/detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonDetachParams {
    /// Live session identifier to detach from.
    pub session_id: String,
}

/// Request parameters for `daemon/shutdown`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonShutdownParams {
    /// When `true`, abort active turns immediately instead of waiting for graceful teardown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// When `true`, refuse shutdown if any live sessions are currently hosted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_idle: bool,
}

/// Response payload for `daemon/shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonShutdownResult {
    /// Whether shutdown was initiated (`true`) or refused because live sessions remain.
    #[serde(default = "default_true")]
    pub ok: bool,
    /// Number of live sessions that prevented an `onlyIfIdle` shutdown, if any.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub live_sessions: usize,
}

const fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field references"
)]
const fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{DaemonShutdownResult, DaemonStatusResult};

    #[test]
    fn daemon_status_deserializes_legacy_payload_without_version_or_exe_path() {
        let legacy = json!({
            "pid": 4242,
            "socketPath": "/tmp/ox/daemon.sock",
            "startedAt": "2026-01-01T00:00:00Z",
            "uptimeSecs": 12,
            "autoStarted": true,
            "attachedClients": 0,
            "liveSessions": 0,
            "activeStandingHooks": 0,
        });

        let status: DaemonStatusResult =
            serde_json::from_value(legacy).expect("legacy status payload deserializes");

        assert_eq!(status.pid, 4242);
        assert_eq!(status.version, "");
        assert_eq!(status.exe_path, None);
        assert_eq!(status.config_path, None);
    }

    #[test]
    fn daemon_status_roundtrips_exe_path() {
        let status = DaemonStatusResult {
            pid: 99,
            version: "0.2.0".to_owned(),
            exe_path: Some("/nix/store/aaa-oxide-code-0.2.0/bin/ox".to_owned()),
            socket_path: "/tmp/ox/daemon.sock".to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            uptime_secs: 5,
            auto_started: false,
            attached_clients: 1,
            live_sessions: 2,
            active_standing_hooks: 0,
            config_path: None,
        };

        let encoded = serde_json::to_value(&status).expect("serialize status");
        let decoded: DaemonStatusResult =
            serde_json::from_value(encoded.clone()).expect("deserialize status");

        assert_eq!(
            encoded["exePath"],
            json!("/nix/store/aaa-oxide-code-0.2.0/bin/ox")
        );
        assert_eq!(decoded, status);
    }

    #[test]
    fn daemon_shutdown_result_deserializes_legacy_and_refused_payloads() {
        let legacy: DaemonShutdownResult =
            serde_json::from_value(json!({ "ok": true })).expect("legacy shutdown result");
        assert_eq!(
            legacy,
            DaemonShutdownResult {
                ok: true,
                live_sessions: 0,
            }
        );

        let refused: DaemonShutdownResult =
            serde_json::from_value(json!({ "ok": false, "liveSessions": 3 }))
                .expect("refused shutdown result");
        assert_eq!(
            refused,
            DaemonShutdownResult {
                ok: false,
                live_sessions: 3,
            }
        );
    }
}
