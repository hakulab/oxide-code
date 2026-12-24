//! Dynamic per-session router for ACP client `fs/*` and `terminal/*` capabilities with
//! transparent fallback to underlying workspace tools when no capable client is attached.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use ox_core::tools::Tool;
use ox_sys::sync::lock_unpoisoned;

use crate::client_rpc::ClientRpcHandle;
use crate::event_bus::ClientId;
use crate::proxy_fs::{AcpEditTool, AcpReadTool, AcpWriteTool, ProxiedFileTracker};
use crate::proxy_terminal::{
    AcpBashOutputTool, AcpBashStopTool, AcpBashTool, ProxiedTerminalRegistry,
};
use crate::server::protocol::AcpClientCapabilities;

struct CapableClient {
    client_id: ClientId,
    caps: AcpClientCapabilities,
    rpc: ClientRpcHandle,
}

/// Per-session router selecting the most recently attached client advertising a requested
/// `fs/*` or `terminal/*` capability, falling back to underlying workspace tools when none is
/// attached.
pub struct CapabilityRouter {
    session_id: String,
    proxy_enabled: bool,
    clients: Mutex<Vec<CapableClient>>,
    fallbacks: Mutex<HashMap<String, Arc<dyn Tool>>>,
    terminal_registry: Mutex<Option<Weak<ProxiedTerminalRegistry>>>,
}

/// Bitmask selecting which dynamic ACP tool overrides [`CapabilityRouter::build_dynamic_tools`]
/// builds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DynamicToolsMask(u8);

impl DynamicToolsMask {
    pub(crate) const READ: Self = Self(1 << 0);
    pub(crate) const WRITE: Self = Self(1 << 1);
    pub(crate) const EDIT: Self = Self(1 << 2);
    pub(crate) const TERMINAL: Self = Self(1 << 3);
    pub(crate) const ALL: Self =
        Self(Self::READ.0 | Self::WRITE.0 | Self::EDIT.0 | Self::TERMINAL.0);

