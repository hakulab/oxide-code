//! Interactive TUI chat and ACP stdio server entrypoints.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};

use ox_core::agent::{Agent, AgentConfig};
use ox_core::hooks::HookRunner;
use ox_core::plugin::{HostCallback, PluginClient, PluginManager};
use ox_core::session::SessionStore;
use ox_core::state::StateStore;
use ox_core::tools::ToolContext;
use ox_core::trust::TrustDecision;
use ox_tui::{App, Keymap, resolve_tui_config};

use crate::ChatArgs;
use crate::runtime::{
    build_wire, resolve_default_config_path, resolve_provider, resolve_provider_with_default,
    resolve_reasoning_effort, resolve_theme, resolve_tui_preset, resolve_workdir,
};
use crate::sessions::{SessionMode, prepare_session, resolve_session_db_path};
use crate::workspace::{
    WorkspaceHostCallback, build_attachment_resolver, build_system_prompt, build_tool_registry,
    build_tools_and_plugins, collect_plugin_prompt_sections, discover_skills,
    make_system_refresher, resolve_workspace_trust, shutdown_plugins, spawn_plugins,
};

pub(crate) async fn run_acp(acp: ChatArgs) -> Result<()> {
    let default_workdir = resolve_workdir(acp.cwd)?;
    let default_trust = resolve_workspace_trust(&default_workdir, acp.trust, false);
    let default_project_root =
        (default_trust == TrustDecision::Allowed).then_some(default_workdir.as_path());
    let mut lookup = acp.provider.to_lookup(default_project_root);
    lookup.reasoning_effort_arg = None;
    let runtime = resolve_provider(lookup).await?;
    let wire = build_wire(runtime.provider)?;
    let callback = Arc::new(WorkspaceHostCallback::new(default_workdir.clone()));
    let host_callback: Arc<dyn HostCallback> = callback.clone();
    let state_db_path = ox_core::state::default_state_db_path();
    let plugins = spawn_plugins(&runtime.plugins, host_callback, state_db_path.as_deref()).await?;
    let hook_runner = HookRunner::new(runtime.hooks).with_plugins(plugins.clone());
    callback.set_hooks(hook_runner.clone());
    let plugin_sections = collect_plugin_prompt_sections(&plugins, &default_workdir).await;
    let attachment_resolver =
        build_attachment_resolver(runtime.attachments, runtime.catalog_model, &plugins);
    let shared_plugins = plugins.clone();
    let explicit_system = acp.provider.system;
    let memory_cfg = runtime.memory;
    let wire_model = runtime.wire_model;
    let max_output_tokens = runtime.max_output_tokens;
    let context_window = runtime.context_window;
    let compaction = runtime.compaction;
    let cli_reasoning_effort = acp.provider.reasoning_effort;
    let runtime_reasoning_effort = runtime.reasoning_effort;
    let max_turns = acp.max_turns;
    let trust_flag = acp.trust;

    let result = ox_acp::run_stdio(move |session_cwd| {
        let workdir = match session_cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => default_workdir.clone(),
        };
        let trust_decision = resolve_workspace_trust(&workdir, trust_flag, false);
        let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
        let skills = discover_skills(&workdir, trust_decision);
        let tools = build_tool_registry(
            &shared_plugins,
            &skills,
            &wire,
            &wire_model,
            max_turns,
            &hook_runner,
        );
        callback.set_workdir(workdir.clone());
        callback.set_tools(Arc::clone(&tools));
        let system = build_system_prompt(
            explicit_system.as_deref(),
            &workdir,
            &memory_cfg,
            &skills,
            &plugin_sections,
            trust_decision,
        )?;
        let reasoning_effort = resolve_reasoning_effort(
            project_root,
            &wire_model,
            cli_reasoning_effort,
            runtime_reasoning_effort,
        )?;
        let agent_cfg = AgentConfig {
            model: wire_model.clone(),
            system,
            max_output_tokens,
            reasoning_effort,
            max_turns,
            context_window,
            compaction: compaction.clone(),
        };
        let system_refresher = make_system_refresher(
            explicit_system.clone(),
            workdir.clone(),
            memory_cfg.clone(),
            Arc::clone(&skills),
            plugin_sections.clone(),
            trust_decision,
        );
        let mut agent = attach_optional_plugins(
            Agent::new(
                Arc::clone(&wire),
                tools,
                ToolContext::new(workdir),
                agent_cfg,
            )
            .with_hooks(hook_runner.clone())
            .with_skills(skills)
            .with_system_refresher(system_refresher),
            &shared_plugins,
        );
        if let Some(resolver) = &attachment_resolver {
            agent = agent.with_attachment_resolver(Arc::clone(resolver));
        }
        Ok(agent)
    })
    .await;

    shutdown_plugins(&plugins).await;
    result
}

