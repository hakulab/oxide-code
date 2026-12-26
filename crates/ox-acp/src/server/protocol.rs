//! Wire DTOs and validation helpers for ACP JSON-RPC requests and responses.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use ox_jsonrpc::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::AcpMcpServer;
use crate::prompt::PromptInput;
use crate::session_worker::ClientSessionCapabilities;

/// Negotiated client filesystem capabilities parsed from `initialize`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientFsCapabilities {
    pub(crate) read_text_file: bool,
    pub(crate) write_text_file: bool,
}

/// Negotiated client elicitation capabilities parsed from `initialize`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientElicitationCapabilities {
    pub(crate) form: bool,
    pub(crate) url: bool,
}

/// Negotiated client capabilities parsed from `initialize`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcpClientCapabilities {
    pub(crate) fs: ClientFsCapabilities,
    pub(crate) terminal: bool,
    pub(crate) elicitation: ClientElicitationCapabilities,
    pub(crate) session: ClientSessionCapabilities,
}

impl AcpClientCapabilities {
    pub(crate) fn from_raw(raw: &RawClientCapabilities) -> Self {
        let fs = raw
            .fs
            .as_ref()
            .map_or_else(ClientFsCapabilities::default, |fs| ClientFsCapabilities {
                read_text_file: fs.read_text_file.unwrap_or(false),
                write_text_file: fs.write_text_file.unwrap_or(false),
            });
        let terminal = raw.terminal.unwrap_or(false);
        let (form, url) = parse_elicitation_capabilities(raw.elicitation.as_ref());
        let session = raw
            .session
            .as_ref()
            .map_or_else(ClientSessionCapabilities::default, |s| {
                ClientSessionCapabilities {
                    compaction: s.compaction.unwrap_or(false),
                    notices: s.notices.unwrap_or(false),
                    team: s.team.unwrap_or(false),
                }
            });
        Self {
            fs,
            terminal,
            elicitation: ClientElicitationCapabilities { form, url },
            session,
        }
    }

    pub(crate) const fn effective_for_proxying(self, proxy_enabled: bool) -> Self {
        if proxy_enabled {
            self
        } else {
            Self {
                fs: ClientFsCapabilities {
                    read_text_file: false,
                    write_text_file: false,
                },
                terminal: false,
                ..self
            }
        }
    }
}

fn parse_elicitation_capabilities(raw: Option<&Value>) -> (bool, bool) {
    match raw {
        Some(Value::Bool(true)) => (true, false),
        Some(Value::Object(map)) => {
            if map.is_empty() {
                (true, false)
            } else {
                let form = map
                    .get("form")
                    .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
                let url = map
                    .get("url")
                    .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
                (form, url)
            }
        }
        _ => (false, false),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeParams {
    pub(crate) client_capabilities: Option<RawClientCapabilities>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawClientCapabilities {
    pub(crate) fs: Option<RawClientFsCapabilities>,
    pub(crate) terminal: Option<bool>,
    pub(crate) elicitation: Option<Value>,
    pub(crate) session: Option<RawClientSessionCapabilities>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawClientFsCapabilities {
    pub(crate) read_text_file: Option<bool>,
    pub(crate) write_text_file: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawClientSessionCapabilities {
    pub(crate) compaction: Option<bool>,
    pub(crate) notices: Option<bool>,
    pub(crate) team: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionNewParams {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) mcp_servers: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListParams {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionInfo {
    pub(crate) session_id: String,
    pub(crate) cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListResult {
    pub(crate) sessions: Vec<SessionInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionLoadParams {
    pub(crate) session_id: String,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) mcp_servers: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionForkParams {
    pub(crate) session_id: String,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) mcp_servers: Option<Value>,
    #[serde(default)]
    pub(crate) read_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionRewindParams {
    pub(crate) session_id: String,
    pub(crate) turn_index: usize,
    pub(crate) restore_files: Option<bool>,
    #[serde(default)]
    pub(crate) files_only: bool,
    #[serde(default)]
    pub(crate) force_overwrite: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCompactParams {
    pub(crate) session_id: String,
    pub(crate) focus: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionBtwParams {
    pub(crate) session_id: String,
    pub(crate) prompt: String,
    pub(crate) btw_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionDetachTaskParams {
    pub(crate) session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionContextMetadataParams {
    pub(crate) session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSetModeParams {
    pub(crate) session_id: String,
    pub(crate) mode_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSetConfigOptionParams {
    pub(crate) session_id: String,
    pub(crate) config_id: String,
    pub(crate) value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionPromptParams {
    pub(crate) session_id: String,
    pub(crate) prompt: PromptInput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSteeringParams {
    pub(crate) session_id: String,
    pub(crate) prompt: PromptInput,
    pub(crate) mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCancelParams {
    pub(crate) session_id: String,
}

/// Parses and validates an optional ACP `mcpServers` parameter array.
pub(crate) fn parse_mcp_servers(raw: Option<Value>) -> Result<Vec<AcpMcpServer>, RpcError> {
    let Some(value) = raw else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(entries) = value.as_array() else {
        return Err(RpcError::invalid_params("mcpServers must be an array"));
    };

    let mut seen_names = HashSet::with_capacity(entries.len());
    let mut parsed = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let server = parse_single_mcp_server(entry, idx)?;
        if !seen_names.insert(server.name().to_owned()) {
            let dup = server.name();
            return Err(RpcError::invalid_params(format!(
                "duplicate MCP server name `{dup}` in mcpServers"
            )));
        }
        parsed.push(server);
    }
    Ok(parsed)
}

fn parse_single_mcp_server(entry: &Value, idx: usize) -> Result<AcpMcpServer, RpcError> {
    let Some(obj) = entry.as_object() else {
        return Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] must be an object"
        )));
    };

    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}].name must be a string"
        )));
    };
    validate_mcp_server_name(name, idx)?;

    let transport = obj.get("type").and_then(Value::as_str);
    match transport {
        Some("stdio") | None => parse_stdio_mcp_server(name, obj, idx),
        Some("http") => parse_http_mcp_server(name, obj, idx),
        Some("sse") => Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] (`{name}`): unsupported transport `sse`; only `stdio` and `http` are supported"
        ))),
        Some(other) => Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] (`{name}`): unknown MCP server transport `{other}`"
        ))),
    }
}

