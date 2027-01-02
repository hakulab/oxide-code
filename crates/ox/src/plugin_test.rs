//! Conformance test harness for out-of-process `ox` plugins (`ox plugin test`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use clap::Args;
use ox_core::catalog::InputModality;
use ox_core::hooks::{HookEvent, HookInput, PermissionDecision, PromptWaitKind};
use ox_core::plugin::{
    AttachmentConvertParams, CANCEL_REQUEST_METHOD, CompactionRpcParams, EnqueueDelivery,
    HostAskPermissionResult, HostCallback, HostCompleteResult, HostEnqueuePromptResult,
    HostInvokeToolResult, HostListCommandsResult, HostListPeersResult, HostRequest,
    HostSelectResult, HostSendMessageResult, PluginClient, PluginConfig, PluginError,
    PromptSectionsParams, RPC_INVALID_PARAMS, RPC_METHOD_NOT_FOUND, RpcError, ToolCallOptions,
    WireContentBlock, WireMessage, WireRole, resolve_plugin_binary,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::runtime::{resolve_config_source, resolve_default_config_path};
use crate::workspace::{
    fold_configured_plugins, merge_inline_plugin_tables, resolve_official_plugin_binary,
};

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
    /// Path to a TOML configuration file used to resolve named `[[plugins]]` entries (populated
    /// from the top-level `--config` flag).
    #[arg(skip)]
    pub(crate) config: Option<PathBuf>,
    /// Per-request RPC timeout in milliseconds.
    #[arg(
        long,
        default_value_t = DEFAULT_CONFORMANCE_TIMEOUT_MS,
        value_parser = clap::builder::RangedU64ValueParser::<u64>::new().range(1..),
    )]
    pub(crate) timeout_ms: u64,
    /// Optional JSON value forwarded as `initialize.params.config`.
    #[arg(long, value_name = "JSON")]
    pub(crate) plugin_config: Option<String>,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum CheckStatus {
    Pass,
    Skip,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CheckResult {
    name: String,
    status: CheckStatus,
    duration_ms: u64,
    detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ConformanceReport {
    target: String,
    plugin_name: Option<String>,
    plugin_version: Option<String>,
    protocol_version: Option<u32>,
    passed: usize,
    skipped: usize,
    failed: usize,
    checks: Vec<CheckResult>,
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
            HostRequest::Log(_)
            | HostRequest::EmitHint(_)
            | HostRequest::StandingState(_)
            | HostRequest::Notice(_) => json!({}),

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
                stop_reason: None,
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::SendMessage(msg) => serde_json::to_value(HostSendMessageResult {
                delivered_to: vec![msg.to],
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::ListPeers(_) => serde_json::to_value(HostListPeersResult {
                peers: vec!["conformance-host".into()],
                sessions: Vec::new(),
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::EnqueuePrompt(_) => serde_json::to_value(HostEnqueuePromptResult {
                accepted: true,
                delivery: EnqueueDelivery::StartedTurn,
            })
            .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::Select(_) => serde_json::to_value(HostSelectResult::unsupported())
                .map_err(|err| RpcError::internal_error(err.to_string()))?,

            HostRequest::ListCommands(_) => serde_json::to_value(HostListCommandsResult::default())
                .map_err(|err| RpcError::internal_error(err.to_string()))?,
        };
        Ok(reply)
    }
}

/// Resolves the target plugin, runs the conformance suite, writes the report, and returns an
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
                .context("invalid JSON supplied to `--plugin-config`")?,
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
            startup_timeout_ms: None,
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
                    anyhow!(
                        "plugin `{}` has no command in config and no matching binary was found",
                        args.target
                    )
                })?;
            cfg.command = vec![binary.to_string_lossy().into_owned()];
        }
        cfg.timeout_ms = Some(args.timeout_ms);
        cfg.startup_timeout_ms = None;
        if let Some(override_val) = plugin_config_override {
            cfg.config = override_val;
        }
        return Ok(cfg.clone());
    }

    let binary = resolve_official_plugin_binary(&args.target)
        .or_else(|| resolve_plugin_binary(&args.target))
        .ok_or_else(|| {
            anyhow!(
                "could not resolve plugin `{}` in config, official plugins, or PATH",
                args.target
            )
        })?;

    Ok(PluginConfig {
        name: args.target.clone(),
        command: vec![binary.to_string_lossy().into_owned()],
        enabled: Some(true),
        timeout_ms: Some(args.timeout_ms),
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: plugin_config_override.unwrap_or(Value::Null),
    })
}

