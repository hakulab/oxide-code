//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;

use indoc::indoc;
use ox_jsonrpc::{DispatchAction, serve_ndjson};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::Mutex;
#[cfg(unix)]
use tokio::sync::oneshot;

use crate::config::McpConfig;
use crate::mcp::McpClient;
use crate::protocol::{
    CommandInvokeParams, CommandInvokeResult, PluginCommand, PluginManifest, PromptSection,
    RpcError, RpcRequest, RpcResponse, ToolCallParams, ToolCallResult, ToolDefinition,
    split_command_name, split_tool_name,
};

const MAX_PROMPT_DESCRIPTION_CHARS: usize = 120;

/// Stateful bridge holding connected MCP servers for a plugin session.
pub struct McpBridge {
    config: McpConfig,
    clients: BTreeMap<String, McpClient>,
    tools: Vec<ToolDefinition>,
    commands: Vec<PluginCommand>,
    prompt_sections: Vec<PromptSection>,
    initialized: bool,
}

impl McpBridge {
    /// Creates a new bridge for the given MCP configuration.
    pub fn new(config: McpConfig) -> Self {
        Self {
            config,
            clients: BTreeMap::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            prompt_sections: Vec::new(),
            initialized: false,
        }
    }

    /// Handles a single incoming JSON-RPC request and returns `(response, should_exit)`.
    pub async fn handle_request(&mut self, req: RpcRequest) -> (Option<RpcResponse>, bool) {
        let Some(id) = req.id else {
            return (None, false);
        };

        match req.method.as_str() {
            "initialize" => (
                Some(
                    self.handle_initialize(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "tools/list" => (Some(self.handle_tools_list(id).await), false),
            "tool/call" => (
                Some(
                    self.handle_tool_call(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "command/list" => (Some(self.handle_command_list(id).await), false),
            "command/invoke" => (
                Some(
                    self.handle_command_invoke(id, req.params.unwrap_or(Value::Null))
                        .await,
                ),
                false,
            ),
            "prompt/sections" => (Some(self.handle_prompt_sections(id).await), false),
            "shutdown" => {
                self.shutdown().await;
                (Some(RpcResponse::ok(id, json!({}))), true)
            }
            other => (
                Some(RpcResponse::err(id, RpcError::method_not_found(other))),
                false,
            ),
        }
    }

    async fn handle_initialize(&mut self, id: Value, params: Value) -> RpcResponse {
        if let Err(err) = self.merge_initialize_config(&params) {
            return RpcResponse::err(id, err);
        }
        match self.initialize().await {
            Ok(manifest) => json_response(id, manifest),
            Err(err) => RpcResponse::err(id, RpcError::internal_error(err)),
        }
    }

    fn merge_initialize_config(&mut self, params: &Value) -> Result<(), RpcError> {
        let Some(raw_config) = params.get("config") else {
            return Ok(());
        };
        if raw_config.is_null() {
            return Ok(());
        }
        let Some(obj) = raw_config.as_object() else {
            return Err(RpcError::invalid_params(
                "invalid initialize config: expected object",
            ));
        };
        if obj.is_empty() {
            return Ok(());
        }

        let inline_cfg: McpConfig = serde_json::from_value(raw_config.clone())
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))?;
        inline_cfg
            .validate()
            .map_err(|err| RpcError::invalid_params(format!("invalid initialize config: {err}")))?;

        if obj.contains_key("defer_tools") {
            self.config.defer_tools = inline_cfg.defer_tools;
        }
        self.config.servers.extend(inline_cfg.servers);
        Ok(())
    }

    async fn handle_tools_list(&mut self, id: Value) -> RpcResponse {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        RpcResponse::ok(id, json!({ "tools": &self.tools }))
    }

    async fn handle_tool_call(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "tool/call", raw_params, Self::call_tool)
            .await
    }

    async fn handle_command_list(&mut self, id: Value) -> RpcResponse {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        if let Err(err) = self.refresh_commands().await {
            return RpcResponse::err(id, RpcError::internal_error(err));
        }
        RpcResponse::ok(id, json!({ "commands": &self.commands }))
    }

    async fn handle_command_invoke(&mut self, id: Value, raw_params: Value) -> RpcResponse {
        self.dispatch_initialized(id, "command/invoke", raw_params, Self::invoke_command)
            .await
    }

    async fn handle_prompt_sections(&mut self, id: Value) -> RpcResponse {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        RpcResponse::ok(id, json!({ "sections": &self.prompt_sections }))
    }

    /// Shuts down all connected MCP servers cleanly.
    pub async fn shutdown(&mut self) {
        self.initialized = false;
        self.tools.clear();
        self.commands.clear();
        self.prompt_sections.clear();
        let clients = std::mem::take(&mut self.clients);
        for (_, client) in clients {
            client.shutdown().await;
        }
    }

    async fn initialize(&mut self) -> Result<PluginManifest, String> {
        self.shutdown().await;
        let mut clients = BTreeMap::new();
        let mut tools = Vec::new();
        let mut commands = Vec::new();

        let init_result: Result<(), String> = async {
            for (name, server_config) in &self.config.servers {
                let client = McpClient::connect(server_config)
                    .await
                    .map_err(|err| format!("failed to connect to MCP server `{name}`: {err}"))?;
                let deferred = self.config.should_defer_tools(server_config);
                let server_tools = match client.list_tools(name, deferred).await {
                    Ok(server_tools) => server_tools,

                    Err(err) => {
                        client.shutdown().await;
                        return Err(format!(
                            "failed to list tools from MCP server `{name}`: {err}"
                        ));
                    }
                };
                let server_commands = match client.list_prompts(name).await {
                    Ok(server_commands) => server_commands,

                    Err(err) => {
                        client.shutdown().await;
                        return Err(format!(
                            "failed to list prompts from MCP server `{name}`: {err}"
                        ));
                    }
                };
                tools.extend(server_tools);
                commands.extend(server_commands);
                clients.insert(name.clone(), client);
            }
            Ok(())
        }
        .await;

        if let Err(err) = init_result {
            for (_, client) in clients {
                client.shutdown().await;
            }
            return Err(err);
        }

        let prompt_sections: Vec<PromptSection> =
            build_mcp_tools_prompt_section(&tools).into_iter().collect();

        self.clients = clients;
        self.tools.clone_from(&tools);
        self.commands.clone_from(&commands);
        self.prompt_sections.clone_from(&prompt_sections);
        self.initialized = true;

        Ok(PluginManifest {
            name: env!("CARGO_PKG_NAME").to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            tools,
            commands,
            prompt_sections,
        })
    }

    async fn ensure_initialized(&mut self) -> Result<(), RpcError> {
        if !self.initialized {
            self.initialize().await.map_err(RpcError::internal_error)?;
        }
        Ok(())
    }

    async fn dispatch_initialized<'a, P, R, F, Fut>(
        &'a mut self,
        id: Value,
        method: &str,
        raw_params: Value,
        handler: F,
    ) -> RpcResponse
    where
        P: DeserializeOwned,
        R: Serialize,
        F: FnOnce(&'a Self, P) -> Fut,
        Fut: Future<Output = Result<R, RpcError>> + 'a,
    {
        if let Err(err) = self.ensure_initialized().await {
            return RpcResponse::err(id, err);
        }
        let params: P = match serde_json::from_value(raw_params) {
            Ok(parsed) => parsed,

            Err(err) => {
                return RpcResponse::err(
                    id,
                    RpcError::invalid_params(format!("invalid {method} params: {err}")),
                );
            }
        };
        match handler(self, params).await {
            Ok(result) => json_response(id, result),

            Err(err) => RpcResponse::err(id, err),
        }
    }

    async fn call_tool(&self, params: ToolCallParams) -> Result<ToolCallResult, RpcError> {
        let Some((server_name, tool_name)) = split_tool_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "tool name `{}` must be qualified as `<server>__<tool>`",
                params.name
            )));
        };

