use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::plugin::{
    PluginClient, PluginCommand, PluginManifest, PluginTaskEvent, TaskStartedParams,
};
use ox_core::session::SessionStore;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{ScriptedPlugin, SessionSeed, TEST_MODEL};
use ratatui::buffer::Buffer;
use ratatui::text::Line;

use crate::app::App;

pub(crate) trait IntoKeyEvent {
    fn into_key_event(self) -> KeyEvent;
}

impl IntoKeyEvent for KeyEvent {
    fn into_key_event(self) -> KeyEvent {
        self
    }
}

impl IntoKeyEvent for KeyCode {
    fn into_key_event(self) -> KeyEvent {
        KeyEvent::new(self, KeyModifiers::NONE)
    }
}

impl IntoKeyEvent for char {
    fn into_key_event(self) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(self), KeyModifiers::NONE)
    }
}

pub(crate) fn key(k: impl IntoKeyEvent) -> KeyEvent {
    k.into_key_event()
}

fn with_modifier(k: impl IntoKeyEvent, modifier: KeyModifiers) -> KeyEvent {
    let mut event = k.into_key_event();
    event.modifiers |= modifier;
    event
}

pub(crate) fn ctrl(k: impl IntoKeyEvent) -> KeyEvent {
    with_modifier(k, KeyModifiers::CONTROL)
}

pub(crate) fn alt(k: impl IntoKeyEvent) -> KeyEvent {
    with_modifier(k, KeyModifiers::ALT)
}

pub(crate) fn shift(k: impl IntoKeyEvent) -> KeyEvent {
    with_modifier(k, KeyModifiers::SHIFT)
}

pub(crate) fn super_key(k: impl IntoKeyEvent) -> KeyEvent {
    with_modifier(k, KeyModifiers::SUPER)
}

pub(crate) fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(ch));
    }
}

pub(crate) fn test_app() -> App {
    App::new(TEST_MODEL)
}

pub(crate) fn spawn_subagent_event(
    name: &str,
    description: &str,
    state: TeammateState,
) -> TeamEvent {
    TeamEvent::Spawned(TeammateSnapshot {
        name: name.to_owned(),
        description: description.to_owned(),
        profile: None,
        model: String::new(),
        lifecycle: SpawnLifecycle::OneShot,
        state,
        turns: 0,
        session_id: None,
    })
}

pub(crate) fn plugin_task_started(
    plugin_name: &str,
    task_id: &str,
    kind: &str,
    label: &str,
    description: Option<&str>,
) -> PluginTaskEvent {
    PluginTaskEvent::Started {
        plugin_name: plugin_name.to_owned(),
        params: TaskStartedParams {
            task_id: task_id.to_owned(),
            kind: kind.to_owned(),
            label: label.to_owned(),
            description: description.map(str::to_owned),
            output_path: None,
            agent_id: None,
        },
    }
}

pub(crate) fn plugin_cmd(name: &str, description: &str) -> PluginCommand {
    PluginCommand {
        name: name.into(),
        description: description.into(),
        default_keybinding: None,
        arguments: Vec::new(),
    }
}

pub(crate) async fn mock_plugin(name: &str, commands: Vec<PluginCommand>) -> Arc<PluginClient> {
    let manifest = PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        protocol_version: None,
        supported_protocol_versions: Vec::new(),
        capabilities: ox_core::plugin::PluginCapabilities::default(),
        tools: Vec::new(),
        commands,
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
        services: Vec::new(),
    };
    Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect mock plugin"),
    )
}

pub(crate) fn test_app_with_sessions(
    sessions: impl IntoIterator<Item = SessionSeed>,
) -> (App, Arc<Mutex<SessionStore>>) {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    for seed in sessions {
        _ = seed.seed_into(&store);
    }
    let store = Arc::new(Mutex::new(store));
    let app = test_app().with_session_store(Arc::clone(&store));
    (app, store)
}

pub(crate) fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub(crate) fn row_text(buf: &Buffer, row: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, row)].symbol())
        .collect()
}

pub(crate) fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

pub(crate) fn buffer_snapshot(buf: &Buffer) -> String {
    (0..buf.area.height)
        .map(|y| row_text(buf, y).trim_end_matches(' ').to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}
