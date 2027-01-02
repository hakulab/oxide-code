//! Local Unix-socket session host daemon client and server for `oxide-code`.
//!
//! The default `client` feature provides a lightweight NDJSON-RPC 2.0 client and transparent
//! auto-start helper with zero `ox-acp` dependency. Enabling the `server` feature adds the
//! multi-client Unix-socket daemon server and workspace plugin pool built on [`ox_acp`].

pub mod client;
pub mod config;
pub mod protocol;
#[cfg(feature = "server")]
pub mod server;
pub mod socket;
#[cfg(feature = "server")]
pub mod workspace_pool;

pub use client::{
    DaemonClient, DaemonFrame, spawn_detached_daemon, wait_for_daemon_connect,
    wait_for_daemon_stream,
};
pub use config::{
    DEFAULT_DETACHED_PERMISSION_TIMEOUT_SECS, DEFAULT_IDLE_TIMEOUT_SECS, DaemonConfig, DaemonMode,
    DetachedPermissionPolicyConfig,
};
pub use protocol::{
    AcpPromptBlock, DAEMON_ATTACH_METHOD, DAEMON_DETACH_METHOD, DAEMON_LIST_SESSIONS_METHOD,
    DAEMON_SHUTDOWN_METHOD, DAEMON_STATUS_METHOD, DaemonAttachMode, DaemonAttachParams,
    DaemonAttachResult, DaemonDetachParams, DaemonListSessionsParams, DaemonListSessionsResult,
    DaemonSessionInfo, DaemonShutdownParams, DaemonShutdownResult, DaemonStatusResult,
    RestoredFileEntry, SESSION_BTW_METHOD, SESSION_CLOSE_METHOD, SESSION_COMPACT_METHOD,
    SESSION_CONTEXT_METADATA_METHOD, SESSION_DETACH_TASK_METHOD, SESSION_FORK_METHOD,
    SESSION_INJECT_CONTEXT_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD,
    SESSION_STEERING_METHOD, SessionBtwParams, SessionBtwResult, SessionCloseParams,
    SessionCloseResult, SessionCompactParams, SessionCompactResult, SessionContextMetadataParams,
    SessionContextMetadataResult, SessionDetachTaskParams, SessionDetachTaskResult,
    SessionForkParams, SessionForkPoint, SessionForkResult, SessionInjectContextParams,
    SessionInjectContextResult, SessionInvokePluginCommandParams, SessionInvokePluginCommandResult,
    SessionPromptTokenBreakdown, SessionRewindParams, SessionRewindResult,
    decode_acp_content_block, decode_acp_content_blocks, encode_base64_attachment_block,
    encode_prompt_block, encode_prompt_blocks,
};
#[cfg(feature = "server")]
pub use server::{BoundDaemonServer, DaemonServer, DaemonServerConfig};
pub use socket::{
    MAX_SUN_PATH_BYTES, OX_DAEMON_SOCKET_ENV, OX_NO_DAEMON_ENV, default_log_path,
    default_log_path_from, resolve_socket_path, resolve_socket_path_from,
};
#[cfg(feature = "server")]
pub use workspace_pool::{
    WorkspaceLease, WorkspacePool, WorkspacePoolKey, WorkspaceStandingHooks, hash_serializable,
};