        let Some(client) = self.clients.get(server_name) else {
            return Err(RpcError::invalid_params(format!(
                "unknown MCP server `{server_name}`"
            )));
        };

        client
            .call_tool(tool_name, params.arguments)
            .await
            .map_err(|err| RpcError::internal_error(err.to_string()))
    }

    async fn refresh_commands(&mut self) -> Result<(), String> {
        let mut commands = Vec::new();
        for (name, client) in &self.clients {
            let server_commands = client
                .list_prompts(name)
                .await
                .map_err(|err| format!("failed to list prompts from MCP server `{name}`: {err}"))?;
            commands.extend(server_commands);
        }
        self.commands = commands;
        Ok(())
    }

    async fn invoke_command(
        &self,
        params: CommandInvokeParams,
    ) -> Result<CommandInvokeResult, RpcError> {
        let Some((server_name, prompt_name)) = split_command_name(&params.name) else {
            return Err(RpcError::invalid_params(format!(
                "command name `{}` must be qualified as `<server>:<prompt>`",
                params.name
            )));
        };

        let Some(client) = self.clients.get(server_name) else {
            return Err(RpcError::invalid_params(format!(
                "unknown MCP server `{server_name}`"
            )));
        };

        if let Some(cmd) = self.commands.iter().find(|c| c.name == params.name) {
            let missing: Vec<&str> = cmd
                .arguments
                .iter()
                .filter(|arg| {
                    arg.required
                        && params
                            .arguments
                            .get(&arg.name)
                            .is_none_or(|v| v.trim().is_empty())
                })
                .map(|arg| arg.name.as_str())
                .collect();
            if !missing.is_empty() {
                return Err(RpcError::invalid_params(format!(
                    "missing required arguments for `{}`: {}",
                    params.name,
                    missing.join(", ")
                )));
            }
        }

        client
            .get_prompt(prompt_name, &params.arguments)
            .await
            .map_err(|err| RpcError::internal_error(err.to_string()))
    }
}

