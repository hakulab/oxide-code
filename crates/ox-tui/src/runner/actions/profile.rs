use std::sync::Arc;

use ox_core::agent::Agent;
use ox_core::config::lookup_profile;
use ox_core::prompt::prompt_prefix_cache_invalidated;
use ox_core::subagent::{ConfigModelResolver, filter_tool_registry};
use ox_core::tools::ToolRegistry;
use ox_protocol::prompt::render_template;
use ratatui::backend::Backend;

use super::model::upsert_model_notice;
use crate::app::{
    PROFILE_SWITCH_BUSY_MESSAGE, PROFILE_SWITCH_DAEMON_UNAVAILABLE_MESSAGE,
    PROFILE_SWITCH_NOTICE_KEY, PROFILE_SWITCH_UNAVAILABLE_MESSAGE,
};
use crate::notices::NoticeSeverity;
use crate::runner::{LoopContext, PluginReloader, ProfileSwitchOutcome, RunnerHost};

pub(super) async fn handle_switch_profile<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    target: Option<&str>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    if ctx.app.is_busy() || ctx.state.active_turn.stream.is_some() {
        upsert_model_notice(
            ctx.app,
            PROFILE_SWITCH_NOTICE_KEY,
            NoticeSeverity::Warn,
            PROFILE_SWITCH_BUSY_MESSAGE.to_owned(),
        );
        return;
    }

    if ctx.host.is_daemon_mode() {
        upsert_model_notice(
            ctx.app,
            PROFILE_SWITCH_NOTICE_KEY,
            NoticeSeverity::Warn,
            PROFILE_SWITCH_DAEMON_UNAVAILABLE_MESSAGE.to_owned(),
        );
        return;
    }

    let has_history = !ctx.app.messages().is_empty();
    match ctx.host.switch_profile(target, has_history).await {
        Ok(outcome) => {
            let label = outcome
                .profile_name
                .as_deref()
                .unwrap_or("none (base config)")
                .to_owned();
            let model_display = outcome.target.display_model().to_owned();
            ctx.app
                .apply_model_switch(&outcome.target, outcome.active_model_key);
            ctx.app.set_active_profile(outcome.profile_name);
            ctx.host.sync_context_metadata(ctx.app);

            let (severity, message) = if outcome.cache_invalidated {
                (
                    NoticeSeverity::Warn,
                    format!(
                        "Profile: {label} ({model_display}) - prompt-prefix cache invalidated (system prompt or tools changed)"
                    ),
                )
            } else {
                (
                    NoticeSeverity::Info,
                    format!("Profile: {label} ({model_display})"),
                )
            };
            upsert_model_notice(ctx.app, PROFILE_SWITCH_NOTICE_KEY, severity, message);
        }

        Err(err) => {
            upsert_model_notice(
                ctx.app,
                PROFILE_SWITCH_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to switch profile: {err}"),
            );
        }
    }
}

/// Switches `agent` to `profile_name` (`None` clears back to base config), delegating workspace
/// plugin / prompt rewiring to `reloader` when provided and falling back to direct `Agent` updates
/// against `base_tools` otherwise.
pub(in crate::runner) async fn switch_agent_profile(
    agent: &mut Agent,
    base_tools: &Arc<ToolRegistry>,
    resolver: Option<&ConfigModelResolver>,
    reloader: Option<&dyn PluginReloader>,
    profile_name: Option<&str>,
    has_history: bool,
) -> std::result::Result<ProfileSwitchOutcome, String> {
    let Some(resolver) = resolver else {
        return Err(PROFILE_SWITCH_UNAVAILABLE_MESSAGE.to_owned());
    };

    let selected = match profile_name {
        None => None,
        Some(raw) => {
            let (name, profile) = lookup_profile(resolver.profiles(), raw, "profile")?;
            Some((name.to_owned(), profile.clone()))
        }
    };

    let profile_ref = selected.as_ref().map(|(_, profile)| profile);
    let (target, active_model_key) = resolver
        .resolve_for_profile_switch(profile_ref)
        .map_err(|err| err.to_string())?;

    let before_system = agent.config().system.clone();
    let (before_tools, _) = agent.active_tool_specs();

    resolver.set_active_profile_model_roles(
        profile_ref
            .map(|profile| profile.model_roles.clone())
            .unwrap_or_default(),
    );
    resolver.set_default_target(target.clone(), active_model_key.clone());
    agent.apply_model_target(&target);

    let canonical_name = selected.as_ref().map(|(name, _)| name.clone());
    agent.set_agent_profile(canonical_name.clone());
    agent.set_pinned_context(
        profile_ref
            .map(|profile| profile.skills.clone())
            .unwrap_or_default(),
    );
    agent.set_max_turns(profile_ref.and_then(|profile| profile.max_turns));

    let rewired = match reloader {
        Some(reloader) => {
            reloader
                .rewire_for_profile(agent, canonical_name.as_deref(), profile_ref)
                .await?
        }
        None => false,
    };

    if !rewired {
        let next_tools = match profile_ref {
            Some(profile) if profile.tools.is_some() || profile.read_only => Arc::new(
                filter_tool_registry(base_tools, profile.tools.as_deref(), profile.read_only),
            ),
            _ => Arc::clone(base_tools),
        };
        agent.set_tools(next_tools);

        let rendered = profile_ref
            .and_then(|profile| profile.system_prompt.as_deref())
            .map(|body| {
                let cwd = agent.workdir().to_string_lossy();
                render_template(body, &[("cwd", cwd.as_ref()), ("model", &target.model)])
            });
        agent.set_system_prompt(rendered, None, None);
    }

    let after_system = agent.config().system.clone();
    let (after_tools, _) = agent.active_tool_specs();
    let cache_invalidated = prompt_prefix_cache_invalidated(
        has_history,
        before_system.as_deref(),
        after_system.as_deref(),
        &before_tools,
        &after_tools,
    );

    Ok(ProfileSwitchOutcome {
        profile_name: canonical_name,
        target,
        active_model_key,
        cache_invalidated,
    })
}