pub(crate) async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, app, plugins) = build_chat_agent(chat).await?;
    let result = ox_tui::run_tui_with_app(agent, app).await;
    shutdown_plugins(&plugins).await;
    result
}

async fn build_chat_agent(chat: ChatArgs) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    build_chat_agent_with_default_config(chat, resolve_default_config_path(), true).await
}

async fn build_chat_agent_with_default_config(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    let workdir = resolve_workdir(chat.cwd)?;
    let trust_decision = resolve_workspace_trust(&workdir, chat.trust, interactive);
    let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
    let mut lookup = chat.provider.to_lookup(project_root);
    lookup.default_config_path = default_config_path;
    let runtime = resolve_provider_with_default(lookup).await?;
    let theme = resolve_theme(runtime.theme.as_deref())?;
    let preset_patch = resolve_tui_preset(runtime.tui_preset.as_deref())?;
    let tui_config = resolve_tui_config(theme.tui_overrides(), preset_patch.as_ref(), &runtime.tui);
    let keymap = Keymap::from_config(&runtime.keybindings)?;
    let provider_name = format!("{:?}", runtime.provider.wire).to_ascii_lowercase();
    let wire = build_wire(runtime.provider)?;
    let skills = discover_skills(&workdir, trust_decision);
    let state_store = open_state_store_gracefully();
    let state_db_path = state_store
        .as_ref()
        .and_then(|store| store.path().map(PathBuf::from));
    let (tools, hook_runner, plugins) = build_tools_and_plugins(
        &workdir,
        &runtime.plugins,
        &skills,
        &wire,
        &runtime.wire_model,
        chat.max_turns,
        runtime.hooks,
        state_db_path.as_deref(),
    )
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugins, &workdir).await;
    let system = match build_system_prompt(
        chat.provider.system.as_deref(),
        &workdir,
        &runtime.memory,
        &skills,
        &plugin_sections,
        trust_decision,
    ) {
        Ok(system) => system,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };
    let agent_cfg = AgentConfig {
        model: runtime.wire_model.clone(),
        system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort: runtime.reasoning_effort,
        max_turns: chat.max_turns,
        context_window: runtime.context_window,
        compaction: runtime.compaction,
    };
    let system_refresher = make_system_refresher(
        chat.provider.system,
        workdir.clone(),
        runtime.memory,
        Arc::clone(&skills),
        plugin_sections,
        trust_decision,
    );
    let mut app = apply_optional_app_metadata(
        App::new(&runtime.wire_model)
            .with_provider(provider_name)
            .with_theme(theme)
            .with_tui_config(tui_config)
            .with_keymap(keymap)
            .with_cwd(workdir.display().to_string())
            .with_statusline(runtime.statusline)
            .with_plugins(plugins.clone())
            .with_skills(&skills)
            .with_attachment_max_bytes(runtime.attachments.max_bytes),
        state_store,
        runtime.model_display_name,
        runtime.context_window,
    );
    let mut agent = attach_optional_plugins(
        Agent::new(wire, tools, ToolContext::new(workdir.clone()), agent_cfg)
            .with_hooks(hook_runner)
            .with_skills(skills)
            .with_system_refresher(system_refresher),
        &plugins,
    );
    if let Some(resolver) =
        build_attachment_resolver(runtime.attachments, runtime.catalog_model, &plugins)
    {
        agent = agent.with_attachment_resolver(resolver);
    }

    (app, agent) = attach_chat_session(app, agent, chat.session, &runtime.wire_model, &workdir)?;

    Ok((agent, app, plugins))
}

fn apply_optional_app_metadata(
    mut app: App,
    state_store: Option<StateStore>,
    model_display_name: Option<String>,
    context_window: Option<u64>,
) -> App {
    if let Some(state_store) = state_store {
        app = app.with_state_store(Arc::new(Mutex::new(state_store)));
    }
    if let Some(name) = model_display_name {
        app = app.with_model_display_name(name);
    }
    if let Some(window) = context_window {
        app = app.with_context_window(window);
    }
    app
}

fn attach_optional_plugins(agent: Agent, plugins: &[Arc<PluginClient>]) -> Agent {
    if plugins.is_empty() {
        agent
    } else {
        agent.with_plugins(Arc::new(PluginManager::from_clients(plugins.to_vec())))
    }
}