    pub(crate) const fn from_capabilities(caps: AcpClientCapabilities) -> Self {
        let mut bits = 0;
        if caps.fs.read_text_file {
            bits |= Self::READ.0;
        }
        if caps.fs.write_text_file {
            bits |= Self::WRITE.0;
        }
        if caps.fs.read_text_file && caps.fs.write_text_file {
            bits |= Self::EDIT.0;
        }
        if caps.terminal {
            bits |= Self::TERMINAL.0;
        }
        Self(bits)
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl CapabilityRouter {
    /// Creates an empty capability router for `session_id`.
    pub fn new(session_id: String, proxy_enabled: bool) -> Self {
        Self {
            session_id,
            proxy_enabled,
            clients: Mutex::new(Vec::new()),
            fallbacks: Mutex::new(HashMap::new()),
            terminal_registry: Mutex::new(None),
        }
    }

    /// Returns the ACP session identifier bound to this router.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Attaches or updates `client_id` as the most recently attached client.
    pub(crate) fn attach_client(
        &self,
        client_id: ClientId,
        caps: AcpClientCapabilities,
        rpc: ClientRpcHandle,
    ) {
        let effective = caps.effective_for_proxying(self.proxy_enabled);
        let mut guard = lock_unpoisoned(&self.clients);
        guard.retain(|c| c.client_id != client_id);
        guard.push(CapableClient {
            client_id,
            caps: effective,
            rpc,
        });
    }

    /// Detaches `client_id` and invalidates any client-owned terminal IDs in the session's
    /// `ProxiedTerminalRegistry`.
    pub fn detach_client(&self, client_id: ClientId) {
        lock_unpoisoned(&self.clients).retain(|c| c.client_id != client_id);
        let registry = lock_unpoisoned(&self.terminal_registry)
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(registry) = registry {
            registry.invalidate_client(client_id);
        }
    }

    /// Registers a fallback workspace tool (e.g. from `ox-plugin-tools`) used when no attached
    /// client advertises the corresponding ACP capability.
    pub fn set_fallback_tool(&self, name: impl Into<String>, tool: Arc<dyn Tool>) {
        lock_unpoisoned(&self.fallbacks).insert(name.into(), tool);
    }

    /// Looks up a registered fallback workspace tool by name.
    pub fn fallback_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        lock_unpoisoned(&self.fallbacks).get(name).cloned()
    }

    /// Returns the most recently attached client advertising `fs.readTextFile`, if any.
    pub(crate) fn rpc_for_read(&self) -> Option<(ClientId, ClientRpcHandle)> {
        if !self.proxy_enabled {
            return None;
        }
        let guard = lock_unpoisoned(&self.clients);
        guard
            .iter()
            .rev()
            .find(|c| c.caps.fs.read_text_file)
            .map(|c| (c.client_id, c.rpc.clone()))
    }

    /// Returns the most recently attached client advertising `fs.writeTextFile`, if any.
    pub(crate) fn rpc_for_write(&self) -> Option<(ClientId, ClientRpcHandle)> {
        if !self.proxy_enabled {
            return None;
        }
        let guard = lock_unpoisoned(&self.clients);
        guard
            .iter()
            .rev()
            .find(|c| c.caps.fs.write_text_file)
            .map(|c| (c.client_id, c.rpc.clone()))
    }

    /// Returns the most recently attached client advertising both `fs.readTextFile` and
    /// `fs.writeTextFile`, if any.
    pub(crate) fn rpc_for_read_write(&self) -> Option<(ClientId, ClientRpcHandle)> {
        if !self.proxy_enabled {
            return None;
        }
        let guard = lock_unpoisoned(&self.clients);
        guard
            .iter()
            .rev()
            .find(|c| c.caps.fs.read_text_file && c.caps.fs.write_text_file)
            .map(|c| (c.client_id, c.rpc.clone()))
    }

    /// Returns `true` when the client owning `fs.writeTextFile` also supports `fs.readTextFile`.
    pub(crate) fn write_client_can_read(&self, client_id: ClientId) -> bool {
        lock_unpoisoned(&self.clients)
            .iter()
            .find(|c| c.client_id == client_id)
            .is_some_and(|c| c.caps.fs.read_text_file)
    }

    /// Returns the most recently attached client advertising `terminal`, if any.
    pub(crate) fn rpc_for_terminal(&self) -> Option<(ClientId, ClientRpcHandle)> {
        if !self.proxy_enabled {
            return None;
        }
        let guard = lock_unpoisoned(&self.clients);
        guard
            .iter()
            .rev()
            .find(|c| c.caps.terminal)
            .map(|c| (c.client_id, c.rpc.clone()))
    }

    /// Looks up the RPC handle for a specific attached client (used for existing terminal IDs).
    pub(crate) fn rpc_for_client(&self, client_id: ClientId) -> Option<ClientRpcHandle> {
        lock_unpoisoned(&self.clients)
            .iter()
            .find(|c| c.client_id == client_id)
            .map(|c| c.rpc.clone())
    }

    /// Builds the dynamic tool override set (`read`, `write`, `edit`, `bash`, `bash_output`,
    /// `bash_stop`) backed by this router and returns the associated [`ProxiedTerminalRegistry`].
    pub(crate) fn build_dynamic_tools(
        self: &Arc<Self>,
        mask: DynamicToolsMask,
    ) -> (Vec<Arc<dyn Tool>>, Option<Arc<ProxiedTerminalRegistry>>) {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        if mask.contains(DynamicToolsMask::READ)
            || mask.contains(DynamicToolsMask::WRITE)
            || mask.contains(DynamicToolsMask::EDIT)
        {
            let tracker = Arc::new(ProxiedFileTracker::new());
            if mask.contains(DynamicToolsMask::READ) {
                tools.push(Arc::new(AcpReadTool::new(
                    Arc::clone(self),
                    Arc::clone(&tracker),
                )));
            }
            if mask.contains(DynamicToolsMask::WRITE) {
                tools.push(Arc::new(AcpWriteTool::new(
                    Arc::clone(self),
                    Arc::clone(&tracker),
                )));
            }
            if mask.contains(DynamicToolsMask::EDIT) {
                tools.push(Arc::new(AcpEditTool::new(Arc::clone(self), tracker)));
            }
        }

        let terminal_registry = if mask.contains(DynamicToolsMask::TERMINAL) {
            let registry = Arc::new(ProxiedTerminalRegistry::new(Arc::clone(self)));
            *lock_unpoisoned(&self.terminal_registry) = Some(Arc::downgrade(&registry));
            tools.push(Arc::new(AcpBashTool::new(Arc::clone(&registry))));
            tools.push(Arc::new(AcpBashOutputTool::new(Arc::clone(&registry))));
            tools.push(Arc::new(AcpBashStopTool::new(Arc::clone(&registry))));
            Some(registry)
        } else {
            None
        };

        (tools, terminal_registry)
    }

    /// Releases all tracked client terminals across attached clients (called on session shutdown).
    pub(crate) async fn release_all_terminals(&self) {
        let registry = lock_unpoisoned(&self.terminal_registry)
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(registry) = registry {
            registry.release_all().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ox_core::message::ToolSpec;
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput};
    use ox_jsonrpc::Response as RpcResponse;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{CapabilityRouter, DynamicToolsMask};
    use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
    use crate::server::protocol::{AcpClientCapabilities, ClientFsCapabilities};
    use crate::writer::OutboundWriter;

    struct FallbackReadTool;

    #[async_trait]
    impl Tool for FallbackReadTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read".to_owned(),
                description: "fallback read".to_owned(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::ok(format!(
                "fallback:{}",
                args["path"].as_str().unwrap_or("")
            )))
        }
    }

