//! Interactive TUI chat and ACP stdio server entrypoints.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use ox_core::agent::{Agent, AgentConfig};
use ox_core::attachments::AttachmentResolver;
use ox_core::client::{ReasoningEffort, Wire};
use ox_core::hooks::HookRunner;
use ox_core::plugin::{PluginClient, PluginHint};
use ox_core::prompt::PromptSection;
use ox_core::skills::SkillRegistry;
use ox_core::state::StateStore;
use ox_core::trust::TrustDecision;
use ox_tui::{App, Keymap, resolve_tui_config};

use crate::runtime::{
    ModelRuntime, ResolvedRuntime, TuiRuntime, resolve_default_config_path,
    resolve_reasoning_effort, resolve_theme, resolve_tui_preset, resolve_workdir,
};
use crate::sessions::{SessionContext, open_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentParams, DefaultConfigResolution, PreloadedAgentParams, ToolRegistryParams,
    WorkspaceHostCallback, WorkspaceResolveOptions, WorkspaceRuntime, assemble_agent,
    assemble_agent_with_plugins, build_attachment_resolver, build_tool_registry,
    collect_plugin_prompt_sections, discover_skills, resolve_workspace_trust, shutdown_plugins,
    spawn_plugins_and_hooks,
};
use crate::{ChatArgs, WorkspaceArgs};

struct AcpSessionFactory {
    default_workdir: PathBuf,
    runtime: ResolvedRuntime,
    wire: Arc<dyn Wire>,
    host_callback: Arc<WorkspaceHostCallback>,
    hook_runner: HookRunner,
    plugins: Vec<Arc<PluginClient>>,
    plugin_sections: Vec<PromptSection>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    explicit_system: Option<String>,
    cli_reasoning_effort: Option<ReasoningEffort>,
    max_turns: usize,
    trust_flag: bool,
}

impl AcpSessionFactory {
    fn create_agent(&self, session_cwd: Option<PathBuf>) -> Result<Agent> {
        let workdir = match session_cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => self.default_workdir.clone(),
        };
        let trust_decision = resolve_workspace_trust(&workdir, self.trust_flag, false);
        let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
        let skills = discover_skills(&workdir, trust_decision);
        let tools = build_tool_registry(ToolRegistryParams {
            plugins: &self.plugins,
            skills: &skills,
            wire: &self.wire,
            wire_model: &self.runtime.model.wire_model,
            max_turns: self.max_turns,
            hooks: &self.hook_runner,
        });
        self.host_callback.set_workdir(workdir.clone());
        self.host_callback.set_tools(Arc::clone(&tools));
        let reasoning_effort = resolve_reasoning_effort(
            project_root,
            &self.runtime.model.wire_model,
            self.cli_reasoning_effort,
            self.runtime.model.reasoning_effort,
        )?;
        let agent_cfg = AgentConfig {
            model: self.runtime.model.wire_model.clone(),
            system: self.explicit_system.clone(),
            max_output_tokens: self.runtime.model.max_output_tokens,
            reasoning_effort,
            max_turns: self.max_turns,
            context_window: self.runtime.model.context_window,
            compaction: self.runtime.extensions.compaction.clone(),
        };
        assemble_agent_with_plugins(PreloadedAgentParams {
            wire: Arc::clone(&self.wire),
            workdir,
            agent_cfg,
            tools,
            hook_runner: self.hook_runner.clone(),
            plugins: &self.plugins,
            plugin_sections: self.plugin_sections.clone(),
            skills,
            memory_cfg: self.runtime.extensions.memory.clone(),
            trust: trust_decision,
            attachment_resolver: self.attachment_resolver.clone(),
        })
    }
}

