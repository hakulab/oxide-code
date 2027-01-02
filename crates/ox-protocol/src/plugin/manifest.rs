//! Plugin initialization handshake, manifest, capabilities, and protocol negotiation.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(doc)]
use super::SessionMode;
use super::{
    HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_COMMANDS,
    HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_SELECT,
    HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE, PluginCommand, PluginHint,
    PluginHookSubscription, PromptSection, ToolDefinition,
};

/// Plugin protocol version negotiated during `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// All plugin protocol versions supported by this host build.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[u32] = &[PROTOCOL_VERSION];

/// Default RPC request timeout for a plugin process (30 seconds).
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 30_000;

/// Host request method sent to restart a single named sub-service managed by a plugin.
pub const METHOD_SERVICE_RESTART: &str = "service/restart";

/// Host request method sent to query aggregated usage and spend summaries.
pub const METHOD_STATS_SUMMARY: &str = "stats/summary";

/// Host-side capabilities advertised to a plugin during `initialize`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct HostCapabilities {
    /// Whether the host sends `$/cancelRequest` notifications for cancelled in-flight RPCs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancellation: bool,
    /// Standardized `host/*` callback methods handled by the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_callbacks: Vec<String>,
}

impl HostCapabilities {
    /// Returns the default v1 host capabilities supported by `ox-core`.
    pub fn v1_default() -> Self {
        Self {
            cancellation: true,
            host_callbacks: vec![
                HOST_METHOD_ASK_PERMISSION.to_owned(),
                HOST_METHOD_COMPLETE.to_owned(),
                HOST_METHOD_EMIT_HINT.to_owned(),
                HOST_METHOD_ENQUEUE_PROMPT.to_owned(),
                HOST_METHOD_INVOKE_TOOL.to_owned(),
                HOST_METHOD_LIST_COMMANDS.to_owned(),
                HOST_METHOD_LIST_PEERS.to_owned(),
                HOST_METHOD_LOG.to_owned(),
                HOST_METHOD_NOTICE.to_owned(),
                HOST_METHOD_SELECT.to_owned(),
                HOST_METHOD_SEND_MESSAGE.to_owned(),
                HOST_METHOD_STANDING_STATE.to_owned(),
            ],
        }
    }

    /// Returns `true` when no capabilities are advertised.
    pub fn is_empty(&self) -> bool {
        !self.cancellation && self.host_callbacks.is_empty()
    }
}

/// Parameters sent by the host in the `initialize` handshake request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(
    test,
    schemars(bound = "C: schemars::JsonSchema + Default + Serialize")
)]
#[serde(bound(deserialize = "C: Deserialize<'de> + Default"))]
pub struct InitializeParams<C = Value> {
    /// Preferred plugin protocol version proposed by the host. Defaults to [`PROTOCOL_VERSION`].
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    /// All plugin protocol versions supported by the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocol_versions: Vec<u32>,
    /// Host capabilities advertised to the plugin during handshake.
    #[serde(default, skip_serializing_if = "HostCapabilities::is_empty")]
    pub capabilities: HostCapabilities,
    /// Opaque plugin configuration forwarded verbatim from `[[plugins]].config`.
    #[serde(default)]
    pub config: C,
}

impl<C: Default> Default for InitializeParams<C> {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            supported_protocol_versions: Vec::new(),
            capabilities: HostCapabilities::default(),
            config: C::default(),
        }
    }
}

const fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// Optional plugin-side protocol capabilities advertised in [`PluginManifest`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire DTO mirrors independent JSON boolean capability flags"
)]
pub struct PluginCapabilities {
    /// Whether the plugin honors `$/cancelRequest` notifications.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancellation: bool,
    /// Whether the plugin implements dynamic `command/list` queries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_commands: bool,
    /// Whether the plugin implements dynamic `prompt/sections` queries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_prompt_sections: bool,
    /// Whether the plugin emits `task/*` notifications and handles `task/cancel` requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_tasks: bool,
    /// Whether the plugin handles `task/detach` requests to promote foreground tool calls to
    /// background tasks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub task_detach: bool,
    /// Whether the plugin implements `service/restart` for individual managed sub-services.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub service_restart: bool,
    /// Whether the plugin acts as a permission classifier (unlocking [`SessionMode::Auto`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_classifier: bool,
    /// Whether the plugin implements `stats/summary` queries for aggregated usage and spend.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stats_summary: bool,
    /// Whether the plugin maintains standing hooks that may emit `host/standing_state`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub standing_hooks: bool,
    /// Whether the plugin implements provider authentication (`auth/*`) RPCs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_auth: bool,
    /// Whether the plugin implements inline composer suggestions via `prompt/suggest`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt_suggest: bool,
}

impl PluginCapabilities {
    /// Returns `true` when no optional capabilities are advertised.
    pub const fn is_empty(&self) -> bool {
        !self.cancellation
            && !self.dynamic_commands
            && !self.dynamic_prompt_sections
            && !self.background_tasks
            && !self.task_detach
            && !self.service_restart
            && !self.permission_classifier
            && !self.stats_summary
            && !self.standing_hooks
            && !self.provider_auth
            && !self.prompt_suggest
    }
}

/// Health state of a managed sub-service reported by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PluginServiceState {
    /// Service initialized and is serving requests normally.
    Ready,
    /// Service requires interactive user authentication before it can connect.
    AuthRequired,
    /// Service is partially available or operating with warnings.
    Degraded,
    /// Service failed to initialize or is unavailable.
    Failed,
    /// Unrecognized health state emitted by a newer plugin.
    #[serde(other)]
    Unknown,
}

