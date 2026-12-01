//! Plugin JSON-RPC 2.0 server loop bridging `oxide-code` to MCP servers.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::config::McpConfig;
use crate::mcp::McpClient;
use crate::protocol::{
    PluginManifest, RPC_INTERNAL_ERROR, RPC_INVALID_PARAMS, RPC_PARSE_ERROR, RpcError, RpcRequest,
    RpcResponse, ToolCallParams, split_tool_name,
};

/// Stateful bridge holding connected MCP servers for a plugin session.
pub struct McpBridge {
    config: McpConfig,
    clients: BTreeMap<String, McpClient>,
}

impl McpBridge {
    /// Creates a new bridge for the given MCP configuration.
    pub fn new(config: McpConfig) -> Self {
        Self {
            config,
            clients: BTreeMap::new(),
        }
    }

    /// Handles a single incoming JSON-RPC request and returns `(response, should_exit)`.
    pub async fn handle_request(&mut self, req: RpcRequest) -> (Option<RpcResponse>, bool) {
        let Some(id) = req.id else {
            return (None, false);
        };

        match req.method.as_str() {
            "initialize" => match self.initialize().await {
                Ok(manifest) => match serde_json::to_value(manifest) {
                    Ok(val) => (Some(RpcResponse::ok(id, val)), false),
                    Err(err) => (
                        Some(RpcResponse::err(
                            id,
                            RpcError::new(RPC_INTERNAL_ERROR, err.to_string()),
                        )),
                        false,
                    ),
                },
                Err(err) => (
                    Some(RpcResponse::err(id, RpcError::new(RPC_INTERNAL_ERROR, err))),
                    false,
                ),
            },

            "tool/call" => {
                let params: ToolCallParams = match serde_json::from_value(req.params) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        return (
                            Some(RpcResponse::err(
                                id,
                                RpcError::new(
                                    RPC_INVALID_PARAMS,
                                    format!("invalid tool/call params: {err}"),
                                ),
                            )),
                            false,
                        );
                    }
                };
                match self.call_tool(params).await {
                    Ok(result) => match serde_json::to_value(result) {
                        Ok(val) => (Some(RpcResponse::ok(id, val)), false),
                        Err(err) => (
                            Some(RpcResponse::err(
                                id,
                                RpcError::new(RPC_INTERNAL_ERROR, err.to_string()),
                            )),
                            false,
                        ),
                    },
                    Err(err) => (Some(RpcResponse::err(id, err)), false),
                }
            }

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

    async fn initialize(&mut self) -> Result<PluginManifest, String> {
        self.shutdown().await;
        let mut tools = Vec::new();

        for (name, server_config) in &self.config.servers {
            let client = McpClient::connect(server_config)
                .await
                .map_err(|err| format!("failed to connect to MCP server `{name}`: {err}"))?;
            let server_tools = client
                .list_tools(name)
                .await
                .map_err(|err| format!("failed to list tools from MCP server `{name}`: {err}"))?;
            tools.extend(server_tools);
            self.clients.insert(name.clone(), client);
        }

        Ok(PluginManifest {
            name: env!("CARGO_PKG_NAME").to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            tools,
            commands: Vec::new(),
        })
    }

    async fn call_tool(
        &self,
        params: ToolCallParams,
    ) -> Result<crate::protocol::ToolCallResult, RpcError> {
        let Some((server_name, tool_name)) = split_tool_name(&params.name) else {
            return Err(RpcError::new(
                RPC_INVALID_PARAMS,
                format!(
                    "tool name `{}` must be qualified as `<server>__<tool>`",
                    params.name
                ),
            ));
        };

        let Some(client) = self.clients.get(server_name) else {
            return Err(RpcError::new(
                RPC_INVALID_PARAMS,
                format!("unknown MCP server `{server_name}`"),
            ));
        };

        client
            .call_tool(tool_name, params.arguments)
            .await
            .map_err(|err| RpcError::new(RPC_INTERNAL_ERROR, err.to_string()))
    }

    /// Shuts down all connected MCP servers cleanly.
    pub async fn shutdown(&mut self) {
        let clients = std::mem::take(&mut self.clients);
        for (_, client) in clients {
            client.shutdown().await;
        }
    }
}

/// Runs the NDJSON JSON-RPC 2.0 plugin loop until `shutdown` or EOF.
pub async fn serve<R, W>(reader: R, mut writer: W, config: McpConfig) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut bridge = McpBridge::new(config);
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let (response, should_exit) = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(req) => bridge.handle_request(req).await,
            Err(err) => (
                Some(RpcResponse::err(
                    Value::Null,
                    RpcError::new(RPC_PARSE_ERROR, format!("invalid JSON-RPC request: {err}")),
                )),
                false,
            ),
        };

        if let Some(resp) = response {
            let mut encoded = serde_json::to_string(&resp)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            encoded.push('\n');
            writer.write_all(encoded.as_bytes()).await?;
            writer.flush().await?;
        }

        if should_exit {
            return Ok(());
        }
    }

    bridge.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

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
        assert_eq!(lines[1]["error"]["code"], json!(-32601));
        assert_eq!(lines[2]["result"], json!({}));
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
        assert_eq!(lines[0]["error"]["code"], json!(RPC_PARSE_ERROR));
        assert_eq!(lines[1]["error"]["code"], json!(RPC_INVALID_PARAMS));
        assert_eq!(lines[2]["error"]["code"], json!(RPC_INVALID_PARAMS));
    }
}
