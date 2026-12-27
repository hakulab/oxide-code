use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::hooks::PermissionDecision;
use ox_core::plugin::{
    PluginClient, PluginCommand, PluginManifest, PluginTaskEvent, TaskStartedParams,
};
use ox_core::session::SessionStore;
use ox_core::skills::SKILL_FILENAME;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{ScriptedPlugin, SessionSeed, TEST_MODEL};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::text::Line;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthStr as _;

use crate::app::App;
use crate::permissions::PendingPermissionRequest;
use crate::render::statusline::StatusLineConfig;
use crate::style::config::TuiConfig;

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

pub(crate) const TEST_WALL_CLOCK_MS: i64 = 1_760_000_000_000;

pub(crate) fn test_app() -> App {
    let cfg = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    let mut app = App::new(TEST_MODEL)
        .with_tui_config(cfg)
        .with_statusline(StatusLineConfig::disabled());
    app.set_task_clock_override(Some(Instant::now()));
    app
}

pub(crate) fn enqueue_permission(
    app: &mut App,
    tool_name: &str,
    arguments: Value,
) -> oneshot::Receiver<PermissionDecision> {
    let (tx, rx) = oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        tool_name, arguments, None, tx,
    ));
    rx
}

pub(crate) fn enqueue_bash_permission(
    app: &mut App,
    command: &str,
) -> oneshot::Receiver<PermissionDecision> {
    enqueue_permission(app, "bash", json!({ "command": command }))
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
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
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
            session_id: None,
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
        commands,
        ..PluginManifest::new(name, "0.1.0")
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
        let record = seed.seed_into(&store);
        store
            .set_updated_at(&record.id, TEST_WALL_CLOCK_MS)
            .expect("pin seeded session updated_at");
    }
    let store = Arc::new(Mutex::new(store));
    let mut app = test_app().with_session_store(Arc::clone(&store));
    app.set_wall_clock_ms_override(Some(TEST_WALL_CLOCK_MS));
    (app, store)
}

pub(crate) fn write_test_skill(root: &Path, dir: &str, content: &str) {
    let skill_dir = root.join(dir);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(skill_dir.join(SKILL_FILENAME), content).expect("write SKILL.md");
}

pub(crate) fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("git command should spawn");
    assert!(status.success(), "git {args:?} failed");
}

pub(crate) fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub(crate) fn row_text(buf: &Buffer, row: u16) -> String {
    row_cells(buf, row).map(|(_, sym)| sym).collect()
}

pub(crate) fn is_blank_boxed_row(line: &str) -> bool {
    line.starts_with('│') && line.ends_with('│') && line.trim_matches(['│', ' ']).is_empty()
}

pub(crate) fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for (_, sym) in row_cells(buf, y) {
            out.push_str(sym);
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

pub(crate) fn find_rendered_text(app: &App, width: u16, height: u16, needle: &str) -> (u16, u16) {
    let mut scratch = Terminal::new(TestBackend::new(width, height)).expect("scratch terminal");
    scratch
        .draw(|frame| crate::render::ui::render(app, frame))
        .expect("draw scratch frame");
    find_text(scratch.backend().buffer(), needle)
}

pub(crate) fn find_text(buf: &Buffer, needle: &str) -> (u16, u16) {
    try_find_text(buf, needle).unwrap_or_else(|| {
        panic!(
            "text {needle:?} not found in rendered buffer:\n{}",
            buffer_text(buf)
        )
    })
}

pub(crate) fn try_find_text(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buf.area.height {
        if let Some(x) = try_find_text_in_row(buf, y, needle) {
            return Some((x, y));
        }
    }
    None
}

pub(crate) fn try_find_text_in_row(buf: &Buffer, row: u16, needle: &str) -> Option<u16> {
    let mut text = String::new();
    let mut col_starts = Vec::with_capacity(usize::from(buf.area.width));
    for (x, sym) in row_cells(buf, row) {
        col_starts.push((text.len(), x));
        text.push_str(sym);
    }
    let byte_idx = text.find(needle)?;
    col_starts
        .iter()
        .rev()
        .find(|&&(start, _)| start <= byte_idx)
        .map(|&(_, x)| x)
}

fn row_cells(buf: &Buffer, row: u16) -> impl Iterator<Item = (u16, &str)> {
    let mut x = 0;
    let width = buf.area.width;
    std::iter::from_fn(move || {
        if x >= width {
            return None;
        }
        let col = x;
        let sym = buf[(col, row)].symbol();
        // Advancing by `sym.width()` skips Ratatui's placeholder cells after wide glyphs.
        let advance = u16::try_from(sym.width()).unwrap_or(1).max(1);
        x = x.saturating_add(advance);
        Some((col, sym))
    })
}
