//! Conformance test harness for out-of-process `ox` plugins (`ox plugin test`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use clap::Args;
use ox_core::catalog::InputModality;
use ox_core::config::Config;
use ox_core::hooks::{HookEvent, HookInput, PermissionDecision, PromptWaitKind};
use ox_core::message::Message;
use ox_core::plugin::{
    AttachmentConvertParams, CANCEL_REQUEST_METHOD, CompactionRpcParams, HostAskPermissionResult,
    HostCallback, HostCompleteResult, HostInvokeToolResult, HostListPeersResult, HostRequest,
    HostSendMessageResult, PluginClient, PluginConfig, PluginError, PromptSectionsParams,
    RPC_INVALID_PARAMS, RPC_METHOD_NOT_FOUND, RpcError, ToolCallOptions, resolve_plugin_binary,
};
use serde_json::{Value, json};

use crate::runtime::resolve_default_config_path;
use crate::workspace::resolve_official_plugin_binary;

const DEFAULT_CONFORMANCE_TIMEOUT_MS: u64 = 5_000;
const UNKNOWN_METHOD_PROBE: &str = "__ox_conformance/unknown_method";
const LIVENESS_PROBE: &str = "__ox_conformance/liveness";
const POST_CANCEL_PROBE: &str = "__ox_conformance/post_cancel_ping";

/// Flags for `ox plugin test`.
#[derive(Debug, Args)]
pub(crate) struct PluginTestArgs {
    /// Plugin name (from `[[plugins]]` or official plugin name) or executable path.
    pub(crate) target: String,
    /// Optional arguments passed directly to the plugin executable (after `--`).
    #[arg(last = true)]
    pub(crate) args: Vec<String>,
    /// Path to a TOML configuration file used to resolve named `[[plugins]]` entries.
    #[arg(short, long, env = "OX_CONFIG")]
    pub(crate) config: Option<PathBuf>,
    /// Per-request RPC timeout in milliseconds.
    #[arg(long, default_value_t = DEFAULT_CONFORMANCE_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
    /// Optional JSON value forwarded as `initialize.params.config`.
    #[arg(long, value_name = "JSON")]
    pub(crate) plugin_config: Option<String>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Outcome status of a single conformance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckStatus {
    Pass,
    Skip,
    Fail,
}

impl CheckStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Skip => "skip",
            Self::Fail => "fail",
        }
    }
}

/// Result of a single conformance check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckResult {
    pub(crate) name: String,
    pub(crate) status: CheckStatus,
    pub(crate) duration_ms: u64,
    pub(crate) detail: String,
}

/// Aggregated conformance report emitted by `ox plugin test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConformanceReport {
    pub(crate) target: String,
    pub(crate) plugin_name: Option<String>,
    pub(crate) plugin_version: Option<String>,
    pub(crate) protocol_version: Option<u32>,
    pub(crate) passed: usize,
    pub(crate) skipped: usize,
    pub(crate) failed: usize,
    pub(crate) checks: Vec<CheckResult>,
}

impl ConformanceReport {
    fn new(target: String) -> Self {
        Self {
            target,
            plugin_name: None,
            plugin_version: None,
            protocol_version: None,
            passed: 0,
            skipped: 0,
            failed: 0,
            checks: Vec::new(),
        }
    }

    fn push(&mut self, check: CheckResult) {
        match check.status {
            CheckStatus::Pass => self.passed += 1,
            CheckStatus::Skip => self.skipped += 1,
            CheckStatus::Fail => self.failed += 1,
        }
        self.checks.push(check);
    }

    fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "status": c.status.as_str(),
                    "duration_ms": c.duration_ms,
                    "detail": c.detail,
                })
            })
            .collect();
        json!({
            "target": self.target,
            "plugin_name": self.plugin_name,
            "plugin_version": self.plugin_version,
            "protocol_version": self.protocol_version,
            "passed": self.passed,
            "skipped": self.skipped,
            "failed": self.failed,
            "checks": checks,
        })
    }
}

/// Deterministic host callback stub for offline plugin conformance testing.
#[derive(Debug, Default, Clone, Copy)]
struct ConformanceHostCallback;

