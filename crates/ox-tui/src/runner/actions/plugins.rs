use std::path::PathBuf;

use ox_core::client::resolve_auth_provider;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    AuthLoginParams, PluginClient, PluginCommandOutputMode, PluginError, PromptSectionsParams,
    RPC_METHOD_NOT_FOUND,
};
use ox_core::prompt::PromptSection;
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::turns::start_agent_turn;
use crate::app::{App, BUSY_COMMAND_NOTICE_KEY, PluginLoadKind};
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::plugin_view_types::CachedPluginView;
use crate::runner::state::AuthLoginOutcome;
use crate::runner::{
    ActiveBackgroundOp, ActivePluginLoad, ActiveTurn, BackgroundEvent, LoopContext,
    PluginCommandOutcome, PluginLoadOutcome, PluginReloadOutcome, PreparedPluginPayload,
    RunnerHost, ServiceRestartOutcome, ServiceRestartTaskOutcome, SinglePluginPayload,
    SinglePluginReloadOutcome, SinglePluginTaskOutcome, reload_plugins_in_place,
};

pub(super) fn handle_invoke_plugin_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    plugin: String,
    command: String,
    args: String,
) {
    spawn_plugin_command(
        ctx.app,
        &ctx.state.background_tx,
        plugin,
        command,
        args,
        ctx.state.terminal_size,
    );
}

pub(in crate::runner) fn spawn_plugin_command(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
) {
    spawn_plugin_command_inner(app, tx, plugin, command, args, viewport, None);
}

pub(in crate::runner) fn spawn_plugin_view_resize_refresh(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: u64,
) {
    spawn_plugin_command_inner(
        app,
        tx,
        plugin,
        command,
        args,
        viewport,
        Some(resize_generation),
    );
}

fn spawn_plugin_command_inner(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: Option<u64>,
) {
    let Some(client) = app.plugin_by_name(&plugin) else {
        if let Some(expected_generation) = resize_generation {
            app.clear_plugin_view_resize_request(&plugin, &command, expected_generation);
        } else {
            app.push_system_message(format!("plugin `{plugin}` is not available"));
        }
        return;
    };
    let cmd_ctx = app.plugin_command_context(Some(viewport));
    let trusted = app.workspace_trusted();
    let prompt_params = PromptSectionsParams {
        cwd: app.cwd().map(PathBuf::from),
        trusted,
    };
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = client
            .invoke_command(&command, &args, &cmd_ctx, trusted)
            .await;
        let refreshed_prompt_sections = match &result {
            Ok(output) if output.manifest.is_some() => {
                fetch_refreshed_prompt_sections(&client, &plugin, &prompt_params).await
            }
            _ => None,
        };
        let parsed_view = match &result {
            Ok(output) => {
                output
                    .view
                    .clone()
                    .and_then(|raw| match CachedPluginView::from_value(raw) {
                        Ok(view) => Some(view),
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin,
                                command = %command,
                                error = %format_args!("{err:#}"),
                                "ignoring malformed plugin view payload"
                            );
                            None
                        }
                    })
            }
            Err(_) => None,
        };
        _ = tx.send(BackgroundEvent::PluginCommand(Box::new(
            PluginCommandOutcome {
                plugin,
                command,
                args,
                viewport,
                resize_generation,
                parsed_view,
                refreshed_prompt_sections,
                result,
            },
        )));
    });
}