/// Status entry for a single sub-service managed by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginServiceStatus {
    /// Stable service identifier within the plugin.
    pub name: String,
    /// Current health state of the service.
    pub state: PluginServiceState,
    /// Optional concise summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional failure or degradation detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parameters for the `service/restart` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ServiceRestartParams {
    /// Stable service identifier matching [`PluginServiceStatus::name`].
    pub name: String,
}

/// Result returned by a plugin in response to `service/restart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ServiceRestartResult {
    /// Updated status of the restarted service.
    pub service: PluginServiceStatus,
    /// Optional refreshed plugin manifest when restarting the service changed tools,
    /// commands, prompt sections, or the full services list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PluginManifest>,
}

/// Outcome severity for a plugin-reported diagnostic check in [`PluginManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PluginDiagnosticStatus {
    /// Diagnostic check passed with no issues.
    Pass,
    /// Diagnostic check completed with non-fatal warnings.
    Warn,
    /// Diagnostic check failed and requires attention.
    Fail,
    /// Unrecognized diagnostic status emitted by a newer plugin.
    #[serde(other)]
    Unknown,
}

/// Single diagnostic check reported by a plugin in its [`PluginManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginDiagnostic {
    /// Stable diagnostic identifier within the plugin (for example `policy`).
    pub name: String,
    /// Outcome severity of the diagnostic check.
    pub status: PluginDiagnosticStatus,
    /// One-line summary of the diagnostic outcome.
    pub summary: String,
    /// Supporting detail lines (paths, rules, or warnings).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

/// Capabilities and metadata returned by a plugin in response to `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginManifest {
    /// Plugin identifier.
    pub name: String,
    /// Semantic version string reported by the plugin.
    pub version: String,
    /// Protocol version explicitly selected by the plugin, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    /// All protocol versions supported by the plugin, when not pinning a single version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocol_versions: Vec<u32>,
    /// Optional protocol capabilities advertised by the plugin.
    #[serde(default, skip_serializing_if = "PluginCapabilities::is_empty")]
    pub capabilities: PluginCapabilities,
    /// Tools provided by the plugin.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Commands provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
    /// Lifecycle hooks subscribed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<PluginHookSubscription>,
    /// Static system prompt sections contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_sections: Vec<PromptSection>,
    /// Media types or wildcard patterns (for example `application/pdf`, `video/*`) supported by
    /// this plugin's `attachment/convert` RPC.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_converters: Vec<String>,
    /// Static contextual hints contributed by the plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<PluginHint>,
    /// Whether this plugin handles custom conversation compaction via `compaction/compact`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compaction: bool,
    /// Status of sub-services managed by this plugin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<PluginServiceStatus>,
    /// Diagnostic checks reported by this plugin (surfaced by `ox doctor`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PluginDiagnostic>,
}

impl PluginManifest {
    /// Creates a minimal [`PluginManifest`] for `name` and `version` targeting [`PROTOCOL_VERSION`]
    /// with empty capability and extension lists.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            protocol_version: Some(PROTOCOL_VERSION),
            supported_protocol_versions: Vec::new(),
            capabilities: PluginCapabilities::default(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: false,
            services: Vec::new(),
            diagnostics: Vec::new(),
        }
    }
}

/// Protocol version and capability set agreed upon during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedProtocol {
    /// Negotiated protocol version.
    pub version: u32,
    /// Plugin capabilities advertised in the manifest.
    pub capabilities: PluginCapabilities,
}

/// Error returned when the host and plugin share no compatible protocol version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolVersionMismatch {
    /// Protocol versions supported by the host.
    pub host_versions: Vec<u32>,
    /// Protocol versions advertised by the plugin.
    pub plugin_versions: Vec<u32>,
}

impl fmt::Display for ProtocolVersionMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.plugin_versions.is_empty() {
            write!(
                f,
                "incompatible plugin protocol version: host supports {:?}, plugin advertised no protocol versions",
                self.host_versions
            )
        } else {
            write!(
                f,
                "incompatible plugin protocol version: host supports {:?}, plugin supports {:?}",
                self.host_versions, self.plugin_versions
            )
        }
    }
}

impl std::error::Error for ProtocolVersionMismatch {}

/// Negotiates a shared protocol version and capability set between the host and a plugin manifest.
///
/// Resolution order:
/// 1. If [`PluginManifest::protocol_version`] is `Some(v)`, accepts `v` when present in
///    `host_versions` and rejects otherwise.
/// 2. Else if [`PluginManifest::supported_protocol_versions`] is non-empty, picks the highest
///    version common to both lists and rejects if disjoint.
/// 3. Else rejects because the manifest advertised no protocol version.
pub fn negotiate_protocol(
    host_versions: &[u32],
    manifest: &PluginManifest,
) -> Result<NegotiatedProtocol, ProtocolVersionMismatch> {
    let version = if let Some(v) = manifest.protocol_version {
        if host_versions.contains(&v) {
            v
        } else {
            return Err(ProtocolVersionMismatch {
                host_versions: host_versions.to_vec(),
                plugin_versions: vec![v],
            });
        }
    } else {
        manifest
            .supported_protocol_versions
            .iter()
            .copied()
            .filter(|v| host_versions.contains(v))
            .max()
            .ok_or_else(|| ProtocolVersionMismatch {
                host_versions: host_versions.to_vec(),
                plugin_versions: manifest.supported_protocol_versions.clone(),
            })?
    };

    Ok(NegotiatedProtocol {
        version,
        capabilities: manifest.capabilities.clone(),
    })
}