fn attach_chat_session(
    mut app: App,
    mut agent: Agent,
    session: crate::SessionArgs,
    wire_model: &str,
    workdir: &std::path::Path,
) -> Result<(App, Agent)> {
    let session_mode = session.to_mode();
    if session_mode == SessionMode::Ephemeral {
        return Ok((app, agent));
    }
    let db_path = resolve_session_db_path(session.session_db)?;
    let store = SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))?;
    let active = prepare_session(
        &store,
        &session_mode,
        wire_model,
        workdir,
        "Interactive session",
        std::io::sink(),
    )?;
    if !active.prior_messages.is_empty() {
        app = app.with_messages(active.prior_messages.clone());
        agent = agent.with_history(active.prior_messages);
    }
    app = app.with_session_id(active.id.clone());
    agent = agent.with_session(Arc::new(Mutex::new(store)), active.id);
    Ok((app, agent))
}

fn open_state_store_gracefully() -> Option<StateStore> {
    match StateStore::open_default() {
        Ok(store) => Some(store),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to open state store, falling back to in-memory usage tracking"
            );
            StateStore::open_in_memory().ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};
    use tempfile::{NamedTempFile, TempDir};

    use ox_core::agent::DEFAULT_MAX_TURNS;
    use ox_core::client::ReasoningEffort;
    use ox_tui::Theme;

    use crate::workspace::shutdown_plugins;
    use crate::{ChatArgs, ProviderArgs, SessionArgs};

    use super::build_chat_agent_with_default_config;

    fn ephemeral_session_args() -> SessionArgs {
        SessionArgs {
            no_session: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn build_chat_agent_constructs_agent_and_validates_args() {
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: Some("gemini-4-hydrogen".into()),
                    profile: None,
                    system: Some("be concise".into()),
                    base_url: None,
                    api_key: Some("test-key".into()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                session: ephemeral_session_args(),
                trust: false,
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent should succeed");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(app.theme(), &Theme::default());
        assert!(app.context_window().is_some());
        assert!(plugins.is_empty());

        let cfg_file = NamedTempFile::new().expect("create temp config");
        let cfg_toml = indoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
        "#};
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    model: None,
                    profile: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                session: ephemeral_session_args(),
                trust: false,
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with config should succeed");
        assert_eq!(app.model(), "gemini-4-hydrogen");
        assert_eq!(
            app.theme(),
            &Theme::by_name("catppuccin-mocha").expect("builtin theme")
        );
        assert!(plugins.is_empty());

        let err = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: None,
                    model: None,
                    profile: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: None,
                max_turns: DEFAULT_MAX_TURNS,
                session: ephemeral_session_args(),
                trust: false,
            },
            None,
            false,
        )
        .await
        .err()
        .expect("missing model should fail");
        assert!(err.to_string().contains("pass --model"));
    }

    #[tokio::test]
    async fn build_chat_agent_wires_plugin_prompt_sections_and_shuts_down() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let script_path = dir.path().join("mock-plugin.sh");
        let prompt_path = prompt_marker.display();
        let shutdown_path = shutdown_marker.display();
        let plugin_script = formatdoc! {r#"
            #!/bin/sh
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"chat-plugin","version":"0.1.0"}}}}\n'
                        ;;
                    *'"method":"prompt/sections"'*)
                        touch '{prompt_path}'
                        printf '{{"jsonrpc":"2.0","id":2,"result":{{"sections":[{{"name":"chat_sec","content":"Chat plugin prompt"}}]}}}}\n'
                        ;;
                    *'"method":"shutdown"'*)
                        touch '{shutdown_path}'
                        printf '{{"jsonrpc":"2.0","id":3,"result":{{}}}}\n'
                        exit 0
                        ;;
                esac
            done
        "#}
        .trim_end()
        .to_owned();
        std::fs::write(&script_path, plugin_script).expect("write mock plugin script");

        let cfg_file = NamedTempFile::new().expect("create temp config");
        let script_path_display = script_path.display();
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"

            [[plugins]]
            name = "chat-plugin"
            command = ["sh", "{script_path_display}"]
            timeout_ms = 5000
        "#}
        .trim_end()
        .to_owned();
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");

        let (_agent, _app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    model: None,
                    profile: None,
                    system: None,
                    base_url: None,
                    api_key: None,
                    reasoning_effort: None,
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: DEFAULT_MAX_TURNS,
                session: ephemeral_session_args(),
                trust: false,
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with plugins should succeed");

        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].manifest().name, "chat-plugin");
        assert!(
            prompt_marker.exists(),
            "build_chat_agent should query plugin prompt/sections"
        );

        shutdown_plugins(&plugins).await;
        assert!(
            shutdown_marker.exists(),
            "shutdown_plugins should cleanly shut down chat plugins"
        );
    }
}