pub(in crate::runner) fn apply_plugin_command_outcome<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    outcome: PluginCommandOutcome,
    active_turn: &mut ActiveTurn,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
) -> bool {
    if let Some(expected_generation) = outcome.resize_generation {
        if outcome.result.is_ok()
            && let Some(view) = outcome.parsed_view
        {
            return app.apply_plugin_view_resize(
                &outcome.plugin,
                &outcome.command,
                view,
                outcome.args,
                outcome.viewport,
                expected_generation,
            );
        }
        app.clear_plugin_view_resize_request(
            &outcome.plugin,
            &outcome.command,
            expected_generation,
        );
        return false;
    }

    match outcome.result {
        Ok(output) => {
            if output.manifest.is_some() {
                host.apply_service_restart(&outcome.plugin, outcome.refreshed_prompt_sections);
                app.refresh_plugin_after_service_restart(&outcome.plugin, "");
                host.sync_context_metadata(app);
            }
            if let Some(view) = outcome.parsed_view
                && !view.tabs.is_empty()
            {
                app.open_plugin_view(
                    outcome.plugin,
                    outcome.command,
                    view,
                    outcome.args,
                    outcome.viewport,
                );
                return true;
            }
            match output.mode {
                PluginCommandOutputMode::Markdown => app.open_overlay(Overlay::info(
                    format!(
                        "{}{}:{}",
                        app.command_prefix(),
                        outcome.plugin,
                        outcome.command
                    ),
                    output.content,
                    false,
                )),

                PluginCommandOutputMode::System => app.push_system_message(output.content),

                PluginCommandOutputMode::Prompt => {
                    if app.root_session().is_read_only() {
                        app.push_notice(
                            BUSY_COMMAND_NOTICE_KEY,
                            NoticeSeverity::Warn,
                            "Session is attached in read-only observer mode.",
                        );
                    } else if app.root_is_busy() {
                        app.push_notice(
                            BUSY_COMMAND_NOTICE_KEY,
                            NoticeSeverity::Warn,
                            "Cannot submit plugin prompt while the agent is busy.",
                        );
                    } else if app.is_loading_plugins() {
                        app.queue_pending_submit(
                            vec![ContentBlock::Text {
                                text: output.content,
                            }],
                            Vec::new(),
                            None,
                        );
                    } else {
                        active_idle_compact.cancel_and_clear();
                        let messages = app.submit_user_message(output.content, Vec::new());
                        start_agent_turn(app, messages, active_turn, host);
                    }
                }
            }
        }

        Err(err) => {
            app.push_system_message(format!(
                "plugin `{}` command `/{}` failed: {err}",
                outcome.plugin, outcome.command
            ));
        }
    }
    false
}

pub(super) fn handle_reload_plugins<B, H>(ctx: &mut LoopContext<'_, B, H>)
where
    B: Backend,
    H: RunnerHost<B>,
{
    _ = spawn_plugin_load(
        ctx.app,
        ctx.host,
        &ctx.state.background_tx,
        &mut ctx.state.active_plugin_load,
        PluginLoadKind::Reload,
    );
}

pub(in crate::runner) fn spawn_plugin_load<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    active_plugin_load: &mut ActivePluginLoad,
    kind: PluginLoadKind,
) -> bool
where
    B: Backend,
    H: RunnerHost<B>,
{
    if let Some(active) = app.plugin_load_kind() {
        if kind == PluginLoadKind::Reload {
            let msg = match active {
                PluginLoadKind::Startup => "Plugins are still loading.",
                PluginLoadKind::Reload => "Plugin reload is already in progress.",
            };
            app.push_system_message(msg);
        }
        return false;
    }
    if kind == PluginLoadKind::Reload && app.has_active_single_restarts() {
        app.push_system_message("A plugin or service restart is already in progress.");
        return false;
    }

    let reloader = host.plugin_reloader();
    if kind == PluginLoadKind::Startup && reloader.is_none() {
        return false;
    }

    app.begin_plugin_load(kind);
    let tx = tx.clone();
    let reload_config = kind == PluginLoadKind::Reload;
    let handle = if let Some(reloader) = reloader {
        tokio::spawn(async move {
            let prepared = reloader.prepare(reload_config).await;
            _ = tx.send(BackgroundEvent::PluginLoad(PluginLoadOutcome {
                kind,
                payload: PreparedPluginPayload::Prepared(prepared),
            }));
        })
    } else {
        let current_plugins = app.plugins().to_vec();
        tokio::spawn(async move {
            let outcome = reload_plugins_in_place(current_plugins).await;
            _ = tx.send(BackgroundEvent::PluginLoad(PluginLoadOutcome {
                kind,
                payload: PreparedPluginPayload::InPlace(outcome),
            }));
        })
    };
    active_plugin_load.set(handle);
    true
}

pub(in crate::runner) fn apply_plugin_load_outcome<B, H>(
    app: &mut App,
    outcome: PluginLoadOutcome,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let pending_submit = app.finish_plugin_load();
    match outcome.payload {
        PreparedPluginPayload::Prepared(Ok(prepared)) => {
            let reload_outcome = host.apply_prepared_plugins(prepared);
            apply_plugin_load_result(app, reload_outcome, outcome.kind);
            host.sync_context_metadata(app);
        }

        PreparedPluginPayload::Prepared(Err(err)) => {
            let verb = match outcome.kind {
                PluginLoadKind::Startup => "load",
                PluginLoadKind::Reload => "reload",
            };
            app.push_system_message(format!("failed to {verb} plugins: {err:#}"));
        }

        PreparedPluginPayload::InPlace(reload_outcome) => {
            apply_plugin_load_result(app, reload_outcome, outcome.kind);
            host.sync_context_metadata(app);
        }
    }
    reconcile_session_mode_after_plugin_load(app, host, outcome.kind);

    if let Some(pending) = pending_submit
        && !app.is_busy()
    {
        let messages = app.submit_user_blocks_with_display(
            pending.content,
            pending.loaded_skills,
            pending.display_content,
        );
        start_agent_turn(app, messages, active_turn, host);
    }
}