    #[tokio::test]
    async fn capability_router_routes_to_most_recent_client_and_falls_back_on_disconnect() {
        let dir = TempDir::new().expect("tempdir");
        let router = Arc::new(CapabilityRouter::new("session-1".to_owned(), true));
        router.set_fallback_tool("read", Arc::new(FallbackReadTool));

        let (tools, _term) = router.build_dynamic_tools(DynamicToolsMask::READ);
        let read_tool = Arc::clone(&tools[0]);
        let ctx = ToolContext::new(dir.path().to_path_buf());

        // No client attached -> falls back to workspace tool.
        let out = read_tool
            .execute(&ctx, json!({ "path": "a.txt" }))
            .await
            .expect("fallback");
        assert_eq!(out.content, "fallback:a.txt");

        // Attach client 1 with fs.read_text_file.
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let reg1 = Arc::new(PendingClientRpcRegistry::new());
        let rpc1 = ClientRpcHandle::new("session-1".to_owned(), w1, Arc::clone(&reg1));
        let fs_caps = AcpClientCapabilities {
            fs: ClientFsCapabilities {
                read_text_file: true,
                write_text_file: false,
            },
            ..AcpClientCapabilities::default()
        };
        router.attach_client(1, fs_caps, rpc1);

        // Attach client 2 (more recent) with fs.read_text_file -> client 2 wins.
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        let reg2 = Arc::new(PendingClientRpcRegistry::new());
        let rpc2 = ClientRpcHandle::new("session-1".to_owned(), w2, Arc::clone(&reg2));
        router.attach_client(2, fs_caps, rpc2);

        let tool_clone = Arc::clone(&read_tool);
        let ctx_clone = ctx.clone();
        let call = tokio::spawn(async move {
            tool_clone
                .execute(&ctx_clone, json!({ "path": "b.txt" }))
                .await
        });

        let req_raw = rx2
            .recv()
            .await
            .expect("client 2 receives fs/read_text_file");
        assert!(rx1.try_recv().is_err(), "client 1 must not be called");
        let req: Value = serde_json::from_str(&req_raw).expect("json");
        assert!(reg2.resolve(RpcResponse::ok(
            req["id"].clone(),
            json!({ "content": "from-client-2" }),
        )));
        let out2 = call.await.expect("join").expect("client 2 ok");
        assert!(out2.content.contains("from-client-2"));

        // Detach both clients -> falls back cleanly again.
        router.detach_client(2);
        router.detach_client(1);
        let out3 = read_tool
            .execute(&ctx, json!({ "path": "c.txt" }))
            .await
            .expect("fallback after detach");
        assert_eq!(out3.content, "fallback:c.txt");
    }
}