#[async_trait]
impl HostCallback for ConformanceHostCallback {
    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let Some(req) = HostRequest::parse(method, params)? else {
            return Err(RpcError::method_not_found(method));
        };
        let reply = match req {
            HostRequest::Log(_) | HostRequest::EmitHint(_) => json!({}),

            HostRequest::AskPermission(_) => serde_json::to_value(HostAskPermissionResult {
                decision: PermissionDecision::Allow,
                reason: Some("conformance harness stub".into()),
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::InvokeTool(call) => serde_json::to_value(HostInvokeToolResult {
                content: format!("conformance stub tool output for `{}`", call.name),
                is_error: false,
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::Complete(_) => serde_json::to_value(HostCompleteResult {
                content: "conformance harness stub completion".into(),
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::SendMessage(msg) => serde_json::to_value(HostSendMessageResult {
                delivered_to: vec![msg.to],
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::ListPeers(_) => serde_json::to_value(HostListPeersResult {
                peers: vec!["conformance-host".into()],
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,
        };
        Ok(reply)
    }
}

/// Resolves the target plugin, runs all 10 conformance checks, writes the report, and returns an
/// error when any check fails.
pub(crate) async fn run_plugin_test(args: PluginTestArgs, mut stdout: impl Write) -> Result<()> {
    let plugin_cfg = resolve_target_plugin(&args)?;
    let timeout = Duration::from_millis(args.timeout_ms);
    let report = run_conformance_suite(&args.target, &plugin_cfg, timeout).await;

    write_report(&report, args.json, &mut stdout)?;

    if report.failed > 0 {
        bail!(
            "plugin conformance failed: {} check(s) failed",
            report.failed
        );
    }
    Ok(())
}

fn resolve_target_plugin(args: &PluginTestArgs) -> Result<PluginConfig> {
    let plugin_config_override = match &args.plugin_config {
        Some(raw) => Some(
            serde_json::from_str::<Value>(raw)
                .with_context(|| "invalid JSON supplied to `--plugin-config`")?,
        ),
        None => None,
    };

    let is_direct =
        !args.args.is_empty() || args.target.contains('/') || Path::new(&args.target).is_absolute();
    if is_direct {
        let mut command = Vec::with_capacity(1 + args.args.len());
        command.push(args.target.clone());
        command.extend(args.args.iter().cloned());
        let name = Path::new(&args.target)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&args.target)
            .to_owned();
        return Ok(PluginConfig {
            name,
            command,
            enabled: Some(true),
            timeout_ms: Some(args.timeout_ms),
            env: BTreeMap::new(),
            config: plugin_config_override.unwrap_or(Value::Null),
        });
    }

    let mut resolved = resolve_from_config(&args.target, args.config.as_deref())?;
    if let Some(ref mut cfg) = resolved {
        if cfg.command.is_empty() {
            let binary = resolve_official_plugin_binary(&args.target)
                .or_else(|| resolve_plugin_binary(&args.target))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "plugin `{}` has no command in config and no matching binary was found",
                        args.target
                    )
                })?;
            cfg.command = vec![binary.to_string_lossy().into_owned()];
        }
        cfg.timeout_ms = Some(args.timeout_ms);
        if let Some(override_val) = plugin_config_override {
            cfg.config = override_val;
        }
        return Ok(cfg.clone());
    }

    let binary = resolve_official_plugin_binary(&args.target)
        .or_else(|| resolve_plugin_binary(&args.target))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not resolve plugin `{}` in config, official plugins, or PATH",
                args.target
            )
        })?;

    Ok(PluginConfig {
        name: args.target.clone(),
        command: vec![binary.to_string_lossy().into_owned()],
        enabled: Some(true),
        timeout_ms: Some(args.timeout_ms),
        env: BTreeMap::new(),
        config: plugin_config_override.unwrap_or(Value::Null),
    })
}

fn resolve_from_config(
    target: &str,
    explicit_config: Option<&Path>,
) -> Result<Option<PluginConfig>> {
    let config_path = if let Some(path) = explicit_config {
        path.to_path_buf()
    } else {
        let Some(default_path) = resolve_default_config_path() else {
            return Ok(None);
        };
        if !default_path.is_file() {
            return Ok(None);
        }
        default_path
    };

    let raw = std::fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read config `{}`", config_path.display()))?;
    let loaded = Config::from_toml(&raw)
        .with_context(|| format!("failed to parse config `{}`", config_path.display()))?;
    let matched = loaded
        .plugins
        .into_iter()
        .rev()
        .find(|entry| entry.name == target);
    Ok(matched)
}

async fn run_conformance_suite(
    target: &str,
    plugin_cfg: &PluginConfig,
    timeout: Duration,
) -> ConformanceReport {
    let mut report = ConformanceReport::new(target.to_owned());
    let callback: Arc<dyn HostCallback> = Arc::new(ConformanceHostCallback);

    let init_start = Instant::now();
    let client = match PluginClient::spawn(plugin_cfg, callback, None).await {
        Ok(client) => {
            let manifest = client.manifest();
            let negotiated = client.negotiated_protocol();
            if manifest.name.trim().is_empty() || manifest.version.trim().is_empty() {
                report.push(CheckResult {
                    name: "initialize".into(),
                    status: CheckStatus::Fail,
                    duration_ms: elapsed_ms(init_start),
                    detail: "manifest `name` and `version` must be non-empty".into(),
                });
                _ = client.shutdown().await;
                return report;
            }
            report.plugin_name = Some(manifest.name.clone());
            report.plugin_version = Some(manifest.version.clone());
            report.protocol_version = Some(negotiated.version);
            report.push(CheckResult {
                name: "initialize".into(),
                status: CheckStatus::Pass,
                duration_ms: elapsed_ms(init_start),
                detail: format!(
                    "negotiated v{} for {} {}",
                    negotiated.version, manifest.name, manifest.version
                ),
            });
            client
        }

        Err(err) => {
            report.push(CheckResult {
                name: "initialize".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(init_start),
                detail: err.to_string(),
            });
            return report;
        }
    };

    report.push(check_tools(&client).await);
    report.push(check_commands(&client).await);
    report.push(check_hooks(&client).await);
    report.push(check_prompt_sections(&client).await);
    report.push(check_attachment_converter(&client).await);
    report.push(check_compaction(&client).await);
    report.push(check_malformed_request(&client, timeout).await);
    report.push(check_cancellation(&client, timeout).await);
    report.push(check_shutdown(&client).await);

    report
}

async fn check_tools(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let tools = &client.manifest().tools;
    if tools.is_empty() {
        return CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "no tools declared".into(),
        };
    }

    for tool in tools {
        if tool.name.trim().is_empty() || tool.description.trim().is_empty() {
            return CheckResult {
                name: "capability:tools".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: format!("tool `{}` has empty name or description", tool.name),
            };
        }
        if !tool.input_schema.is_object() {
            return CheckResult {
                name: "capability:tools".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: format!("tool `{}` input_schema must be a JSON object", tool.name),
            };
        }
    }

    match client
        .call_tool(
            "__ox_conformance_nonexistent_tool__",
            json!({}),
            ToolCallOptions::default(),
        )
        .await
    {
        Ok(out) if out.is_error => CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!(
                "{} tool(s) valid, unknown tool returned error output",
                tools.len()
            ),
        },

        Err(PluginError::Rpc { code, .. }) => CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!(
                "{} tool(s) valid, unknown tool returned RPC {code}",
                tools.len()
            ),
        },