fn build_mcp_tools_prompt_section(tools: &[ToolDefinition]) -> Option<PromptSection> {
    let mut by_server: BTreeMap<&str, Vec<&ToolDefinition>> = BTreeMap::new();
    for tool in tools.iter().filter(|tool| tool.deferred) {
        let server = split_tool_name(&tool.name).map_or("mcp", |(s, _)| s);
        by_server.entry(server).or_default().push(tool);
    }

    if by_server.is_empty() {
        return None;
    }

    let mut content = String::from(indoc! {"
        ## MCP Tools (Deferred)

        The following MCP tools are available on demand. Call `load_tool_schemas` with the tool names you need before invoking them.
    "});

    for (server, server_tools) in by_server {
        _ = writeln!(content, "\n### {server}");
        for tool in server_tools {
            let desc = compact_one_line(&tool.description, MAX_PROMPT_DESCRIPTION_CHARS);
            if desc.is_empty() {
                _ = writeln!(content, "- `{}`", tool.name);
            } else {
                _ = writeln!(content, "- `{}`: {desc}", tool.name);
            }
        }
    }

    Some(PromptSection {
        name: "mcp_tools".to_owned(),
        content,
    })
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = collapsed.chars().take(keep).collect();
    format!("{prefix}...")
}

fn json_response(id: Value, value: impl Serialize) -> RpcResponse {
    match serde_json::to_value(value) {
        Ok(val) => RpcResponse::ok(id, val),
        Err(err) => RpcResponse::err(id, RpcError::internal_error(err.to_string())),
    }
}

/// Runs the NDJSON JSON-RPC 2.0 plugin loop on stdio until `shutdown` or EOF.
pub async fn serve<R, W>(reader: R, writer: W, config: McpConfig) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_socket(reader, writer, config, None).await
}

/// Runs the NDJSON JSON-RPC 2.0 plugin loop on stdio and an optional Unix domain socket.
///
/// The socket file permissions are restricted to `0o600` after binding. Callers should place
/// `listen_path` inside a private directory with `0o700` permissions so other local users cannot
/// connect between `bind` and `chmod`. On non-Unix platforms, passing `Some(_)` returns
/// [`std::io::ErrorKind::Unsupported`].
#[cfg(unix)]
pub async fn serve_with_socket<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_socket_ready(reader, writer, config, listen_path, None).await
}

