//! NDJSON-RPC 2.0 wire protocol types for `ox-plugin-compaction`.

pub(crate) use ox_protocol::plugin::{
    CompactionRpcParams, CompactionRpcResult, HOST_METHOD_COMPLETE, HostCompleteParams,
    HostCompleteResult, PluginManifest, WireContentBlock, WireMessage, WireRole,
};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactionPluginConfig {
    pub(crate) max_tokens: Option<u32>,
}

pub(crate) type InitializeParams = ox_protocol::plugin::InitializeParams<CompactionPluginConfig>;

pub(crate) type CompactionParams = CompactionRpcParams;