pub(crate) async fn run_acp(acp: WorkspaceArgs) -> Result<()> {
    let ws = WorkspaceRuntime::resolve(
        &acp,
        WorkspaceResolveOptions {
            clear_reasoning_effort: true,
            ..Default::default()
        },
    )
    .await?;
    let state_db_path = ox_core::state::default_state_db_path();
    let (host_callback, hook_runner, plugins) = spawn_plugins_and_hooks(
        &ws.workdir,
        &ws.runtime.extensions.plugins,
        ws.runtime.extensions.hooks.clone(),
        state_db_path.as_deref(),
    )
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugins, &ws.workdir).await;
    let attachment_resolver = build_attachment_resolver(
        ws.runtime.extensions.attachments.clone(),
        ws.runtime.model.catalog_model.clone(),
        &plugins,
    );
    let factory = AcpSessionFactory {
        default_workdir: ws.workdir,
        runtime: ws.runtime,
        wire: ws.wire,
        host_callback,
        hook_runner,
        plugins: plugins.clone(),
        plugin_sections,
        attachment_resolver,
        explicit_system: acp.provider.system,
        cli_reasoning_effort: acp.provider.reasoning_effort,
        max_turns: acp.max_turns,
        trust_flag: acp.trust,
    };

    let result = ox_acp::run_stdio(move |session_cwd| factory.create_agent(session_cwd)).await;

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
    let skills = discover_skills(&ws.workdir, ws.trust);
    let state_store = open_state_store_gracefully();
    let state_db_path = state_store
        .as_ref()
        .and_then(|store| store.path().map(PathBuf::from));
    let attachment_max_bytes = runtime.extensions.attachments.max_bytes;
    let agent_cfg = AgentConfig {
        model: runtime.model.wire_model.clone(),
        system: chat.workspace.provider.system,
        max_output_tokens: runtime.model.max_output_tokens,
        reasoning_effort: runtime.model.reasoning_effort,
        max_turns: chat.workspace.max_turns,
        context_window: runtime.model.context_window,
        compaction: runtime.extensions.compaction,
    };
    let (hint_tx, hint_rx) = tokio::sync::mpsc::unbounded_channel();
    let (agent, plugins) = assemble_agent(AssembleAgentParams {
        wire: ws.wire,
        workdir: ws.workdir.clone(),
        agent_cfg,
        hooks: runtime.extensions.hooks,
        plugins: runtime.extensions.plugins,
        skills: Arc::clone(&skills),
        memory_cfg: runtime.extensions.memory,
        trust: ws.trust,
        attachments_cfg: runtime.extensions.attachments,
        catalog_model: runtime.model.catalog_model.clone(),
        state_db_path,
        hint_tx: Some(hint_tx),
    })
    .await?;

    let app = match build_chat_app(ChatAppParams {
        model: &runtime.model,
        tui: runtime.tui,
        workdir: &ws.workdir,
        plugins: plugins.clone(),
        hint_rx,
        skills: &skills,
        attachment_max_bytes,
        state_store,
    }) {
        Ok(app) => app,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };

    let (app, agent) = match attach_chat_session(
        app,
        agent,
        chat.session,
        &runtime.model.wire_model,
        &ws.workdir,
    ) {
        Ok(attached) => attached,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };

    Ok((agent, app, plugins))
}

struct ChatAppParams<'a> {
    model: &'a ModelRuntime,
    tui: TuiRuntime,
    workdir: &'a std::path::Path,
    plugins: Vec<Arc<PluginClient>>,
    hint_rx: tokio::sync::mpsc::UnboundedReceiver<(String, PluginHint)>,
    skills: &'a Arc<SkillRegistry>,
    attachment_max_bytes: usize,
    state_store: Option<StateStore>,
}

fn build_chat_app(params: ChatAppParams<'_>) -> Result<App> {
    let theme = resolve_theme(params.tui.theme.as_deref())?;
    let preset_patch = resolve_tui_preset(params.tui.preset.as_deref())?;
    let tui_config = resolve_tui_config(
        theme.tui_overrides(),
        preset_patch.as_ref(),
        &params.tui.config,
    );
    let keymap = Keymap::from_config(&params.tui.keybindings)?;
    let provider_name = format!("{:?}", params.model.provider.wire).to_ascii_lowercase();
    let app = apply_optional_app_metadata(
        App::new(&params.model.wire_model)
            .with_provider(provider_name)
            .with_theme(theme)
            .with_tui_config(tui_config)
            .with_keymap(keymap)
            .with_cwd(params.workdir.display().to_string())
            .with_statusline(params.tui.statusline)
            .with_plugins(params.plugins)
            .with_plugin_hint_receiver(params.hint_rx)
            .with_skills(params.skills)
            .with_attachment_max_bytes(params.attachment_max_bytes),
        params.state_store,
        params.model.display_name.clone(),
        params.model.context_window,
    );
    Ok(app)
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
    let session_ctx = SessionContext {
        model: wire_model,
        workdir,
        prompt: "Interactive session",
    };
    let active = prepare_session(&store, &session_mode, &session_ctx, std::io::sink())?;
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