/// Runs the NDJSON JSON-RPC 2.0 plugin loop on stdio, rejecting Unix socket paths on non-Unix
/// platforms.
#[cfg(not(unix))]
pub async fn serve_with_socket<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if let Some(path) = listen_path {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "Unix domain sockets are not supported on this platform: {}",
                path.display()
            ),
        ));
    }

    let bridge = Arc::new(Mutex::new(McpBridge::new(config)));
    let stdio_result = serve_connection(reader, writer, Arc::clone(&bridge), true).await;
    bridge.lock().await.shutdown().await;
    stdio_result
}

#[cfg(unix)]
async fn serve_with_socket_ready<R, W>(
    reader: R,
    writer: W,
    config: McpConfig,
    listen_path: Option<PathBuf>,
    ready: Option<oneshot::Sender<()>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let bridge = Arc::new(Mutex::new(McpBridge::new(config)));
    let socket_server = match listen_path {
        Some(path) => Some(UnixSocketServer::start(path, Arc::clone(&bridge), ready)?),
        None => None,
    };

    let stdio_result = serve_connection(reader, writer, Arc::clone(&bridge), true).await;

    if let Some(server) = socket_server {
        server.shutdown().await;
    }
    bridge.lock().await.shutdown().await;

    stdio_result
}

async fn serve_connection<R, W>(
    reader: R,
    writer: W,
    bridge: Arc<Mutex<McpBridge>>,
    allow_shutdown: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_ndjson(reader, writer, async move |_lines, _writer, req| {
        if !allow_shutdown && req.method == "shutdown" {
            let id = req.id.expect("serve_ndjson filters notifications");
            return DispatchAction::Reply(RpcResponse::err(
                id,
                RpcError::invalid_request("shutdown is not permitted over Unix socket"),
            ));
        }

        match bridge.lock().await.handle_request(req).await {
            (Some(resp), true) if allow_shutdown => DispatchAction::Shutdown(resp),
            (Some(resp), _) => DispatchAction::Reply(resp),
            (None, _) => DispatchAction::Ignore,
        }
    })
    .await
}

#[cfg(unix)]
struct UnixSocketServer {
    _guard: SocketGuard,
    accept_task: tokio::task::JoinHandle<()>,
    tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
}

#[cfg(unix)]
impl UnixSocketServer {
    fn start(
        path: PathBuf,
        bridge: Arc<Mutex<McpBridge>>,
        ready: Option<oneshot::Sender<()>>,
    ) -> std::io::Result<Self> {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => {
                std::fs::remove_file(&path)?;
            }

            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("refusing to remove non-socket path {}", path.display()),
                ));
            }

            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}

            Err(err) => return Err(err),
        }
        let listener = UnixListener::bind(&path)?;
        let guard = SocketGuard(path);
        std::fs::set_permissions(&guard.0, std::fs::Permissions::from_mode(0o600))?;
        if let Some(tx) = ready {
            _ = tx.send(());
        }

        let tasks = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let accept_tasks = Arc::clone(&tasks);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_bridge = Arc::clone(&bridge);
                let mut tasks = accept_tasks.lock().await;
                while tasks.try_join_next().is_some() {}
                tasks.spawn(async move {
                    let (read_half, write_half) = stream.into_split();
                    _ = serve_connection(read_half, write_half, conn_bridge, false).await;
                });
            }
        });

        Ok(Self {
            _guard: guard,
            accept_task,
            tasks,
        })
    }

    async fn shutdown(self) {
        self.accept_task.abort();
        _ = self.accept_task.await;
        self.tasks.lock().await.shutdown().await;
    }
}

