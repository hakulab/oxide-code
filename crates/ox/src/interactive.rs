//! Interactive TUI chat and ACP stdio server entrypoints.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use ox_core::agent::{Agent, AgentConfig};
use ox_core::plugin::PluginClient;
use ox_core::state::StateStore;
use ox_core::trust::TrustDecision;
use ox_tui::{App, Keymap, resolve_tui_config};

use crate::runtime::{
    resolve_default_config_path, resolve_reasoning_effort, resolve_theme, resolve_tui_preset,
    resolve_workdir,
};
use crate::sessions::{open_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentParams, DefaultConfigResolution, PreloadedAgentParams, WorkspaceResolveOptions,
    WorkspaceRuntime, assemble_agent, assemble_agent_with_plugins, build_attachment_resolver,
    build_tool_registry, collect_plugin_prompt_sections, discover_skills, resolve_workspace_trust,
    shutdown_plugins, spawn_plugins_and_hooks,
};
use crate::{ChatArgs, WorkspaceArgs};

pub(crate) async fn run_acp(acp: WorkspaceArgs) -> Result<()> {
    let ws = WorkspaceRuntime::resolve(
        &acp,
        WorkspaceResolveOptions {
            clear_reasoning_effort: true,
            ..Default::default()
        },
    )
    .await?;
    let default_workdir = ws.workdir;
    let runtime = ws.runtime;
    let wire = ws.wire;
    let state_db_path = ox_core::state::default_state_db_path();
    let (host_callback, hook_runner, plugins) = spawn_plugins_and_hooks(
        &default_workdir,
        &runtime.plugins,
        runtime.hooks,
        state_db_path.as_deref(),
    )
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugins, &default_workdir).await;
    let attachment_resolver =
        build_attachment_resolver(runtime.attachments, runtime.catalog_model, &plugins);
    let shared_plugins = plugins.clone();
    let explicit_system = acp.provider.system;
    let cli_reasoning_effort = acp.provider.reasoning_effort;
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
            &runtime.wire_model,
            max_turns,
            &hook_runner,
        );
        host_callback.set_workdir(workdir.clone());
        host_callback.set_tools(Arc::clone(&tools));
        let reasoning_effort = resolve_reasoning_effort(
            project_root,
            &runtime.wire_model,
            cli_reasoning_effort,
            runtime.reasoning_effort,
        )?;
        let agent_cfg = AgentConfig {
            model: runtime.wire_model.clone(),
            system: explicit_system.clone(),
            max_output_tokens: runtime.max_output_tokens,
            reasoning_effort,
            max_turns,
            context_window: runtime.context_window,
            compaction: runtime.compaction.clone(),
        };
        assemble_agent_with_plugins(PreloadedAgentParams {
            wire: Arc::clone(&wire),
            workdir,
            agent_cfg,
            tools,
            hook_runner: hook_runner.clone(),
            plugins: &shared_plugins,
            plugin_sections: plugin_sections.clone(),
            skills,
            memory_cfg: runtime.memory.clone(),
            trust: trust_decision,
            attachment_resolver: attachment_resolver.clone(),
        })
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
    let ws = WorkspaceRuntime::resolve(
        &chat.workspace,
        WorkspaceResolveOptions {
            default_config: DefaultConfigResolution::WithDefault(default_config_path),
            interactive,
            ..Default::default()
        },
    )
    .await?;
    let runtime = ws.runtime;
    let theme = resolve_theme(runtime.theme.as_deref())?;
    let preset_patch = resolve_tui_preset(runtime.tui_preset.as_deref())?;
    let tui_config = resolve_tui_config(theme.tui_overrides(), preset_patch.as_ref(), &runtime.tui);
    let keymap = Keymap::from_config(&runtime.keybindings)?;
    let provider_name = format!("{:?}", runtime.provider.wire).to_ascii_lowercase();
    let skills = discover_skills(&ws.workdir, ws.trust);
    let state_store = open_state_store_gracefully();
    let state_db_path = state_store
        .as_ref()
        .and_then(|store| store.path().map(PathBuf::from));
    let attachment_max_bytes = runtime.attachments.max_bytes;
    let wire_model = runtime.wire_model;
    let agent_cfg = AgentConfig {
        model: wire_model.clone(),
        system: chat.workspace.provider.system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort: runtime.reasoning_effort,
        max_turns: chat.workspace.max_turns,
        context_window: runtime.context_window,
        compaction: runtime.compaction,
    };
    let (hint_tx, hint_rx) = tokio::sync::mpsc::unbounded_channel();
    let (agent, plugins) = assemble_agent(AssembleAgentParams {
        wire: ws.wire,
        workdir: ws.workdir.clone(),
        agent_cfg,
        hooks: runtime.hooks,
        plugins: runtime.plugins,
        skills: Arc::clone(&skills),
        memory_cfg: runtime.memory,
        trust: ws.trust,
        attachments_cfg: runtime.attachments,
        catalog_model: runtime.catalog_model,
        state_db_path,
        hint_tx: Some(hint_tx),
    })
    .await?;
    let app = apply_optional_app_metadata(
        App::new(&wire_model)
            .with_provider(provider_name)
            .with_theme(theme)
            .with_tui_config(tui_config)
            .with_keymap(keymap)
            .with_cwd(ws.workdir.display().to_string())
            .with_statusline(runtime.statusline)
            .with_plugins(plugins.clone())
            .with_plugin_hint_receiver(hint_rx)
            .with_skills(&skills)
            .with_attachment_max_bytes(attachment_max_bytes),
        state_store,
        runtime.model_display_name,
        runtime.context_window,
    );

    let (app, agent) = match attach_chat_session(app, agent, chat.session, &wire_model, &ws.workdir)
    {
        Ok(attached) => attached,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };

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

fn attach_chat_session(
    mut app: App,
    mut agent: Agent,
    session: crate::SessionArgs,
    wire_model: &str,
    workdir: &std::path::Path,
) -> Result<(App, Agent)> {
    let Some(session_mode) = session.to_mode() else {
        return Ok((app, agent));
    };
    let store = open_session_store(session.session_db)?;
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
    use crate::{ChatArgs, ProviderArgs, SessionArgs, WorkspaceArgs};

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
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        model: Some("gemini-4-hydrogen".into()),
                        system: Some("be concise".into()),
                        api_key: Some("test-key".into()),
                        reasoning_effort: Some(ReasoningEffort::Low),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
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
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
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
                workspace: WorkspaceArgs {
                    provider: ProviderArgs::default(),
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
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
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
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