fn validate_mcp_server_name(name: &str, idx: usize) -> Result<(), RpcError> {
    if name.is_empty()
        || name.trim() != name
        || name.ends_with('_')
        || name.contains("__")
        || name.contains(':')
    {
        return Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}].name `{name}` must be non-empty, trimmed, must not end with `_`, and must not contain `__` or `:`"
        )));
    }
    Ok(())
}

fn parse_stdio_mcp_server(
    name: &str,
    obj: &serde_json::Map<String, Value>,
    idx: usize,
) -> Result<AcpMcpServer, RpcError> {
    let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .filter(|cmd| !cmd.trim().is_empty())
    else {
        return Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] (`{name}`): stdio server requires a non-empty `command` string"
        )));
    };

    let args = match obj.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(arg) = item.as_str() else {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{name}`): `args` entries must be strings"
                    )));
                };
                out.push(arg.to_owned());
            }
            out
        }
        Some(_) => {
            return Err(RpcError::invalid_params(format!(
                "mcpServers[{idx}] (`{name}`): `args` must be an array of strings"
            )));
        }
    };

    let env = parse_name_value_pairs(obj.get("env"), "env", name, idx)?;
    Ok(AcpMcpServer::Stdio {
        name: name.to_owned(),
        command: command.to_owned(),
        args,
        env,
    })
}

fn parse_http_mcp_server(
    name: &str,
    obj: &serde_json::Map<String, Value>,
    idx: usize,
) -> Result<AcpMcpServer, RpcError> {
    let Some(url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
    else {
        return Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] (`{name}`): http server requires a valid `http://` or `https://` `url`"
        )));
    };

    let headers = parse_name_value_pairs(obj.get("headers"), "headers", name, idx)?;
    Ok(AcpMcpServer::Http {
        name: name.to_owned(),
        url: url.to_owned(),
        headers,
    })
}

fn parse_name_value_pairs(
    raw: Option<&Value>,
    field: &str,
    server_name: &str,
    idx: usize,
) -> Result<BTreeMap<String, String>, RpcError> {
    let mut map = BTreeMap::new();
    match raw {
        None | Some(Value::Null) => Ok(map),
        Some(Value::Array(items)) => {
            for item in items {
                let Some(pair) = item.as_object() else {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{server_name}`): `{field}` entries must be objects"
                    )));
                };
                let Some(key) = pair
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|k| !k.trim().is_empty())
                else {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{server_name}`): `{field}` entries require a non-empty string `name`"
                    )));
                };
                let Some(val) = pair.get("value").and_then(Value::as_str) else {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{server_name}`): `{field}` entries require a string `value`"
                    )));
                };
                map.insert(key.to_owned(), val.to_owned());
            }
            Ok(map)
        }
        Some(Value::Object(obj)) => {
            for (key, val) in obj {
                if key.trim().is_empty() {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{server_name}`): `{field}` keys must be non-empty"
                    )));
                }
                let Some(val_str) = val.as_str() else {
                    return Err(RpcError::invalid_params(format!(
                        "mcpServers[{idx}] (`{server_name}`): `{field}` values must be strings"
                    )));
                };
                map.insert(key.clone(), val_str.to_owned());
            }
            Ok(map)
        }
        Some(_) => Err(RpcError::invalid_params(format!(
            "mcpServers[{idx}] (`{server_name}`): `{field}` must be an array of {{name, value}} objects"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_elicitation_capabilities;

    #[test]
    fn parse_elicitation_capabilities_accepts_permissive_shapes() {
        let cases = [
            (None, (false, false)),
            (Some(json!(false)), (false, false)),
            (Some(json!(true)), (true, false)),
            (Some(json!({})), (true, false)),
            (Some(json!({ "form": {} })), (true, false)),
            (Some(json!({ "url": {} })), (false, true)),
            (Some(json!({ "form": {}, "url": {} })), (true, true)),
            (Some(json!({ "form": false, "url": null })), (false, false)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_elicitation_capabilities(input.as_ref()),
                expected,
                "input: {input:?}"
            );
        }
    }
}