pub(in crate::runner) fn reconcile_session_mode_after_plugin_load<B, H>(
    app: &mut App,
    host: &mut H,
    kind: PluginLoadKind,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let has_classifier = app.has_permission_classifier();
    let requested_auto = kind == PluginLoadKind::Startup && app.take_pending_auto_mode();
    if kind == PluginLoadKind::Startup && !app.user_selected_session_mode() {
        if has_classifier && app.session_mode() == SessionMode::Manual {
            host.set_session_mode(SessionMode::Auto);
            app.set_session_mode_silent(SessionMode::Auto);
        } else if requested_auto && !has_classifier {
            app.notify_auto_mode_requires_classifier();
        }
    } else if !has_classifier && app.session_mode() == SessionMode::Auto {
        host.set_session_mode(SessionMode::Manual);
        app.set_session_mode_silent(SessionMode::Manual);
    }
}

#[cfg(test)]
pub(in crate::runner) fn apply_plugin_reload_outcome(app: &mut App, outcome: PluginReloadOutcome) {
    apply_plugin_load_result(app, outcome, PluginLoadKind::Reload);
}

fn apply_plugin_load_result(app: &mut App, outcome: PluginReloadOutcome, kind: PluginLoadKind) {
    app.replace_plugins(outcome.plugins);

    let reloaded = app.plugins().iter().filter(|p| !p.is_unavailable()).count();
    let failed = outcome.failed;
    for (name, err) in &failed {
        app.mark_plugin_unavailable_with_reason(name.clone(), err);
    }

    match kind {
        PluginLoadKind::Startup => {
            if !failed.is_empty() {
                let details = failed
                    .iter()
                    .map(|(name, err)| format!("{name}: {err}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                let noun = crate::pluralize(failed.len(), "plugin", "plugins");
                app.push_system_message(format!(
                    "Failed to load {} {noun} ({details}). Run `{}plugin reload` to retry.",
                    failed.len(),
                    app.command_prefix()
                ));
            }
        }

        PluginLoadKind::Reload => {
            if reloaded == 0 && failed.is_empty() {
                app.push_system_message("No plugins configured to reload.");
            } else if failed.is_empty() {
                let noun = crate::pluralize(reloaded, "plugin", "plugins");
                app.push_system_message(format!("Reloaded {reloaded} {noun}."));
            } else {
                let details = failed
                    .iter()
                    .map(|(name, err)| format!("{name}: {err}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                let noun = crate::pluralize(reloaded, "plugin", "plugins");
                let failed_count = failed.len();
                app.push_system_message(format!(
                    "Reloaded {reloaded} {noun}, {failed_count} failed ({details})."
                ));
            }
        }
    }
}

pub(super) fn handle_reload_plugin<B, H>(ctx: &mut LoopContext<'_, B, H>, name: String)
where
    B: Backend,
    H: RunnerHost<B>,
{
    spawn_single_plugin_reload(ctx.app, ctx.host, &ctx.state.background_tx, name);
}

pub(in crate::runner) fn spawn_single_plugin_reload<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    target: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    if app.is_loading_plugins() {
        app.push_system_message("Plugins are currently loading.");
        return;
    }
    if app.is_reloading_plugin(&target) || app.has_restarting_service_for_plugin(&target) {
        return;
    }

    let reloader = host.plugin_reloader();
    let existing = app.plugin_by_name(&target);
    if reloader.is_none() && existing.is_none() {
        app.push_system_message(format!("Plugin `{target}` is not available to restart."));
        return;
    }

    app.begin_single_plugin_reload(target.clone());
    let tx = tx.clone();
    if let Some(reloader) = reloader {
        tokio::spawn(async move {
            let prepared = reloader.prepare_one(&target).await;
            _ = tx.send(BackgroundEvent::SinglePluginTask(SinglePluginTaskOutcome {
                target,
                payload: SinglePluginPayload::Prepared(prepared),
            }));
        });
    } else if let Some(client) = existing {
        tokio::spawn(async move {
            let result = client
                .reload()
                .await
                .map(|()| client)
                .map_err(|err| err.to_string());
            _ = tx.send(BackgroundEvent::SinglePluginTask(SinglePluginTaskOutcome {
                target,
                payload: SinglePluginPayload::InPlace(result),
            }));
        });
    }
}

pub(in crate::runner) fn apply_single_plugin_task_outcome<B, H>(
    app: &mut App,
    outcome: SinglePluginTaskOutcome,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    match outcome.payload {
        SinglePluginPayload::Prepared(Ok(prepared)) => {
            match host.apply_prepared_single_plugin(&outcome.target, prepared) {
                SinglePluginReloadOutcome::Single { client, error } => {
                    app.apply_single_plugin_reload(
                        &outcome.target,
                        client,
                        error.as_deref(),
                        false,
                    );
                }
                SinglePluginReloadOutcome::Full(full) => {
                    apply_plugin_load_result(app, full, PluginLoadKind::Reload);
                }
            }
        }

        SinglePluginPayload::Prepared(Err(err)) => {
            app.fail_single_plugin_prepare(&outcome.target, &format!("{err:#}"));
            return;
        }

        SinglePluginPayload::InPlace(result) => match result {
            Ok(client) => {
                app.apply_single_plugin_reload(&outcome.target, Some(client), None, true);
            }
            Err(err) => {
                app.apply_single_plugin_reload(&outcome.target, None, Some(&err), true);
            }
        },
    }
    host.sync_context_metadata(app);
    reconcile_session_mode_after_plugin_load(app, host, PluginLoadKind::Reload);
}

pub(super) fn handle_restart_plugin_service<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    plugin: String,
    service: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    spawn_service_restart(ctx.app, ctx.host, &ctx.state.background_tx, plugin, service);
}

pub(in crate::runner) fn spawn_service_restart<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    service: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    if app.is_loading_plugins() {
        app.push_system_message("Plugins are currently loading.");
        return;
    }
    if app.is_reloading_plugin(&plugin) || app.is_restarting_service(&plugin, &service) {
        return;
    }

    let Some(client) = app.plugin_by_name(&plugin) else {
        spawn_single_plugin_reload(app, host, tx, plugin);
        return;
    };
    if !client.negotiated_protocol().capabilities.service_restart {
        spawn_single_plugin_reload(app, host, tx, plugin);
        return;
    }

    let prompt_params = PromptSectionsParams {
        cwd: app.cwd().map(PathBuf::from),
        trusted: app.workspace_trusted(),
    };
    app.begin_service_restart(plugin.clone(), service.clone());
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match client.restart_service(&service).await {
            Ok(_) => {
                let refreshed_sections =
                    fetch_refreshed_prompt_sections(&client, &plugin, &prompt_params).await;
                ServiceRestartOutcome::Completed(Ok(refreshed_sections))
            }
            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => ServiceRestartOutcome::FallbackToPluginReload,
            Err(err) => ServiceRestartOutcome::Completed(Err(err.to_string())),
        };
        _ = tx.send(BackgroundEvent::ServiceRestart(ServiceRestartTaskOutcome {
            plugin,
            service,
            outcome,
        }));
    });
}