        Ok(_) => CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: "unknown tool call succeeded without is_error or RPC error".into(),
        },

        Err(err) => CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("unknown tool probe failed: {err}"),
        },
    }
}

async fn check_commands(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let manifest = client.manifest();
    let negotiated = client.negotiated_protocol();
    if manifest.commands.is_empty() && !negotiated.capabilities.dynamic_commands {
        return CheckResult {
            name: "capability:commands".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "no commands declared".into(),
        };
    }

    let commands = match client.list_commands().await {
        Ok(commands) => commands,
        Err(err) => {
            return CheckResult {
                name: "capability:commands".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: format!("command/list failed: {err}"),
            };
        }
    };

    for cmd in &commands {
        if cmd.name.trim().is_empty() || cmd.description.trim().is_empty() {
            return CheckResult {
                name: "capability:commands".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: format!("command `{}` has empty name or description", cmd.name),
            };
        }
    }

    match client
        .invoke_command(
            "__ox_conformance_nonexistent_command__",
            "",
            &ox_core::plugin::PluginCommandContext::default(),
        )
        .await
    {
        Ok(_) | Err(PluginError::Rpc { .. }) => CheckResult {
            name: "capability:commands".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!("{} command(s) listed and validated", commands.len()),
        },

        Err(err) => CheckResult {
            name: "capability:commands".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("command/invoke probe failed: {err}"),
        },
    }
}

