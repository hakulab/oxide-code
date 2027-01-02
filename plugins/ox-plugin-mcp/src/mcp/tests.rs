mod display;
mod http;
mod pagination;
mod reconnect;
mod stdio;

use std::collections::BTreeMap;

use serde_json::{Value, json};
use wiremock::ResponseTemplate;

use crate::config::{CommandSpec, HttpServerConfig, StdioServerConfig};

fn init_ok_response(id: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "mock", "version": "1.0.0" }
        }
    }))
}

fn test_http_config(url: impl Into<String>) -> HttpServerConfig {
    HttpServerConfig {
        url: url.into(),
        headers: BTreeMap::new(),
        header_files: BTreeMap::new(),
        bearer_token_file: None,
        auth_command: None,
        auth_command_ttl_secs: None,
        oauth: None,
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    }
}

fn test_stdio_config(command: CommandSpec) -> StdioServerConfig {
    StdioServerConfig {
        command,
        args: Vec::new(),
        env: BTreeMap::new(),
        env_files: BTreeMap::new(),
        env_commands: BTreeMap::new(),
        clear_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: None,
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    }
}
