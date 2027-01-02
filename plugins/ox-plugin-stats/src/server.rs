//! NDJSON-RPC 2.0 server loop and request dispatch for `/stats`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    DispatchAction, IncomingRequest, Response, RpcError, parse_optional_params, parse_params,
    serve_ndjson,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HookErrorPolicy, HookEvent, HookInput,
    InitializeParams, METHOD_STATS_SUMMARY, PluginCapabilities, PluginCommand, PluginCommandArg,
    PluginCommandOutput, PluginCommandOutputMode, PluginHint, PluginHookSubscription,
    PluginManifest, StatsSummaryParams, StatsSummaryResult,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::db::{
    StatsRange, StatsStore, ToolEvent, UsageEvent, query_stats_report_in_tz, query_stats_summary,
    resolve_db_path,
};
use crate::export::{
    ReportFormat, render_json_report, report_filename, resolve_report_dir, write_report_file,
};
use crate::html::render_html_report;
use crate::open::{OsReportLauncher, ReportLauncher, file_uri_from_path};
use crate::report::{format_full_markdown, format_usage_markdown};
use crate::view::{RenderContext, StatsSort, build_stats_view};

const PLUGIN_NAME: &str = "ox-plugin-stats";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginConfig {
    db_path: Option<PathBuf>,
    report_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedStatsCommand {
    View {
        range: StatsRange,
        plain: bool,
        sort: Option<StatsSort>,
    },
    Report {
        range: StatsRange,
        format: ReportFormat,
        open: bool,
    },
}

impl ParsedStatsCommand {
    fn range(self) -> StatsRange {
        match self {
            Self::View { range, .. } | Self::Report { range, .. } => range,
        }
    }
}

#[derive(Clone)]
pub(crate) enum ServerClock {
    System,
    #[cfg(test)]
    Fixed(jiff::ZonedDateTime),
}

impl ServerClock {
    fn now(&self) -> jiff::ZonedDateTime {
        match self {
            Self::System => jiff::ZonedDateTime::now(),
            #[cfg(test)]
            Self::Fixed(fixed) => fixed.clone(),
        }
    }
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_launcher_and_clock(
        reader,
        writer,
        Arc::new(OsReportLauncher),
        ServerClock::System,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn serve_with_launcher<R, W, L>(
    reader: R,
    writer: W,
    launcher: Arc<L>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    L: ReportLauncher + 'static,
{
    serve_with_launcher_and_clock(reader, writer, launcher, ServerClock::System).await
}

pub(crate) async fn serve_with_launcher_and_clock<R, W, L>(
    reader: R,
    writer: W,
    launcher: Arc<L>,
    clock: ServerClock,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    L: ReportLauncher + 'static,
{
    let mut config = PluginConfig::default();
    let mut store: Option<StatsStore> = None;

    serve_ndjson(reader, writer, async move |req| {
        let IncomingRequest { id, method, params } = req;

        match method.as_str() {
            "initialize" => match handle_initialize(params, &mut config, &mut store) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => {
                let result = CommandListResult {
                    commands: vec![stats_command()],
                };
                DispatchAction::Reply(Response::ok_serialize(id, &result))
            }

            "command/invoke" => {
                match handle_command_invoke(params, &config, launcher.as_ref()).await {
                    Ok(output) => DispatchAction::Reply(Response::ok_serialize(id, &output)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            "hook/invoke" => {
                let now_ms = clock.now().timestamp().as_millisecond();
                match handle_hook_invoke(params, config.db_path.as_deref(), &mut store, now_ms) {
                    Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            METHOD_STATS_SUMMARY => match handle_stats_summary(params, &config, &clock.now()) {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn handle_initialize(
    params: Value,
    config: &mut PluginConfig,
    store: &mut Option<StatsStore>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<Option<PluginConfig>> =
        parse_optional_params("initialize", params)?;
    *config = parsed.config.unwrap_or_default();
    *store = None;
    Ok(plugin_manifest())
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities {
            stats_summary: true,
            ..PluginCapabilities::default()
        },
        commands: vec![stats_command()],
        hooks: vec![
            PluginHookSubscription {
                event: HookEvent::TurnEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
        ],
        hints: vec![PluginHint {
            id: "stats_command".to_owned(),
            text: "Run /stats [range] [--sort <key>] [--plain] or /stats report [range] [--format html|json|md] [--open] for analytics."
                .to_owned(),
            priority: 0,
        }],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

fn stats_command() -> PluginCommand {
    PluginCommand {
        name: "stats".to_owned(),
        description: "Show usage analytics, activity breakdowns, and session context".to_owned(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "range".to_owned(),
            description: Some(
                "Time window: 24h, 7d, 30d, 90d, all, YYYY, YYYY-MM, or YYYY-MM-DD..YYYY-MM-DD (default: 30d, supports --sort <key> and --plain), or report [range] [--format html|json|md] [--open]"
                    .to_owned(),
            ),
            required: false,
        }],
        inline_trigger: None,
    }
}

async fn handle_command_invoke<L: ReportLauncher>(
    params: Value,
    config: &PluginConfig,
    launcher: &L,
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;

    if invoke.name != "stats" {
        return Err(RpcError::invalid_params(format!(
            "unknown command: {}",
            invoke.name
        )));
    }

    let parsed = parse_command_args(&invoke.args).map_err(RpcError::invalid_params)?;
    let db_path = resolve_db_path(config.db_path.as_deref())
        .ok_or_else(|| RpcError::internal_error("could not resolve stats database path"))?;
    let now = jiff::ZonedDateTime::now();
    let range = parsed.range();
    let report = query_stats_report_in_tz(&db_path, range, &now).map_err(|err| {
        RpcError::internal_error(format!(
            "failed to query stats database {}: {err}",
            db_path.display()
        ))
    })?;

    match parsed {
        ParsedStatsCommand::View { range, plain, sort } => {
            let content = format_usage_markdown(range, &report.usage);
            let description = format!("Usage summary ({})", range.label());
            let view = if plain {
                None
            } else {
                let render_ctx = RenderContext::from_value(invoke.context.render.as_ref());
                let stats_view = build_stats_view(
                    range,
                    &report,
                    invoke.context.session_context.as_ref(),
                    &render_ctx,
                    sort,
                );
                Some(serde_json::to_value(&stats_view).map_err(|err| {
                    RpcError::internal_error(format!("failed to serialize stats view: {err}"))
                })?)
            };

            Ok(PluginCommandOutput {
                content,
                description: Some(description),
                mode: PluginCommandOutputMode::Markdown,
                view,
                manifest: None,
                context_tags: Vec::new(),
            })
        }

        ParsedStatsCommand::Report {
            range,
            format,
            open,
        } => {
            let now_ms = now.timestamp().as_millisecond();
            let rendered = match format {
                ReportFormat::Html => render_html_report(range, &report, now_ms),
                ReportFormat::Json => render_json_report(range, &report, now_ms),
                ReportFormat::Markdown => format_full_markdown(range, &report, now_ms),
            };
            let report_dir = resolve_report_dir(config.report_dir.as_deref()).ok_or_else(|| {
                RpcError::internal_error("could not resolve stats report directory")
            })?;
            let filename = report_filename(range, format, now_ms);
            let format_name = format.display_name();
            let abs_path =
                write_report_file(&report_dir, &filename, rendered.as_bytes()).map_err(|err| {
                    RpcError::internal_error(format!(
                        "failed to write {format_name} report in {}: {err}",
                        report_dir.display()
                    ))
                })?;

            let file_uri = file_uri_from_path(&abs_path);
            let range_label = range.label();
            let mut content = format!(
                "{format_name} analytics report ({range_label}) written to:\n\n{file_uri}\n"
            );

            if open {
                match launcher.open(&abs_path).await {
                    Ok(()) => {
                        content.push_str("\nOpened in default browser.\n");
                    }
                    Err(err) => {
                        _ = writeln!(
                            content,
                            "\nWarning: failed to open report automatically ({err}). Open the link above in a browser."
                        );
                    }
                }
            }

            Ok(PluginCommandOutput {
                content,
                description: Some(format!("{format_name} analytics report ({range_label})")),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            })
        }
    }
}

fn parse_command_args(raw: &str) -> std::result::Result<ParsedStatsCommand, String> {
    let mut tokens = raw.split_whitespace().peekable();

    if tokens
        .peek()
        .is_some_and(|token| token.eq_ignore_ascii_case("report"))
    {
        _ = tokens.next();
        let mut range: Option<StatsRange> = None;
        let mut format: Option<ReportFormat> = None;
        let mut open = false;

        while let Some(token) = tokens.next() {
            if token.eq_ignore_ascii_case("--open") {
                open = true;
                continue;
            }
            if token.eq_ignore_ascii_case("--plain") {
                return Err("--plain is not supported with /stats report".to_owned());
            }
            if matches_flag(token, "--sort") {
                return Err("--sort is not supported with /stats report".to_owned());
            }
            if let Some(value) = extract_flag_value(
                token,
                &mut tokens,
                "--format",
                "--format requires a value: html, json, or md",
            )? {
                if format.is_some() {
                    return Err("--format may only be specified once".to_owned());
                }
                format = Some(ReportFormat::parse(value)?);
                continue;
            }
            if range.is_some() {
                return Err(format!(
                    "unexpected extra argument {token:?}: expected at most one range and optional --format / --open"
                ));
            }
            range = Some(StatsRange::parse(token)?);
        }

        let format = format.unwrap_or(ReportFormat::Html);
        if open && format != ReportFormat::Html {
            return Err("--open is only supported with HTML reports (--format html)".to_owned());
        }

        return Ok(ParsedStatsCommand::Report {
            range: range.unwrap_or(StatsRange::Month),
            format,
            open,
        });
    }

    let mut range: Option<StatsRange> = None;
    let mut plain = false;
    let mut sort: Option<StatsSort> = None;

    while let Some(token) = tokens.next() {
        if token.eq_ignore_ascii_case("--plain") {
            plain = true;
            continue;
        }
        if let Some(value) = extract_flag_value(
            token,
            &mut tokens,
            "--sort",
            "--sort requires a column key (for example: cost, turns, name)",
        )? {
            if sort.is_some() {
                return Err("--sort may only be specified once".to_owned());
            }
            sort = Some(StatsSort::parse(value)?);
            continue;
        }
        if token.eq_ignore_ascii_case("--open") {
            return Err("--open is only supported with /stats report".to_owned());
        }
        if matches_flag(token, "--format") {
            return Err("--format is only supported with /stats report".to_owned());
        }
        if token.eq_ignore_ascii_case("report") {
            return Err(
                "report must be the first argument (for example: /stats report 30d --open)"
                    .to_owned(),
            );
        }
        if range.is_some() {
            return Err(format!(
                "unexpected extra argument {token:?}: expected at most one range and optional --sort / --plain"
            ));
        }
        range = Some(StatsRange::parse(token)?);
    }

    Ok(ParsedStatsCommand::View {
        range: range.unwrap_or(StatsRange::Month),
        plain,
        sort,
    })
}

fn matches_flag(token: &str, flag_name: &str) -> bool {
    token.eq_ignore_ascii_case(flag_name)
        || token
            .split_once('=')
            .is_some_and(|(flag, _)| flag.eq_ignore_ascii_case(flag_name))
}

fn extract_flag_value<'a>(
    token: &'a str,
    tokens: &mut impl Iterator<Item = &'a str>,
    flag_name: &str,
    missing_err: &str,
) -> std::result::Result<Option<&'a str>, String> {
    if token.eq_ignore_ascii_case(flag_name) {
        let value = tokens.next().ok_or_else(|| missing_err.to_owned())?;
        return Ok(Some(value));
    }
    if let Some((flag, value)) = token.split_once('=')
        && flag.eq_ignore_ascii_case(flag_name)
    {
        return Ok(Some(value));
    }
    Ok(None)
}

fn handle_hook_invoke(
    params: Value,
    config_db_path: Option<&Path>,
    store: &mut Option<StatsStore>,
    now_ms: i64,
) -> std::result::Result<Value, RpcError> {
    let input: HookInput = parse_params("hook/invoke", params)?;

    match input.event {
        HookEvent::TurnEnd => {
            let db = get_or_open_store(config_db_path, store)?;
            let usage = input.usage.unwrap_or_default();
            let event = UsageEvent {
                ts_ms: now_ms,
                session_id: input.session_id,
                provider: input.provider.unwrap_or_else(|| "unknown".to_owned()),
                model: input.model.unwrap_or_else(|| "unknown".to_owned()),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                cost_micros: usage.cost_usd.and_then(usd_to_micros),
                duration_ms: input
                    .duration_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                ttft_ms: input
                    .ttft_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                is_error: input.is_error.unwrap_or(false),
                project_root: derive_project_root(&input.cwd),
                is_subagent: input.is_subagent.unwrap_or(false),
                agent_profile: input
                    .agent_profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
            };
            db.record_usage(&event).map_err(|err| {
                RpcError::internal_error(format!("failed to record usage event: {err}"))
            })?;
        }

        HookEvent::PostToolUse => {
            let db = get_or_open_store(config_db_path, store)?;
            let event = ToolEvent {
                ts_ms: now_ms,
                session_id: input.session_id,
                tool_name: input.tool_name.unwrap_or_else(|| "unknown".to_owned()),
                is_error: input.tool_is_error.unwrap_or(false),
                duration_ms: input
                    .duration_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                output_bytes: input
                    .tool_output
                    .as_deref()
                    .map(|out| i64::try_from(out.len()).unwrap_or(i64::MAX)),
            };
            db.record_tool_event(&event).map_err(|err| {
                RpcError::internal_error(format!("failed to record tool event: {err}"))
            })?;
        }

        _ => {}
    }

    Ok(json!({}))
}

fn handle_stats_summary(
    params: Value,
    config: &PluginConfig,
    now: &jiff::ZonedDateTime,
) -> std::result::Result<StatsSummaryResult, RpcError> {
    let parsed: StatsSummaryParams = parse_optional_params(METHOD_STATS_SUMMARY, params)?;
    let db_path = resolve_db_path(config.db_path.as_deref())
        .ok_or_else(|| RpcError::internal_error("could not resolve stats database path"))?;
    query_stats_summary(&db_path, &parsed, now).map_err(|err| {
        RpcError::internal_error(format!(
            "failed to query stats summary from {}: {err}",
            db_path.display()
        ))
    })
}

fn get_or_open_store<'a>(
    config_db_path: Option<&Path>,
    store: &'a mut Option<StatsStore>,
) -> std::result::Result<&'a StatsStore, RpcError> {
    if store.is_none() {
        let db_path = resolve_db_path(config_db_path)
            .ok_or_else(|| RpcError::internal_error("could not resolve stats database path"))?;
        let opened = StatsStore::open(&db_path).map_err(|err| {
            RpcError::internal_error(format!(
                "failed to open stats database {}: {err}",
                db_path.display()
            ))
        })?;
        *store = Some(opened);
    }
    Ok(store.as_ref().expect("store was just initialized"))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "converting non-negative finite USD f64 to microdollars saturates at i64::MAX"
)]
fn usd_to_micros(usd: f64) -> Option<i64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let rounded = (usd * 1_000_000.0).round();
    if rounded >= i64::MAX as f64 {
        Some(i64::MAX)
    } else {
        Some(rounded as i64)
    }
}

fn derive_project_root(cwd: &Path) -> Option<String> {
    if cwd.as_os_str().is_empty() {
        return None;
    }
    let normalized = ox_sys::fs::canonicalize_best_effort(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let root = normalized
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&normalized);
    Some(root.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests;