async fn check_hooks(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let hooks = &client.manifest().hooks;
    if hooks.is_empty() {
        return CheckResult {
            name: "capability:hooks".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "no hooks subscribed".into(),
        };
    }

    let sample = sample_hook_input(hooks[0].event);
    match client.invoke_hook(&sample).await {
        Ok(_) => CheckResult {
            name: "capability:hooks".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!(
                "{} subscription(s), {:?} hook returned valid result",
                hooks.len(),
                hooks[0].event
            ),
        },

        Err(PluginError::Rpc { code, message }) => CheckResult {
            name: "capability:hooks".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("hook/invoke returned RPC error ({code}): {message}"),
        },

        Err(err) => CheckResult {
            name: "capability:hooks".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("hook/invoke failed: {err}"),
        },
    }
}

fn sample_hook_input(event: HookEvent) -> HookInput {
    let cwd = PathBuf::from("/tmp");
    match event {
        HookEvent::SessionStart => HookInput::session_start(cwd),
        HookEvent::UserPromptSubmit => HookInput::user_prompt_submit(cwd, "conformance probe"),
        HookEvent::PreToolUse => {
            HookInput::pre_tool_use(cwd, "read", json!({ "path": "README.md" }))
        }
        HookEvent::PermissionRequest => {
            HookInput::permission_request(cwd, "read", json!({ "path": "README.md" }), None)
        }
        HookEvent::PostToolUse => HookInput::post_tool_use(cwd, "read", json!({}), "ok", false),
        HookEvent::PreCompact => HookInput::pre_compact(cwd, None, Some("manual".into()), None),
        HookEvent::SubagentStop => HookInput::subagent_stop(cwd),
        HookEvent::TurnEnd => HookInput::turn_end(cwd, 1),
        HookEvent::Stop => HookInput::stop(cwd),
        HookEvent::PromptWait => HookInput::prompt_wait(cwd, None, PromptWaitKind::IdlePrompt),
        HookEvent::SessionEnd => HookInput::session_end(cwd),
    }
}

async fn check_prompt_sections(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let manifest = client.manifest();
    let negotiated = client.negotiated_protocol();
    if manifest.prompt_sections.is_empty() && !negotiated.capabilities.dynamic_prompt_sections {
        return CheckResult {
            name: "capability:prompt_sections".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "no prompt sections declared".into(),
        };
    }

    let params = PromptSectionsParams {
        cwd: None,
        trusted: Some(false),
    };
    match client.prompt_sections(&params).await {
        Ok(sections) => {
            if let Some(bad) = sections.iter().find(|s| s.name.trim().is_empty()) {
                return CheckResult {
                    name: "capability:prompt_sections".into(),
                    status: CheckStatus::Fail,
                    duration_ms: elapsed_ms(start),
                    detail: format!("prompt section has empty name: {:?}", bad.name),
                };
            }
            CheckResult {
                name: "capability:prompt_sections".into(),
                status: CheckStatus::Pass,
                duration_ms: elapsed_ms(start),
                detail: format!("{} prompt section(s) validated", sections.len()),
            }
        }

        Err(err) => CheckResult {
            name: "capability:prompt_sections".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("prompt/sections failed: {err}"),
        },
    }
}

async fn check_attachment_converter(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let converters = &client.manifest().attachment_converters;
    if converters.is_empty() {
        return CheckResult {
            name: "capability:attachment_converter".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "no attachment converters declared".into(),
        };
    }

    let params = AttachmentConvertParams {
        media_type: converters[0].clone(),
        filename: Some("conformance.bin".into()),
        path: None,
        data_base64: Some(String::new()),
        target_modalities: vec![InputModality::Text],
    };
    match client.convert_attachment(&params).await {
        Ok(blocks) => CheckResult {
            name: "capability:attachment_converter".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!("converter returned {} block(s)", blocks.len()),
        },

        Err(PluginError::Rpc { code, .. }) => CheckResult {
            name: "capability:attachment_converter".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!("converter handled probe with structured RPC {code}"),
        },

        Err(err) => CheckResult {
            name: "capability:attachment_converter".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("attachment/convert failed: {err}"),
        },
    }
}