fn resolve_from_config(
    target: &str,
    explicit_config: Option<&Path>,
) -> Result<Option<PluginConfig>> {
    let Some(source) = resolve_config_source(
        explicit_config.map(Path::to_path_buf),
        resolve_default_config_path(),
    ) else {
        return Ok(None);
    };
    let loaded = source
        .load()
        .with_context(|| format!("failed to load config `{}`", source.path().display()))?;

    let merged = merge_inline_plugin_tables(
        &loaded.config.plugins,
        &loaded.config.mcp,
        &loaded.config.guard,
    )
    .with_context(|| {
        let path = source.path().display();
        format!("invalid inline plugin configuration in {path}")
    })?;
    let folded = fold_configured_plugins(&merged);
    Ok(folded.into_iter().find(|entry| entry.name == target))
}

async fn run_conformance_suite(
    target: &str,
    plugin_cfg: &PluginConfig,
    timeout: Duration,
) -> ConformanceReport {
    let mut report = ConformanceReport::new(target.to_owned());
    let callback: Arc<dyn HostCallback> = Arc::new(ConformanceHostCallback);

    let init_start = Instant::now();
    let isolation_dir = match tempfile::TempDir::new() {
        Ok(dir) => dir,
        Err(err) => {
            report.push(CheckResult {
                name: "initialize".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(init_start),
                detail: format!("failed to create isolated state directory: {err}"),
            });
            return report;
        }
    };
    let isolated_cfg = with_isolated_xdg_env(plugin_cfg, isolation_dir.path());

    let client = match PluginClient::spawn(&isolated_cfg, None, callback, None).await {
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

fn with_isolated_xdg_env(plugin_cfg: &PluginConfig, dir: &Path) -> PluginConfig {
    let mut isolated = plugin_cfg.clone();
    for (var, subdir) in [
        ("XDG_STATE_HOME", "state"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        isolated.env.insert(
            var.to_owned(),
            dir.join(subdir).to_string_lossy().into_owned(),
        );
    }
    isolated
}

async fn check_tools(client: &PluginClient) -> CheckResult {
    let start = Instant::now();
    let manifest = client.manifest();
    let tools = &manifest.tools;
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
        Ok(out) if out.is_error => {
            ox_core::session::cleanup_staged_file_snapshots(&out.file_changes);
            CheckResult {
                name: "capability:tools".into(),
                status: CheckStatus::Pass,
                duration_ms: elapsed_ms(start),
                detail: format!(
                    "{} tool(s) valid, unknown tool returned error output",
                    tools.len()
                ),
            }
        }

        Ok(out) => {
            ox_core::session::cleanup_staged_file_snapshots(&out.file_changes);
            CheckResult {
                name: "capability:tools".into(),
                status: CheckStatus::Fail,
                duration_ms: elapsed_ms(start),
                detail: "unknown tool call succeeded without is_error or RPC error".into(),
            }
        }

        Err(PluginError::Rpc { code, .. }) => CheckResult {
            name: "capability:tools".into(),
            status: CheckStatus::Pass,
            duration_ms: elapsed_ms(start),
            detail: format!(
                "{} tool(s) valid, unknown tool returned RPC {code}",
                tools.len()
            ),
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
            None,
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
    let manifest = client.manifest();
    let hooks = &manifest.hooks;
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
        pinned_context: Vec::new(),
    };
    match client.prompt_sections(&params).await {
        Ok(result) => {
            if let Some(bad) = result.sections.iter().find(|s| s.name.trim().is_empty()) {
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
                detail: format!("{} prompt section(s) validated", result.sections.len()),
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
    let manifest = client.manifest();
    let converters = &manifest.attachment_converters;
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
        messages: vec![WireMessage {
            role: WireRole::User,
            content: vec![WireContentBlock::Text {
                text: "conformance compaction probe".into(),
            }],
        }],
        previous_summary: None,
        previous_modified_files: Vec::new(),
        previous_read_files: Vec::new(),
        focus: None,
        hook_guidance: None,
        trigger: "manual".into(),
        model: "conformance-model".into(),
        cwd: None,
        trusted: None,
        prompt_file: None,
        prompt_override: None,
        prompt_append: None,
        session_id: None,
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
    let negotiated = client.negotiated_protocol();
    let invalid_params_method = if !manifest.tools.is_empty() {
        Some("tool/call")
    } else if !manifest.commands.is_empty() || negotiated.capabilities.dynamic_commands {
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
        writeln!(stdout, "{}", serde_json::to_string_pretty(report)?)?;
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
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use indoc::{formatdoc, indoc};
    use ox_core::hooks::{HookErrorPolicy, HookEvent};
    use ox_core::plugin::{
        HOST_METHOD_ASK_PERMISSION, HOST_METHOD_COMPLETE, HOST_METHOD_EMIT_HINT,
        HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_INVOKE_TOOL, HOST_METHOD_LIST_PEERS,
        HOST_METHOD_LOG, HOST_METHOD_NOTICE, HOST_METHOD_SEND_MESSAGE, HOST_METHOD_STANDING_STATE,
        HostCallback as _, PluginCommand, PluginConfig, PluginHookSubscription, PluginManifest,
        RPC_METHOD_NOT_FOUND, RpcError, ToolCallResult, ToolDefinition,
    };
    use ox_core::prompt::PromptSection;
    use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{
        CheckStatus, ConformanceHostCallback, LIVENESS_PROBE, POST_CANCEL_PROBE, PluginTestArgs,
        check_attachment_converter, check_cancellation, check_commands, check_compaction,
        check_hooks, check_malformed_request, check_prompt_sections, check_shutdown, check_tools,
        resolve_target_plugin, run_plugin_test, with_isolated_xdg_env,
    };

    #[tokio::test]
    async fn conformance_host_callback_stubs_all_host_methods() {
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
            (HOST_METHOD_STANDING_STATE, json!({ "active_count": 1 })),
            (
                HOST_METHOD_NOTICE,
                json!({ "key": "status", "message": "checking" }),
            ),
            (
                HOST_METHOD_ENQUEUE_PROMPT,
                json!({ "prompt": "run scheduled check" }),
            ),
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
        let script_path = conformance_fixture_script();

        let args = PluginTestArgs {
            target: "bash".into(),
            args: vec![
                script_path.to_string_lossy().into_owned(),
                "conforming".into(),
            ],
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
        let script_path = conformance_fixture_script();

        let args = PluginTestArgs {
            target: "bash".into(),
            args: vec![
                script_path.to_string_lossy().into_owned(),
                "non_conforming".into(),
            ],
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
        let script_path = conformance_fixture_script();

        let args = PluginTestArgs {
            target: "bash".into(),
            args: vec![
                script_path.to_string_lossy().into_owned(),
                "bad_version".into(),
            ],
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
        assert!(
            parsed["checks"][0]["detail"]
                .as_str()
                .expect("failure detail")
                .contains("incompatible plugin protocol version")
        );
    }

    #[tokio::test]
    async fn run_plugin_test_rejects_empty_manifest_name_and_prints_target_header() {
        let script_path = conformance_fixture_script();

        let args = PluginTestArgs {
            target: "bash".into(),
            args: vec![
                script_path.to_string_lossy().into_owned(),
                "empty_name".into(),
            ],
            config: None,
            timeout_ms: 3_000,
            plugin_config: None,
            json: false,
        };
        let mut out = Vec::new();
        let err = run_plugin_test(args, &mut out)
            .await
            .expect_err("empty manifest name must fail");
        assert!(err.to_string().contains("1 check(s) failed"));

        let text = String::from_utf8(out).expect("utf8 output");
        assert!(text.contains("Plugin target: bash"));
        assert!(text.contains("manifest `name` and `version` must be non-empty"));
    }

    #[tokio::test]
    async fn resolve_target_plugin_loads_and_folds_configured_plugin_entries() {
        let dir = TempDir::new().expect("temp dir");
        let script_path = conformance_fixture_script();
        let script_str = script_path.to_string_lossy();
        let config_path = dir.path().join("config.toml");
        let config_toml = formatdoc! {r#"
            [[plugins]]
            name = "demo-cfg"
            command = ["bash", "{script_str}", "conforming"]
            startup_timeout_ms = 0
            env = {{ BASE_KEY = "one" }}
            config = {{ mode = "initial" }}

            [[plugins]]
            name = "demo-cfg"
            env = {{ EXTRA_KEY = "two" }}
        "#};
        std::fs::write(&config_path, config_toml).expect("write config.toml");

        let args = PluginTestArgs {
            target: "demo-cfg".into(),
            args: Vec::new(),
            config: Some(config_path),
            timeout_ms: 4_000,
            plugin_config: None,
            json: true,
        };
        let resolved = resolve_target_plugin(&args).expect("resolve configured plugin");
        assert_eq!(resolved.name, "demo-cfg");
        assert_eq!(
            resolved.command,
            vec!["bash", script_str.as_ref(), "conforming"]
        );
        assert_eq!(resolved.timeout_ms, Some(4_000));
        assert_eq!(resolved.startup_timeout_ms, None);
        assert_eq!(
            resolved.env.get("BASE_KEY").map(String::as_str),
            Some("one")
        );
        assert_eq!(
            resolved.env.get("EXTRA_KEY").map(String::as_str),
            Some("two")
        );
        assert_eq!(resolved.config, json!({ "mode": "initial" }));

        let mut out = Vec::new();
        run_plugin_test(args, &mut out)
            .await
            .expect("config-resolved plugin should pass conformance");
        let parsed: Value = serde_json::from_slice(&out).expect("parse JSON output");
        assert_eq!(parsed["passed"], 10);
        assert_eq!(parsed["failed"], 0);
    }

    #[test]
    fn resolve_target_plugin_handles_overrides_and_resolution_errors() {
        let dir = TempDir::new().expect("temp dir");
        let config_path = dir.path().join("config.toml");
        let config_toml = indoc! {r#"
            [[plugins]]
            name = "with-cmd"
            command = ["echo", "hi"]
            config = { mode = "initial" }

            [[plugins]]
            name = "missing-cmd"
        "#};
        std::fs::write(&config_path, config_toml).expect("write config.toml");

        let bad_json = resolve_target_plugin(&PluginTestArgs {
            target: "/bin/echo".into(),
            args: Vec::new(),
            config: None,
            timeout_ms: 1_000,
            plugin_config: Some("{not-json".into()),
            json: false,
        })
        .expect_err("invalid --plugin-config JSON must fail");
        assert!(bad_json.to_string().contains("--plugin-config"));

        let missing_cfg = resolve_target_plugin(&PluginTestArgs {
            target: "with-cmd".into(),
            args: Vec::new(),
            config: Some(dir.path().join("nonexistent.toml")),
            timeout_ms: 1_000,
            plugin_config: None,
            json: false,
        })
        .expect_err("unreadable config path must fail");
        assert!(missing_cfg.to_string().contains("failed to load config"));

        let overridden = resolve_target_plugin(&PluginTestArgs {
            target: "with-cmd".into(),
            args: Vec::new(),
            config: Some(config_path.clone()),
            timeout_ms: 2_000,
            plugin_config: Some(r#"{"mode":"override"}"#.into()),
            json: false,
        })
        .expect("override configured plugin config");
        assert_eq!(overridden.config, json!({ "mode": "override" }));

        let empty_cmd = resolve_target_plugin(&PluginTestArgs {
            target: "missing-cmd".into(),
            args: Vec::new(),
            config: Some(config_path.clone()),
            timeout_ms: 1_000,
            plugin_config: None,
            json: false,
        })
        .expect_err("config entry with empty command and no binary must fail");
        assert!(empty_cmd.to_string().contains("has no command in config"));

        let unknown = resolve_target_plugin(&PluginTestArgs {
            target: "__ox_nonexistent_plugin_target__".into(),
            args: Vec::new(),
            config: Some(config_path),
            timeout_ms: 1_000,
            plugin_config: None,
            json: false,
        })
        .expect_err("unresolved plugin target must fail");
        assert!(unknown.to_string().contains("could not resolve plugin"));
    }

    #[test]
    fn resolve_from_config_honors_inline_mcp_and_guard_tables() {
        let dir = TempDir::new().expect("temp dir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            indoc! {r#"
                [mcp]
                timeout_ms = 60000

                [mcp.servers.local]
                command = ["mcp-local"]

                [guard]
                enabled = true

                [guard.file_edits]
                enabled = true
            "#},
        )
        .expect("write config.toml");

        let mcp = super::resolve_from_config("mcp", Some(&config_path))
            .expect("resolve inline mcp")
            .expect("mcp plugin entry");
        assert_eq!(mcp.name, "mcp");
        assert_eq!(
            mcp.config,
            json!({
                "timeout_ms": 60_000,
                "servers": { "local": { "command": ["mcp-local"] } }
            })
        );

        let guard = super::resolve_from_config("guard", Some(&config_path))
            .expect("resolve inline guard")
            .expect("guard plugin entry");
        assert_eq!(guard.name, "guard");
        assert_eq!(guard.enabled, Some(true));
        assert_eq!(guard.config, json!({ "file_edits": { "enabled": true } }));
    }

    #[tokio::test]
    async fn check_tools_validates_definitions_and_unknown_tool_responses() {
        let mut blank_desc = base_manifest();
        blank_desc.tools.push(ToolDefinition {
            name: "echo".into(),
            description: "   ".into(),
            input_schema: json!({}),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        });
        let client = ScriptedPlugin::new(blank_desc).connect().await.unwrap();
        let res = check_tools(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("empty name or description"));

        let mut bad_schema = base_manifest();
        bad_schema.tools.push(ToolDefinition {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: json!("not-an-object"),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        });
        let client = ScriptedPlugin::new(bad_schema).connect().await.unwrap();
        let res = check_tools(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("input_schema must be a JSON object"));

        let mut valid = base_manifest();
        valid.tools.push(ToolDefinition {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        });

        let client = ScriptedPlugin::new(valid.clone())
            .on_request("tool/call", |_| {
                ScriptedReply::Result(
                    serde_json::to_value(ToolCallResult {
                        content: "unknown tool".into(),
                        is_error: true,
                        display: None,
                        file_changes: Vec::new(),
                        context_tags: Vec::new(),
                    })
                    .unwrap(),
                )
            })
            .connect()
            .await
            .unwrap();
        let res = check_tools(&client).await;
        assert_eq!(res.status, CheckStatus::Pass);
        assert!(res.detail.contains("returned error output"));

        let client = ScriptedPlugin::new(valid.clone())
            .on_request("tool/call", |_| {
                ScriptedReply::Result(
                    serde_json::to_value(ToolCallResult {
                        content: "ok".into(),
                        is_error: false,
                        display: None,
                        file_changes: Vec::new(),
                        context_tags: Vec::new(),
                    })
                    .unwrap(),
                )
            })
            .connect()
            .await
            .unwrap();
        let res = check_tools(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("without is_error or RPC error"));

        let client = ScriptedPlugin::new(valid)
            .on_request("tool/call", |_| ScriptedReply::Close)
            .connect()
            .await
            .unwrap();
        let res = check_tools(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("unknown tool probe failed"));
    }

    #[tokio::test]
    async fn check_commands_and_hooks_report_failures() {
        let mut with_cmd = base_manifest();
        with_cmd.commands.push(PluginCommand {
            name: "hello".into(),
            description: "Say hello".into(),
            default_keybinding: None,
            arguments: Vec::new(),
            inline_trigger: None,
        });
        let client = ScriptedPlugin::new(with_cmd.clone())
            .on_request("command/list", |_| {
                ScriptedReply::Error(RpcError::internal_error("boom"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_commands(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("command/list failed"));

        let client = ScriptedPlugin::new(with_cmd.clone())
            .on_request("command/list", |_| {
                ScriptedReply::Result(json!({ "commands": [{ "name": "x", "description": "" }] }))
            })
            .connect()
            .await
            .unwrap();
        let res = check_commands(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("empty name or description"));

        let client = ScriptedPlugin::new(with_cmd)
            .on_request("command/list", |_| {
                ScriptedReply::Result(
                    json!({ "commands": [{ "name": "hello", "description": "Say hello" }] }),
                )
            })
            .on_request("command/invoke", |_| ScriptedReply::Close)
            .connect()
            .await
            .unwrap();
        let res = check_commands(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("command/invoke probe failed"));

        let mut with_hook = base_manifest();
        with_hook.hooks.push(PluginHookSubscription {
            event: HookEvent::PreToolUse,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        });
        let client = ScriptedPlugin::new(with_hook.clone())
            .on_request("hook/invoke", |_| {
                ScriptedReply::Error(RpcError::internal_error("hook crash"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_hooks(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("hook/invoke returned RPC error"));

        let client = ScriptedPlugin::new(with_hook)
            .on_request("hook/invoke", |_| ScriptedReply::Close)
            .connect()
            .await
            .unwrap();
        let res = check_hooks(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("hook/invoke failed"));
    }

    #[tokio::test]
    async fn check_prompts_attachments_and_compaction_report_failures() {
        let mut with_prompt = base_manifest();
        with_prompt
            .prompt_sections
            .push(PromptSection::new("intro", "hi"));
        let client = ScriptedPlugin::new(with_prompt.clone())
            .on_request("prompt/sections", |_| {
                ScriptedReply::Result(json!({ "sections": [{ "name": " ", "content": "x" }] }))
            })
            .connect()
            .await
            .unwrap();
        let res = check_prompt_sections(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("empty name"));

        let client = ScriptedPlugin::new(with_prompt)
            .on_request("prompt/sections", |_| {
                ScriptedReply::Error(RpcError::internal_error("prompt fail"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_prompt_sections(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("prompt/sections failed"));

        let mut with_att = base_manifest();
        with_att
            .attachment_converters
            .push("application/pdf".into());
        let client = ScriptedPlugin::new(with_att.clone())
            .on_request("attachment/convert", |_| {
                ScriptedReply::Error(RpcError::invalid_params("empty payload"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_attachment_converter(&client).await;
        assert_eq!(res.status, CheckStatus::Pass);
        assert!(res.detail.contains("structured RPC"));

        let client = ScriptedPlugin::new(with_att)
            .on_request("attachment/convert", |_| ScriptedReply::Close)
            .connect()
            .await
            .unwrap();
        let res = check_attachment_converter(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("attachment/convert failed"));

        let mut with_compact = base_manifest();
        with_compact.compaction = true;
        let client = ScriptedPlugin::new(with_compact.clone())
            .on_request("compaction/compact", |_| {
                ScriptedReply::Result(json!({ "summary": "   " }))
            })
            .connect()
            .await
            .unwrap();
        let res = check_compaction(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("empty summary"));

        let client = ScriptedPlugin::new(with_compact)
            .on_request("compaction/compact", |_| {
                ScriptedReply::Error(RpcError::internal_error("compact boom"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_compaction(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("compaction/compact failed"));
    }

    #[tokio::test]
    async fn check_malformed_cancellation_and_shutdown_detect_non_conformance() {
        let timeout = Duration::from_secs(2);

        let client = ScriptedPlugin::new(base_manifest())
            .connect()
            .await
            .unwrap();
        let res = check_malformed_request(&client, timeout).await;
        assert_eq!(res.status, CheckStatus::Pass);
        assert!(res.detail.contains("returned -32601 on unknown method"));

        let mut with_tool = base_manifest();
        with_tool.tools.push(ToolDefinition {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: json!({}),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        });
        let client = ScriptedPlugin::new(with_tool)
            .on_request("tool/call", |_| ScriptedReply::Result(json!({})))
            .connect()
            .await
            .unwrap();
        let res = check_malformed_request(&client, timeout).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("expected RPC -32602"));

        let mut with_cmd = base_manifest();
        with_cmd.commands.push(PluginCommand {
            name: "hello".into(),
            description: "Hello".into(),
            default_keybinding: None,
            arguments: Vec::new(),
            inline_trigger: None,
        });
        let client = ScriptedPlugin::new(with_cmd)
            .on_request("command/invoke", |_| {
                ScriptedReply::Error(RpcError::invalid_params("bad"))
            })
            .on_request(LIVENESS_PROBE, |_| ScriptedReply::Result(json!({})))
            .connect()
            .await
            .unwrap();
        let res = check_malformed_request(&client, timeout).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("post-error liveness probe"));

        let client = ScriptedPlugin::new(base_manifest())
            .on_request(POST_CANCEL_PROBE, |_| ScriptedReply::Result(json!({})))
            .connect()
            .await
            .unwrap();
        let res = check_cancellation(&client, timeout).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("post-cancel follow-up ping"));

        let client = ScriptedPlugin::new(base_manifest())
            .on_request("shutdown", |_| {
                ScriptedReply::Error(RpcError::internal_error("refused"))
            })
            .connect()
            .await
            .unwrap();
        let res = check_shutdown(&client).await;
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("shutdown failed"));
    }

    #[test]
    fn with_isolated_xdg_env_overrides_host_xdg_directories() {
        let dir = TempDir::new().expect("tempdir");
        let cfg = PluginConfig {
            name: "demo".into(),
            command: vec!["demo".into()],
            enabled: Some(true),
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::from([
                ("XDG_STATE_HOME".into(), "/host/state".into()),
                ("CUSTOM_VAR".into(), "keep".into()),
            ]),
            config: Value::Null,
        };

        let isolated = with_isolated_xdg_env(&cfg, dir.path());
        assert_eq!(
            isolated.env.get("XDG_STATE_HOME").map(String::as_str),
            Some(dir.path().join("state").to_string_lossy().as_ref())
        );
        assert_eq!(
            isolated.env.get("XDG_DATA_HOME").map(String::as_str),
            Some(dir.path().join("data").to_string_lossy().as_ref())
        );
        assert_eq!(
            isolated.env.get("XDG_CACHE_HOME").map(String::as_str),
            Some(dir.path().join("cache").to_string_lossy().as_ref())
        );
        assert_eq!(
            isolated.env.get("CUSTOM_VAR").map(String::as_str),
            Some("keep")
        );
    }

    fn conformance_fixture_script() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/conformance_plugin.sh")
    }

    fn base_manifest() -> PluginManifest {
        PluginManifest::new("demo", "1.0.0")
    }
}
