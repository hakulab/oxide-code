use ox_core::agent::Agent;
use ox_core::client::ReasoningEffort;
use ox_core::config::MODEL_SWITCHING_UNAVAILABLE_MESSAGE;
use ox_core::subagent::{ConfigModelResolver, ModelResolver as _};
use ratatui::backend::Backend;

use crate::app::{App, EFFORT_SWITCH_NOTICE_KEY, MODEL_NOTICE_TTL, MODEL_SWITCH_NOTICE_KEY};
use crate::notices::{Notice, NoticeSeverity};
use crate::runner::{LoopContext, ModelSwitchOutcome, RunnerHost};

pub(super) fn handle_switch_model<B, H>(ctx: &mut LoopContext<'_, B, H>, target: &str)
where
    B: Backend,
    H: RunnerHost<B>,
{
    if let Some(daemon_res) = ctx.host.switch_daemon_model(target) {
        match daemon_res {
            Ok(()) => {
                ctx.app.set_daemon_model(target.to_owned());
                ctx.host.sync_context_metadata(ctx.app);
                upsert_model_notice(
                    ctx.app,
                    MODEL_SWITCH_NOTICE_KEY,
                    NoticeSeverity::Info,
                    format!("Model: {target}"),
                );
            }
            Err(err) => {
                upsert_model_notice(
                    ctx.app,
                    MODEL_SWITCH_NOTICE_KEY,
                    NoticeSeverity::Error,
                    format!("Failed to switch model: {err}"),
                );
            }
        }
        return;
    }

    let current_effort = ctx.app.reasoning_effort();
    match ctx.host.switch_model(target, current_effort) {
        Ok(outcome) => {
            let display = outcome.target.display_model().to_owned();
            let resolved_effort = outcome.target.reasoning_effort;
            let persist_value = outcome.active_model_key.clone();
            ctx.app
                .apply_model_switch(&outcome.target, outcome.active_model_key);
            ctx.host.sync_context_metadata(ctx.app);
            let (severity, message) =
                format_model_switch_notice(&display, outcome.requested_effort, resolved_effort);
            ctx.app.notify_session_only_switch(
                MODEL_SWITCH_NOTICE_KEY,
                severity,
                message,
                persist_value.as_deref().map(|key| ("default_model", key)),
                None,
            );
        }
        Err(err) => {
            upsert_model_notice(
                ctx.app,
                MODEL_SWITCH_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to switch model: {err}"),
            );
        }
    }
}

fn format_model_switch_notice(
    model_display: &str,
    requested_effort: Option<ReasoningEffort>,
    resolved_effort: Option<ReasoningEffort>,
) -> (NoticeSeverity, String) {
    match (requested_effort, resolved_effort) {
        (Some(req), Some(actual)) if actual != req => (
            NoticeSeverity::Warn,
            format!("Model: {model_display} (effort clamped {req} -> {actual})"),
        ),
        (Some(req), None) => (
            NoticeSeverity::Warn,
            format!("Model: {model_display} (effort {req} unsupported, cleared)"),
        ),
        (_, Some(actual)) => (
            NoticeSeverity::Info,
            format!("Model: {model_display} (effort: {actual})"),
        ),
        (None, None) => (NoticeSeverity::Info, format!("Model: {model_display}")),
    }
}

fn upsert_model_notice(
    app: &mut App,
    key: &'static str,
    severity: NoticeSeverity,
    message: String,
) {
    app.upsert_notice(Notice::new(key, severity, message).queued_for(MODEL_NOTICE_TTL));
}

pub(in crate::runner) fn switch_agent_model(
    agent: &mut Agent,
    resolver: Option<&ConfigModelResolver>,
    target: &str,
    current_effort: Option<ReasoningEffort>,
) -> std::result::Result<ModelSwitchOutcome, String> {
    let Some(resolver) = resolver else {
        return Err(MODEL_SWITCHING_UNAVAILABLE_MESSAGE.to_owned());
    };
    let requested_effort = current_effort.or_else(|| resolver.configured_reasoning_effort(target));
    let switched = resolver
        .resolve(None, Some(target), current_effort)
        .map_err(|err| err.to_string())?;
    let active_model_key = resolver
        .models()
        .contains_key(target)
        .then(|| target.to_owned());
    let catalog_model = resolver.catalog_model_for(active_model_key.as_deref(), &switched.model);
    resolver.set_default_target_with_key(switched.clone(), active_model_key.clone());
    agent.apply_model_target(&switched, catalog_model);
    Ok(ModelSwitchOutcome {
        target: switched,
        active_model_key,
        requested_effort,
    })
}

pub(super) fn handle_set_reasoning_effort<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    requested: ReasoningEffort,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let clamped = ctx
        .host
        .set_reasoning_effort(requested, ctx.app.active_model_key());
    ctx.app.set_reasoning_effort(clamped);
    let display = ctx.app.model_display_name().to_owned();
    let (severity, message) = format_effort_switch_notice(&display, requested, clamped);
    let persist = clamped
        .zip(ctx.app.active_model_key())
        .map(|(level, key)| (format!("models.{key}.reasoning_effort"), level.to_string()));
    ctx.app.notify_session_only_switch(
        EFFORT_SWITCH_NOTICE_KEY,
        severity,
        message,
        persist
            .as_ref()
            .map(|(key, value)| (key.as_str(), value.as_str())),
        None,
    );
}

fn format_effort_switch_notice(
    model_display: &str,
    requested: ReasoningEffort,
    clamped: Option<ReasoningEffort>,
) -> (NoticeSeverity, String) {
    match clamped {
        Some(actual) if actual == requested => (NoticeSeverity::Info, format!("Effort: {actual}")),
        Some(actual) => (
            NoticeSeverity::Warn,
            format!("Effort: {actual} (clamped from {requested} for {model_display})"),
        ),
        None => (
            NoticeSeverity::Warn,
            format!("Effort: unsupported by {model_display} (clamped from {requested})"),
        ),
    }
}

pub(in crate::runner) fn set_agent_reasoning_effort(
    agent: &mut Agent,
    resolver: Option<&ConfigModelResolver>,
    active_model_key: Option<&str>,
    requested: ReasoningEffort,
) -> Option<ReasoningEffort> {
    let entry = match resolver {
        Some(resolver) => resolver.catalog_model_for(active_model_key, &agent.config().model),
        None => crate::app::builtin_catalog().get(&agent.config().model),
    };
    let clamped = entry.map_or(Some(requested), |model| {
        model.clamp_reasoning_effort(requested)
    });
    agent.set_reasoning_effort(clamped);
    clamped
}