async fn check_compaction(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    if !client.manifest().compaction {
        return CheckResult {
            name: "capability:compaction".into(),
            status: CheckStatus::Skip,
            duration_ms: elapsed_ms(start),
            detail: "compaction not declared".into(),
        };
    }

    let params = CompactionRpcParams {
        messages: vec![Message::user("conformance compaction probe")],
        previous_summary: None,
        focus: None,
        hook_guidance: None,
        trigger: "manual".into(),
        model: "conformance-model".into(),
        cwd: None,
        prompt_file: None,
        prompt_override: None,
        active_skills: None,
    };
    match client.compact(&params).await {
        Ok(res) if !res.summary.trim().is_empty() => CheckResult {
            name: "capability:compaction".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!("compaction returned {} byte summary", res.summary.len()),
        },

        Ok(_) => CheckResult {
            name: "capability:compaction".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: "compaction returned empty summary".into(),
        },

        Err(err) => CheckResult {
            name: "capability:compaction".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("compaction/compact failed: {err}"),
        },
    }
}

async fn check_malformed_request(client: &PluginClient, timeout: Duration) -> CheckResult {
    let start = Instant::now();

    match client
        .call_raw(UNKNOWN_METHOD_PROBE, json!({}), Some(timeout))
        .await
    {
        Err(PluginError::Rpc {
            code: RPC_METHOD_NOT_FOUND,
            ..
        }) => {}

        other => {
            return CheckResult {
                name: "malformed_request".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: format!("expected RPC -32601 for unknown method, got {other:?}"),
            };
        }
    }

    let manifest = client.manifest();
    let invalid_params_method = if !manifest.tools.is_empty() {
        Some("tool/call")
    } else if !manifest.commands.is_empty() {
        Some("command/invoke")
    } else if !manifest.hooks.is_empty() {
        Some("hook/invoke")
    } else if manifest.compaction {
        Some("compaction/compact")
    } else if !manifest.attachment_converters.is_empty() {
        Some("attachment/convert")
    } else {
        None
    };

    if let Some(method) = invalid_params_method {
        match client
            .call_raw(method, json!("not-an-object"), Some(timeout))
            .await
        {
            Err(PluginError::Rpc {
                code: RPC_INVALID_PARAMS,
                ..
            }) => {}

            other => {
                return CheckResult {
                    name: "malformed_request".into(),
                    status: CheckStatus::Fail,
                    duration_ms: elapsed_ms(start),
                    detail: format!(
                        "expected RPC -32602 for invalid `{method}` params, got {other:?}"
                    ),
                };
            }
        }
    }

    match client
        .call_raw(LIVENESS_PROBE, json!({}), Some(timeout))
        .await
    {
        Err(PluginError::Rpc {
            code: RPC_METHOD_NOT_FOUND,
            ..
        }) => CheckResult {
            name: "malformed_request".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: match invalid_params_method {
                Some(method) => format!(
                    "returned -32601 on unknown method, -32602 on `{method}`, and remained responsive"
                ),
                None => "returned -32601 on unknown method and remained responsive".into(),
            },
        },

        other => CheckResult {
            name: "malformed_request".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("plugin failed post-error liveness probe: {other:?}"),
        },
    }
}

async fn check_cancellation(client: &PluginClient, timeout: Duration) -> CheckResult {
    let start = Instant::now();
    if let Err(err) = client.notify(CANCEL_REQUEST_METHOD, json!({ "id": 999_999 })) {
        return CheckResult {
            name: "cancellation".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("failed to send $/cancelRequest notification: {err}"),
        };
    }

    match client
        .call_raw(POST_CANCEL_PROBE, json!({}), Some(timeout))
        .await
    {
        Err(PluginError::Rpc {
            code: RPC_METHOD_NOT_FOUND,
            ..
        }) => CheckResult {
            name: "cancellation".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: "tolerated $/cancelRequest notification and remained responsive".into(),
        },

        other => CheckResult {
            name: "cancellation".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("expected RPC -32601 on post-cancel follow-up ping, got {other:?}"),
        },
    }
}