async fn fetch_refreshed_prompt_sections(
    client: &PluginClient,
    plugin: &str,
    prompt_params: &PromptSectionsParams,
) -> Option<Vec<PromptSection>> {
    if !client
        .negotiated_protocol()
        .capabilities
        .dynamic_prompt_sections
    {
        return None;
    }
    match client.prompt_sections(prompt_params).await {
        Ok(sections) => Some(sections),
        Err(err) => {
            tracing::warn!(
                plugin = %plugin,
                error = %err,
                "failed to refresh dynamic plugin prompt sections"
            );
            None
        }
    }
}

pub(in crate::runner) fn apply_service_restart_outcome<B, H>(
    app: &mut App,
    outcome: ServiceRestartTaskOutcome,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    match outcome.outcome {
        ServiceRestartOutcome::FallbackToPluginReload => {
            app.finish_service_restart(&outcome.plugin, &outcome.service);
            spawn_single_plugin_reload(app, host, tx, outcome.plugin);
        }

        ServiceRestartOutcome::Completed(Ok(refreshed_sections)) => {
            host.apply_service_restart(&outcome.plugin, refreshed_sections);
            app.refresh_plugin_after_service_restart(&outcome.plugin, &outcome.service);
            host.sync_context_metadata(app);
        }

        ServiceRestartOutcome::Completed(Err(err)) => {
            app.finish_service_restart(&outcome.plugin, &outcome.service);
            app.push_system_message(format!(
                "Failed to restart service `{}` on plugin `{}`: {err}",
                outcome.service, outcome.plugin
            ));
        }
    }
}

