//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;

use indoc::indoc;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, oneshot};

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
            "initialize" => (Some(self.handle_initialize(id).await), false),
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

    async fn handle_initialize(&mut self, id: Value) -> RpcResponse {
        match self.initialize().await {
            Ok(manifest) => json_response(id, manifest),
            Err(err) => RpcResponse::err(id, RpcError::internal_error(err)),
        }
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
/// connect between `bind` and `chmod`.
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
    mut writer: W,
    bridge: Arc<Mutex<McpBridge>>,
    allow_shutdown: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);

    while let Some(line) = ox_jsonrpc::read_line(&mut reader).await? {
        let (response, should_exit) = match ox_jsonrpc::parse_request(&line) {
            Ok(req) if !allow_shutdown && req.method == "shutdown" => (
                req.id.map(|id| {
                    RpcResponse::err(
                        id,
                        RpcError::invalid_request("shutdown is not permitted over Unix socket"),
                    )
                }),
                false,
            ),

            Ok(req) => bridge.lock().await.handle_request(req).await,

            Err(err_resp) => (Some(err_resp), false),
        };

        if let Some(resp) = response {
            ox_jsonrpc::write_message(&mut writer, &resp).await?;
        }

        if should_exit && allow_shutdown {
            return Ok(());
        }
    }

    Ok(())
}