/// Removes a Unix domain socket file when dropped.
#[cfg(unix)]
struct SocketGuard(PathBuf);

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    #[cfg(unix)]
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    #[cfg(unix)]
    use tokio::net::UnixStream;
    use wiremock::MockServer;

    use super::*;
    use crate::config::{CommandSpec, HttpServerConfig, McpServerConfig, StdioServerConfig};
    use crate::test_support::MockMcpServerBuilder;

    #[tokio::test]
    async fn initialize_respects_defer_tools_and_omits_prompt_section_when_all_eager() {
        let server = MockServer::start().await;
        MockMcpServerBuilder::new()
            .path("/ping")
            .tool("ping", "Tool ping")
            .mount(&server)
            .await;
        MockMcpServerBuilder::new()
            .path("/search")
            .tool("search", "Tool search")
            .mount(&server)
            .await;

        let make_server = |endpoint: &str, defer_tools: Option<bool>| {
            McpServerConfig::Http(HttpServerConfig {
                url: format!("{}{endpoint}", server.uri()),
                headers: BTreeMap::new(),
                timeout_ms: Some(5_000),
                defer_tools,
            })
        };

        let mut mixed_servers = BTreeMap::new();
        mixed_servers.insert("eager_srv".to_owned(), make_server("/ping", Some(false)));
        mixed_servers.insert("lazy_srv".to_owned(), make_server("/search", None));

        let mut bridge = McpBridge::new(McpConfig {
            defer_tools: true,
            servers: mixed_servers,
        });
        let (resp, _) = bridge
            .handle_request(RpcRequest::new(1, "initialize", json!({})))
            .await;
        let manifest: PluginManifest =
            serde_json::from_value(resp.expect("response").result.expect("manifest"))
                .expect("deserialize manifest");
        assert_eq!(manifest.tools.len(), 2);
        let eager_tool = manifest
            .tools
            .iter()
            .find(|t| t.name == "eager_srv__ping")
            .expect("eager tool");
        let lazy_tool = manifest
            .tools
            .iter()
            .find(|t| t.name == "lazy_srv__search")
            .expect("lazy tool");
        assert!(!eager_tool.deferred);
        assert!(lazy_tool.deferred);
        assert_eq!(manifest.prompt_sections.len(), 1);
        let section = &manifest.prompt_sections[0];
        assert_eq!(section.name, "mcp_tools");
        assert!(section.content.contains("### lazy_srv"));
        assert!(section.content.contains("lazy_srv__search"));
        assert!(!section.content.contains("### eager_srv"));
        assert!(!section.content.contains("eager_srv__ping"));
        bridge.shutdown().await;

        let mut eager_servers = BTreeMap::new();
        eager_servers.insert("alpha".to_owned(), make_server("/ping", None));
        let mut eager_bridge = McpBridge::new(McpConfig {
            defer_tools: false,
            servers: eager_servers,
        });
        let (resp, _) = eager_bridge
            .handle_request(RpcRequest::new(1, "initialize", json!({})))
            .await;
        let manifest: PluginManifest =
            serde_json::from_value(resp.expect("response").result.expect("manifest"))
                .expect("deserialize manifest");
        assert_eq!(manifest.tools.len(), 1);
        assert!(!manifest.tools[0].deferred);
        assert_eq!(manifest.prompt_sections, Vec::new());

        let (sections_resp, _) = eager_bridge
            .handle_request(RpcRequest::new(2, "prompt/sections", json!({})))
            .await;
        assert_eq!(
            sections_resp.expect("response").result.expect("result")["sections"],
            json!([])
        );
        eager_bridge.shutdown().await;
    }

    #[tokio::test]
    async fn initialize_failure_returns_internal_error_and_cleans_up_partial_clients() {
        let mock_good_script = indoc! {r#"
            while IFS= read -r line; do
              id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}\n' "$id"
                  ;;
                *'"method":"tools/list"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id"
                  ;;
              esac
            done
        "#};

        let mut servers = BTreeMap::new();
        servers.insert(
            "a_good".to_owned(),
            McpServerConfig::Stdio(StdioServerConfig {
                command: CommandSpec::List(vec!["sh".into(), "-c".into(), mock_good_script.into()]),
                args: Vec::new(),
                env: BTreeMap::new(),
                timeout_ms: Some(5_000),
                defer_tools: None,
            }),
        );
        servers.insert(
            "b_bad".to_owned(),
            McpServerConfig::Stdio(StdioServerConfig {
                command: CommandSpec::List(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                args: Vec::new(),
                env: BTreeMap::new(),
                timeout_ms: Some(5_000),
                defer_tools: None,
            }),
        );

        let mut bridge = McpBridge::new(McpConfig {
            servers,
            ..McpConfig::default()
        });
        let (resp, should_exit) = bridge
            .handle_request(RpcRequest::new(1, "initialize", json!({})))
            .await;
        assert!(!should_exit);
        let err = resp.expect("response").error.expect("error");
        assert_eq!(err.code, ox_jsonrpc::INTERNAL_ERROR);
        assert!(err.message.contains("b_bad"));
        assert!(!bridge.initialized);
        assert!(bridge.clients.is_empty());
    }

    #[tokio::test]
    async fn handle_request_covers_notifications_invalid_params_and_unknown_command_server() {
        let mut bridge = McpBridge::new(McpConfig::default());

        let (resp, should_exit) = bridge
            .handle_request(RpcRequest::notification(
                "notifications/cancelled",
                json!({}),
            ))
            .await;
        assert!(resp.is_none());
        assert!(!should_exit);

        let cases = [
            (
                1,
                "tool/call",
                json!({"wrong": true}),
                "invalid tool/call params",
            ),
            (
                2,
                "command/invoke",
                json!({"wrong": true}),
                "invalid command/invoke params",
            ),
            (
                3,
                "command/invoke",
                json!({"name": "missing:prompt", "arguments": {}}),
                "unknown MCP server",
            ),
        ];
        for (id, method, params, expected_msg) in cases {
            let (resp, should_exit) = bridge
                .handle_request(RpcRequest::new(id, method, params))
                .await;
            assert!(!should_exit);
            let err = resp.expect("response").error.expect("error");
            assert_eq!(err.code, ox_jsonrpc::INVALID_PARAMS);
            assert!(
                err.message.contains(expected_msg),
                "expected `{expected_msg}` in `{}`",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn serve_handles_initialize_unknown_method_and_shutdown() {
        let input = indoc! {r#"
            {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}
            {"jsonrpc":"2.0","id":2,"method":"unknown/method","params":{}}
            {"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}
        "#};
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output, McpConfig::default())
            .await
            .expect("serve succeeds");

        let lines: Vec<Value> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["name"], json!("ox-plugin-mcp"));
        assert_eq!(
            lines[1]["error"]["code"],
            json!(ox_jsonrpc::METHOD_NOT_FOUND)
        );
        assert_eq!(lines[2]["result"], json!({}));
    }

    #[tokio::test]
    async fn serve_exposes_mcp_prompts_via_command_list_and_command_invoke() {
        let mock_mcp_script = indoc! {r#"
            while IFS= read -r line; do
              id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
              case "$line" in
                *'"method":"initialize"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"prompts":{}}}}\n' "$id"
                  ;;
                *'"method":"tools/list"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id"
                  ;;
                *'"method":"prompts/list"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[{"name":"review","description":"Review PR","arguments":[{"name":"pr","description":"PR number","required":true}]}]}}\n' "$id"
                  ;;
                *'"method":"prompts/get"'*)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"description":"Review PR","messages":[{"role":"user","content":{"type":"text","text":"Please review PR #42"}}]}}\n' "$id"
                  ;;
              esac
            done
        "#};

        let mut servers = BTreeMap::new();
        servers.insert(
            "gh".to_owned(),
            McpServerConfig::Stdio(StdioServerConfig {
                command: CommandSpec::List(vec!["sh".into(), "-c".into(), mock_mcp_script.into()]),
                args: Vec::new(),
                env: BTreeMap::new(),
                timeout_ms: Some(5_000),
                defer_tools: None,
            }),
        );
        let config = McpConfig {
            servers,
            ..McpConfig::default()
        };

        let input = indoc! {r#"
            {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1}}
            {"jsonrpc":"2.0","id":2,"method":"command/list","params":{}}
            {"jsonrpc":"2.0","id":3,"method":"command/invoke","params":{"name":"gh:review","arguments":{}}}
            {"jsonrpc":"2.0","id":4,"method":"command/invoke","params":{"name":"gh:review","arguments":{"pr":"42"}}}
            {"jsonrpc":"2.0","id":5,"method":"command/invoke","params":{"name":"bad_name","arguments":{}}}
            {"jsonrpc":"2.0","id":6,"method":"shutdown","params":{}}
        "#};
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output, config)
            .await
            .expect("serve succeeds");

        let lines: Vec<Value> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 6);
        // initialize includes discovered prompt command
        assert_eq!(
            lines[0]["result"]["commands"][0]["name"],
            json!("gh:review")
        );
        // command/list returns refreshed commands
        assert_eq!(
            lines[1]["result"]["commands"][0]["name"],
            json!("gh:review")
        );
        // command/invoke missing required arg `pr` returns -32602 naming `pr`
        assert_eq!(lines[2]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
        assert!(
            lines[2]["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("pr")
        );
        // command/invoke with required arg succeeds
        assert_eq!(lines[3]["result"]["content"], json!("Please review PR #42"));
        // unqualified command name returns -32602
        assert_eq!(lines[4]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
        // shutdown succeeds
        assert_eq!(lines[5]["result"], json!({}));
    }

    #[tokio::test]
    async fn serve_reports_parse_error_and_invalid_tool_name() {
        let input = indoc! {r#"
            not valid json
            {"jsonrpc":"2.0","id":1,"method":"tool/call","params":{"name":"unqualified","arguments":{}}}
            {"jsonrpc":"2.0","id":2,"method":"tool/call","params":{"name":"missing__tool","arguments":{}}}
            {"jsonrpc":"1.0","id":7,"method":"tools/list"}
        "#};
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output, McpConfig::default())
            .await
            .expect("serve succeeds");

        let lines: Vec<Value> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["error"]["code"], json!(ox_jsonrpc::PARSE_ERROR));
        assert_eq!(lines[1]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
        assert_eq!(lines[2]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
        assert_eq!(lines[3]["id"], json!(7));
        assert_eq!(
            lines[3]["error"]["code"],
            json!(ox_jsonrpc::INVALID_REQUEST)
        );
    }

    #[cfg(unix)]
    async fn start_test_socket_server(
        sock_path: PathBuf,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (stdio_client, stdio_server) = tokio::io::duplex(4096);
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_task = tokio::spawn(async move {
            serve_with_socket_ready(
                stdio_server,
                tokio::io::sink(),
                McpConfig::default(),
                Some(sock_path),
                Some(ready_tx),
            )
            .await
        });

        ready_rx.await.expect("socket listener bound");
        (stdio_client, server_task)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_with_socket_refuses_to_overwrite_non_socket_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let regular_file = dir.path().join("not-a-socket");
        std::fs::write(&regular_file, b"keep").expect("write regular file");

        let (stdio_server, _stdio_client) = tokio::io::duplex(64);
        let err = serve_with_socket(
            stdio_server,
            tokio::io::sink(),
            McpConfig::default(),
            Some(regular_file.clone()),
        )
        .await
        .expect_err("non-socket path should be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(regular_file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_with_socket_sets_0600_permissions_and_removes_socket_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("mcp.sock");
        let (mut stdio_client, server_task) = start_test_socket_server(sock_path.clone()).await;

        let mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        stdio_client
            .write_all(
                indoc! {r#"
                    {"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}
                "#}
                .as_bytes(),
            )
            .await
            .expect("write stdio shutdown");
        drop(stdio_client);

        server_task
            .await
            .expect("server task")
            .expect("serve_with_socket succeeds");
        assert!(!sock_path.exists(), "socket file should be removed on exit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_with_socket_rejects_shutdown_on_socket_and_stays_alive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("mcp.sock");
        let (mut stdio_client, server_task) = start_test_socket_server(sock_path.clone()).await;

        let stream = UnixStream::connect(&sock_path)
            .await
            .expect("connect to Unix socket");
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        write_half
            .write_all(
                indoc! {r#"
                    {"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}
                "#}
                .as_bytes(),
            )
            .await
            .expect("write socket shutdown");
        write_half.flush().await.expect("flush");

        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read error");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse error response");
        assert_eq!(resp["error"]["code"], json!(ox_jsonrpc::INVALID_REQUEST));

        write_half
            .write_all(
                indoc! {r#"
                    {"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
                "#}
                .as_bytes(),
            )
            .await
            .expect("write tools/list");
        write_half.flush().await.expect("flush");

        line.clear();
        reader.read_line(&mut line).await.expect("read tools/list");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse tools/list");
        assert_eq!(resp["result"]["tools"], json!([]));

        stdio_client
            .write_all(
                indoc! {r#"
                    {"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}
                "#}
                .as_bytes(),
            )
            .await
            .expect("write stdio shutdown");
        drop(stdio_client);

        server_task
            .await
            .expect("server task")
            .expect("serve_with_socket succeeds");
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn serve_with_socket_rejects_listen_path_on_non_unix() {
        let (stdio_server, _stdio_client) = tokio::io::duplex(64);
        let (stdio_out_server, _stdio_out_client) = tokio::io::duplex(64);
        let err = serve_with_socket(
            stdio_server,
            stdio_out_server,
            McpConfig::default(),
            Some(PathBuf::from("mcp.sock")),
        )
        .await
        .expect_err("Unix sockets should be rejected on non-Unix platforms");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn initialize_merges_inline_params_config_servers() {
        let server = MockServer::start().await;
        MockMcpServerBuilder::new()
            .path("/file")
            .tool("from_file", "File tool")
            .mount(&server)
            .await;
        MockMcpServerBuilder::new()
            .path("/inline")
            .tool("from_inline", "Inline tool")
            .mount(&server)
            .await;

        let mut base_servers = BTreeMap::new();
        base_servers.insert(
            "file_srv".to_owned(),
            McpServerConfig::Http(HttpServerConfig {
                url: format!("{}/file", server.uri()),
                headers: BTreeMap::new(),
                timeout_ms: Some(5_000),
                defer_tools: None,
            }),
        );

        let mut bridge = McpBridge::new(McpConfig {
            defer_tools: false,
            servers: base_servers,
        });

        let (non_obj_resp, _) = bridge
            .handle_request(RpcRequest::new(1, "initialize", json!({ "config": "bad" })))
            .await;
        let non_obj_err = non_obj_resp
            .expect("response")
            .error
            .expect("non-object config");
        assert_eq!(non_obj_err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(non_obj_err.message.contains("expected object"));

        let (bad_resp, _) = bridge
            .handle_request(RpcRequest::new(
                2,
                "initialize",
                json!({
                    "config": {
                        "servers": {
                            "bad_srv": { "url": "ftp://invalid.example.com" }
                        }
                    }
                }),
            ))
            .await;
        let bad_err = bad_resp.expect("response").error.expect("invalid config");
        assert_eq!(bad_err.code, ox_jsonrpc::INVALID_PARAMS);

        let (resp, _) = bridge
            .handle_request(RpcRequest::new(
                3,
                "initialize",
                json!({
                    "protocol_version": 1,
                    "config": {
                        "servers": {
                            "inline_srv": {
                                "url": format!("{}/inline", server.uri()),
                                "timeout_ms": 5000
                            }
                        }
                    }
                }),
            ))
            .await;
        let manifest: PluginManifest =
            serde_json::from_value(resp.expect("response").result.expect("manifest"))
                .expect("deserialize manifest");
        let tool_names: Vec<&str> = manifest
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(
            tool_names,
            vec!["file_srv__from_file", "inline_srv__from_inline"]
        );
        assert!(manifest.tools.iter().all(|tool| !tool.deferred));
        bridge.shutdown().await;
    }
}