async fn check_shutdown(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    match client.shutdown().await {
        Ok(()) => CheckResult {
            name: "shutdown".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: "clean shutdown completed".into(),
        },

        Err(err) => CheckResult {
            name: "shutdown".into(),
            status: CheckStatus::Fail,
            duration_ms: elapsed_ms(start),
            detail: format!("shutdown failed: {err}"),
        },
    }
}

fn write_report(
    report: &ConformanceReport,
    json_mode: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    if json_mode {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&report.to_json())?
        )?;
        return Ok(());
    }

    if let (Some(name), Some(version), Some(proto)) = (
        &report.plugin_name,
        &report.plugin_version,
        report.protocol_version,
    ) {
        writeln!(stdout, "Plugin: {name} {version} (protocol v{proto})")?;
    } else {
        writeln!(stdout, "Plugin target: {}", report.target)?;
    }

    for check in &report.checks {
        let badge = match check.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Skip => "SKIP",
            CheckStatus::Fail => "FAIL",
        };
        writeln!(
            stdout,
            "  [{badge}] {:<32} ({:>4} ms) {}",
            check.name, check.duration_ms, check.detail
        )?;
    }

    writeln!(
        stdout,
        "Summary: {} passed, {} skipped, {} failed",
        report.passed, report.skipped, report.failed
    )?;
    Ok(())
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_core::plugin::{
        HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
        HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS, HOST_METHOD_LOG, HOST_METHOD_SEND_MESSAGE,
    };
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn conformance_host_callback_stubs_all_seven_host_methods() {
        let cb = ConformanceHostCallback;
        let cases = [
            (
                HOST_METHOD_LOG,
                json!({ "level": "info", "message": "hello" }),
            ),
            (
                HOST_METHOD_ASK_PERMISSION,
                json!({ "tool_name": "bash", "arguments": {} }),
            ),
            (
                HOST_METHOD_INVOKE_TOOL,
                json!({ "name": "read", "arguments": {} }),
            ),
            (HOST_METHOD_COMPLETE, json!({ "prompt": "summarize" })),
            (
                HOST_METHOD_EMIT_HINT,
                json!({ "id": "tip", "text": "use /help" }),
            ),
            (
                HOST_METHOD_SEND_MESSAGE,
                json!({ "to": "peer-a", "body": "ping" }),
            ),
            (HOST_METHOD_LIST_PEERS, json!({})),
        ];

        for (method, params) in cases {
            let reply = cb
                .handle_request(method, params)
                .await
                .unwrap_or_else(|err| panic!("method `{method}` failed: {err:?}"));
            assert!(
                reply.is_object(),
                "method `{method}` must return JSON object"
            );
        }

        let unknown = cb
            .handle_request("custom/unknown", json!({}))
            .await
            .expect_err("unknown callback must fail");
        assert_eq!(unknown.code, RPC_METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn run_plugin_test_passes_conforming_script_and_emits_json() {
        let dir = TempDir::new().expect("temp dir");
        let script_path = dir.path().join("conforming_plugin.sh");
        let script = indoc! {r#"
            #!/bin/sh
            while IFS= read -r line; do
              id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
              method=$(printf '%s\n' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
              case "$method" in
                initialize)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"name":"demo","version":"1.0.0","protocol_version":1,"tools":[{"name":"echo","description":"Echo tool","input_schema":{"type":"object"}}],"commands":[{"name":"hello","description":"Say hello"}],"hooks":[{"event":"PreToolUse"}],"prompt_sections":[{"name":"intro","content":"hi"}],"attachment_converters":["application/pdf"],"compaction":true}}\n' "$id"
                  ;;
                tool/call)
                  if printf '%s\n' "$line" | grep -q '"params":"not-an-object"'; then
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"invalid params"}}\n' "$id"
                  else
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown tool"}}\n' "$id"
                  fi
                  ;;
                command/list)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"commands":[{"name":"hello","description":"Say hello"}]}}\n' "$id"
                  ;;
                command/invoke)
                  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown command"}}\n' "$id"
                  ;;
                hook/invoke)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
                  ;;
                prompt/sections)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"sections":[{"name":"intro","content":"hi"}]}}\n' "$id"
                  ;;
                attachment/convert)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"blocks":[]}}\n' "$id"
                  ;;
                compaction/compact)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"summary":"compacted summary"}}\n' "$id"
                  ;;
                shutdown)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
                  exit 0
                  ;;
                '$/cancelRequest')
                  ;;
                *)
                  if [ -n "$id" ]; then
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
                  fi
                  ;;
              esac
            done
        "#};
        std::fs::write(&script_path, script).expect("write script");

        let args = PluginTestArgs {
            target: "sh".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            config: None,
            timeout_ms: 3_000,
            plugin_config: Some(r#"{"mode":"test"}"#.into()),
            json: true,
        };
        let mut out = Vec::new();
        run_plugin_test(args, &mut out)
            .await
            .expect("conforming plugin should pass");

        let parsed: Value = serde_json::from_slice(&out).expect("parse JSON output");
        assert_eq!(parsed["plugin_name"], "demo");
        assert_eq!(parsed["protocol_version"], 1);
        assert_eq!(parsed["passed"], 10);
        assert_eq!(parsed["skipped"], 0);
        assert_eq!(parsed["failed"], 0);

        let actual: Vec<(&str, &str)> = parsed["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().expect("check name"),
                    c["status"].as_str().expect("check status"),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                ("initialize", "pass"),
                ("capability:tools", "pass"),
                ("capability:commands", "pass"),
                ("capability:hooks", "pass"),
                ("capability:prompt_sections", "pass"),
                ("capability:attachment_converter", "pass"),
                ("capability:compaction", "pass"),
                ("malformed_request", "pass"),
                ("cancellation", "pass"),
                ("shutdown", "pass"),
            ]
        );
    }

    #[tokio::test]
    async fn run_plugin_test_reports_skips_and_post_init_failure_in_text_output() {
        let dir = TempDir::new().expect("temp dir");
        let script_path = dir.path().join("non_conforming_plugin.sh");
        let script = indoc! {r#"
            #!/bin/sh
            while IFS= read -r line; do
              id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
              method=$(printf '%s\n' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
              case "$method" in
                initialize)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{"name":"minimal","version":"0.2.0","protocol_version":1}}\n' "$id"
                  ;;
                __ox_conformance/unknown_method)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
                  ;;
                shutdown)
                  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
                  exit 0
                  ;;
                '$/cancelRequest')
                  ;;
                *)
                  if [ -n "$id" ]; then
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
                  fi
                  ;;
              esac
            done
        "#};
        std::fs::write(&script_path, script).expect("write script");

        let args = PluginTestArgs {
            target: "sh".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            config: None,
            timeout_ms: 3_000,
            plugin_config: None,
            json: false,
        };
        let mut out = Vec::new();
        let err = run_plugin_test(args, &mut out)
            .await
            .expect_err("non-conformant plugin must fail");
        assert!(err.to_string().contains("1 check(s) failed"));

        let text = String::from_utf8(out).expect("utf8 output");
        assert!(text.contains("Plugin: minimal 0.2.0 (protocol v1)"));
        assert!(text.contains("[FAIL] malformed_request"));
        assert!(text.contains("Summary: 3 passed, 6 skipped, 1 failed"));
    }

    #[tokio::test]
    async fn run_plugin_test_fails_and_still_writes_json_on_incompatible_protocol() {
        let dir = TempDir::new().expect("temp dir");
        let script_path = dir.path().join("bad_version_plugin.sh");
        let script = indoc! {r#"
            #!/bin/sh
            while IFS= read -r line; do
              printf '{"jsonrpc":"2.0","id":1,"result":{"name":"future","version":"2.0.0","protocol_version":99}}\n'
            done
        "#};
        std::fs::write(&script_path, script).expect("write script");

        let args = PluginTestArgs {
            target: "sh".into(),
            args: vec![script_path.to_string_lossy().into_owned()],
            config: None,
            timeout_ms: 3_000,
            plugin_config: None,
            json: true,
        };
        let mut out = Vec::new();
        let err = run_plugin_test(args, &mut out)
            .await
            .expect_err("incompatible plugin must fail");
        assert!(err.to_string().contains("conformance failed"));

        let parsed: Value = serde_json::from_slice(&out).expect("JSON report still written");
        assert_eq!(parsed["failed"], 1);
        assert_eq!(parsed["checks"][0]["name"], "initialize");
        assert_eq!(parsed["checks"][0]["status"], "fail");
    }
}