struct UnixSocketServer {
    _guard: SocketGuard,
    accept_task: tokio::task::JoinHandle<()>,
    tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
}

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
struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{CommandSpec, HttpServerConfig, McpServerConfig, StdioServerConfig};
    use crate::mcp::MCP_PROTOCOL_VERSION;

    async fn mount_mock_mcp_tool(server: &MockServer, endpoint: &str, tool: &'static str) {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(move |req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).expect("json body");
                let rpc_method = body["method"].as_str().unwrap_or("");
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                match rpc_method {
                    "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock", "version": "1.0.0" }
                        }
                    })),

                    "notifications/initialized" => ResponseTemplate::new(202),

                    "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": tool,
                                "description": format!("Tool {tool}"),
                                "inputSchema": { "type": "object" }
                            }]
                        }
                    })),

                    _ => ResponseTemplate::new(400),
                }
            })
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn initialize_respects_defer_tools_and_omits_prompt_section_when_all_eager() {
        let server = MockServer::start().await;
        mount_mock_mcp_tool(&server, "/ping", "ping").await;
        mount_mock_mcp_tool(&server, "/search", "search").await;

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
        assert!(
            manifest.prompt_sections[0]
                .content
                .contains("lazy_srv__search")
        );
        assert!(
            !manifest.prompt_sections[0]
                .content
                .contains("eager_srv__ping")
        );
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

    #[test]
    fn build_mcp_tools_prompt_section_filters_out_eager_tools() {
        let eager_only = vec![ToolDefinition {
            name: "eager__ping".to_owned(),
            description: "Eager tool".to_owned(),
            input_schema: json!({"type": "object"}),
            deferred: false,
        }];
        assert!(build_mcp_tools_prompt_section(&eager_only).is_none());

        let mixed = vec![
            ToolDefinition {
                name: "eager__ping".to_owned(),
                description: "Eager tool".to_owned(),
                input_schema: json!({"type": "object"}),
                deferred: false,
            },
            ToolDefinition {
                name: "lazy__search".to_owned(),
                description: "Deferred tool".to_owned(),
                input_schema: json!({"type": "object"}),
                deferred: true,
            },
        ];
        let section = build_mcp_tools_prompt_section(&mixed).expect("deferred section");
        assert_eq!(section.name, "mcp_tools");
        assert!(section.content.contains("### lazy"));
        assert!(section.content.contains("lazy__search"));
        assert!(!section.content.contains("eager__ping"));
        assert!(!section.content.contains("### eager"));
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
        assert_eq!(lines[0]["error"]["code"], json!(ox_jsonrpc::PARSE_ERROR));
        assert_eq!(lines[1]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
        assert_eq!(lines[2]["error"]["code"], json!(ox_jsonrpc::INVALID_PARAMS));
    }

    #[tokio::test]
    async fn serve_connection_rejects_invalid_jsonrpc_version() {
        let bridge = Arc::new(Mutex::new(McpBridge::new(McpConfig::default())));
        let input = concat!(r#"{"jsonrpc":"1.0","id":7,"method":"tools/list"}"#, "\n").as_bytes();
        let mut output = Vec::new();
        super::serve_connection(input, &mut output, bridge, true)
            .await
            .expect("serve_connection should complete");

        let resp: RpcResponse =
            serde_json::from_slice(&output).expect("response should be valid JSON");
        assert_eq!(resp.id, json!(7));
        let err = resp.error.expect("expected JSON-RPC error");
        assert_eq!(err.code, ox_jsonrpc::INVALID_REQUEST);
    }

    #[tokio::test]
    async fn serve_with_socket_handles_tools_list_and_cleans_up_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("mcp.sock");

        let (mut stdio_client, stdio_server) = tokio::io::duplex(4096);
        let (stdio_out_server, _stdio_out_client) = tokio::io::duplex(4096);

        let sock_for_server = sock_path.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_task = tokio::spawn(async move {
            serve_with_socket_ready(
                stdio_server,
                stdio_out_server,
                McpConfig::default(),
                Some(sock_for_server),
                Some(ready_tx),
            )
            .await
        });

        ready_rx.await.expect("socket listener bound");
        let mut stream = UnixStream::connect(&sock_path)
            .await
            .expect("connect to Unix socket");

        stream
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write tools/list");
        stream.flush().await.expect("flush");

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read response");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse response");
        assert_eq!(resp["result"]["tools"], json!([]));

        // Trigger clean shutdown over stdio and verify socket file removal.
        stdio_client
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write shutdown");
        drop(stdio_client);

        server_task
            .await
            .expect("server task")
            .expect("serve_with_socket succeeds");
        assert!(!sock_path.exists(), "socket file should be removed on exit");
    }

    #[tokio::test]
    async fn serve_with_socket_rejects_socket_shutdown_and_sets_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("mcp.sock");

        // Refuses to unlink an existing non-socket file.
        let regular_file = dir.path().join("not-a-socket");
        std::fs::write(&regular_file, b"keep").expect("write regular file");
        let (stdio_server, _stdio_client) = tokio::io::duplex(64);
        let (stdio_out_server, _stdio_out_client) = tokio::io::duplex(64);
        let err = serve_with_socket(
            stdio_server,
            stdio_out_server,
            McpConfig::default(),
            Some(regular_file.clone()),
        )
        .await
        .expect_err("non-socket path should be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(regular_file.exists());

        let (mut stdio_client, stdio_server) = tokio::io::duplex(4096);
        let (stdio_out_server, _stdio_out_client) = tokio::io::duplex(4096);

        let (ready_tx, ready_rx) = oneshot::channel();
        let sock_for_server = sock_path.clone();
        let server_task = tokio::spawn(async move {
            serve_with_socket_ready(
                stdio_server,
                stdio_out_server,
                McpConfig::default(),
                Some(sock_for_server),
                Some(ready_tx),
            )
            .await
        });

        ready_rx.await.expect("socket listener bound");
        let stream = UnixStream::connect(&sock_path)
            .await
            .expect("connect to Unix socket");

        let mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // Socket shutdown must be rejected with an error.
        write_half
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write socket shutdown");
        write_half.flush().await.expect("flush");

        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read error");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse error response");
        assert_eq!(resp["error"]["code"], json!(ox_jsonrpc::INVALID_REQUEST));

        // Bridge must still be alive and serving requests on the socket.
        write_half
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write tools/list");
        write_half.flush().await.expect("flush");

        line.clear();
        reader.read_line(&mut line).await.expect("read tools/list");
        let resp: Value = serde_json::from_str(line.trim()).expect("parse tools/list");
        assert_eq!(resp["result"]["tools"], json!([]));

        // Clean shutdown over stdio.
        stdio_client
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}"#,
                    "\n"
                )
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
}