const AUTH_LOGIN_NOTICE_KEY: &str = "auth.login";

pub(super) fn handle_auth_login<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    provider: Option<&str>,
    device: bool,
    no_browser: bool,
) {
    let Some(resolver) = ctx.app.model_resolver() else {
        let msg = if ctx.host.is_daemon_mode() {
            "Interactive /login is not yet supported in daemon mode; run `ox auth login` in another terminal."
        } else {
            "Provider authentication requires a configured config.toml with `[providers.<name>]`."
        };
        ctx.app.push_system_message(msg);
        return;
    };

    let preferred = resolver.active_provider_alias();
    let target = match resolve_auth_provider(resolver.providers(), preferred.as_deref(), provider) {
        Ok(target) => target,
        Err(err) => {
            ctx.app.push_system_message(format!("Login error: {err}"));
            return;
        }
    };

    let auth_registry = resolver.auth_registry().cloned();
    let client = auth_registry
        .as_ref()
        .and_then(|registry| registry.get(&target.plugin_name))
        .or_else(|| ctx.app.plugin_by_name(&target.plugin_name));
    let Some(client) = client else {
        ctx.app.push_system_message(format!(
            "Auth plugin `{}` is not running; check `/plugin` or run `ox auth login {}`.",
            target.plugin_name, target.provider_name
        ));
        return;
    };

    let (generation, cancel) = ctx.state.active_auth_login.start();
    ctx.app.begin_auth_login(target.plugin_name.clone());
    ctx.app.upsert_notice(Notice::new(
        AUTH_LOGIN_NOTICE_KEY,
        NoticeSeverity::Accent,
        format!(
            "Authenticating `{}`... Press Esc to cancel.",
            target.provider_name
        ),
    ));

    let params = AuthLoginParams {
        provider: Some(target.provider_name.clone()),
        account: target.account,
        method: device.then(|| "device".to_owned()),
        no_browser,
    };
    let tx = ctx.state.background_tx.clone();
    tokio::spawn(async move {
        let result = client.auth_login_cancellable(&params, Some(&cancel)).await;
        _ = tx.send(BackgroundEvent::AuthLogin(AuthLoginOutcome {
            generation,
            provider_name: target.provider_name,
            auth_registry,
            result,
        }));
    });
}

pub(super) fn handle_cancel_auth_login<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) {
    ctx.state.active_auth_login.cancel_and_clear();
    ctx.app.finish_auth_login();
    ctx.app.push_notice(
        AUTH_LOGIN_NOTICE_KEY,
        NoticeSeverity::Info,
        "Cancelled provider login.",
    );
}

pub(in crate::runner) fn apply_auth_login_outcome(
    app: &mut App,
    outcome: AuthLoginOutcome,
    active_auth_login: &mut ActiveBackgroundOp,
) {
    if !active_auth_login.take_if_matching(outcome.generation) {
        return;
    }
    app.finish_auth_login();
    match outcome.result {
        Ok(res) if res.authenticated => {
            if let Some(registry) = outcome.auth_registry {
                registry.invalidate();
            }
            let message = res
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || {
                        let account = res
                            .account_label
                            .as_deref()
                            .or(res.account_id.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        match account {
                            Some(account) => {
                                format!(
                                    "Authenticated provider `{}` ({account}).",
                                    outcome.provider_name
                                )
                            }
                            None => format!("Authenticated provider `{}`.", outcome.provider_name),
                        }
                    },
                    str::to_owned,
                );
            app.push_notice(AUTH_LOGIN_NOTICE_KEY, NoticeSeverity::Info, message.clone());
            app.push_system_message(message);
        }

        Ok(res) => {
            let detail = res
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("authentication did not complete");
            let message = format!(
                "Provider `{}` login did not complete: {detail}",
                outcome.provider_name
            );
            app.push_notice(AUTH_LOGIN_NOTICE_KEY, NoticeSeverity::Warn, message.clone());
            app.push_system_message(message);
        }

        Err(err) => {
            let message = format!("Provider `{}` login failed: {err}", outcome.provider_name);
            app.push_notice(
                AUTH_LOGIN_NOTICE_KEY,
                NoticeSeverity::Error,
                message.clone(),
            );
            app.push_system_message(message);
        }
    }
}
