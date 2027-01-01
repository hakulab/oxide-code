//! Shared deterministic multi-frame SVG generator for animated `ox-tui` previews.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ox_core::agent::AgentEvent;
use ox_core::client::Usage;
use ox_core::compaction::{CompactionMetadata, render_compaction_summary};
use ox_core::message::Message;
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_protocol::plugin::TaskStartedParams;
use ox_tui::preview_support::{Notice, NoticeAction, NoticeSeverity};
use ox_tui::{App, DoctorCheck, DoctorCheckStatus, DoctorReport};
use ox_tui_svg::{CanvasPalette, InputOverlay};
use ratatui::buffer::Buffer;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use unicode_width::UnicodeWidthStr as _;

use crate::demo_frames;
use crate::preview_scenes::{
    CONTEXT_TOKENS_26_PCT, PREVIEW_COLS, apply_completed_turn, base_app, mocha_canvas, mocha_theme,
    render_app_frame, sha256_hex,
};
use crate::{
    SHOWCASE_MODEL_ANTHROPIC, SHOWCASE_MODEL_GOOGLE, SHOWCASE_MODEL_OPENAI, showcase_model,
};

pub(crate) const FEATURE_ANIMATED_ZOOM: u8 = 2;
pub(crate) const SPINNER_FRAME_MS: u32 = 120;

pub struct AnimatedPreview {
    /// Relative output path under `docs/assets/`, without file extension (for example
    /// `"tui/notice-bar"`).
    pub rel_stem: String,
    /// Rasterization zoom factor passed to `resvg`.
    pub zoom: u8,
    /// `(filename, svg_content)` pairs in playback order.
    pub frames: Vec<(String, String)>,
    /// Optional 0-based index into `frames` designating the poster frame for video outputs.
    pub poster_frame: Option<usize>,
    /// Line-delimited `<filename> <duration_ms>` manifest for WebP and MP4 assembly.
    pub manifest: String,
}

impl AnimatedPreview {
    /// Relative output file path under `docs/assets/` (`.mp4` for video demos, `.webp` otherwise).
    #[must_use]
    pub fn output_path(&self) -> String {
        let stem = &self.rel_stem;
        let ext = if self.poster_frame.is_some() {
            "mp4"
        } else {
            "webp"
        };
        format!("{stem}.{ext}")
    }

    /// SHA-256 hex digest over `zoom`, `poster_frame`, `manifest`, and all `frames`.
    #[must_use]
    pub fn sha256_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"zoom\0");
        hasher.update([self.zoom]);
        if let Some(idx) = self.poster_frame {
            hasher.update(b"\0poster_frame\0");
            hasher.update((idx as u64).to_le_bytes());
        }
        hasher.update(b"\0manifest.txt\0");
        hasher.update(self.manifest.as_bytes());
        hasher.update(b"\0");
        for (filename, svg) in &self.frames {
            hasher.update(filename.as_bytes());
            hasher.update(b"\0");
            hasher.update(svg.as_bytes());
            hasher.update(b"\0");
        }
        sha256_hex(&hasher.finalize())
    }
}

pub struct AnimatedPreviews {
    /// Sorted by `output_path()`.
    pub previews: Vec<AnimatedPreview>,
}

impl AnimatedPreviews {
    #[must_use]
    pub fn sha256_manifest(&self) -> String {
        let mut out = String::new();
        for preview in &self.previews {
            let hex = preview.sha256_hex();
            let output_path = preview.output_path();
            writeln!(out, "{hex}  {output_path}").expect("manifest line write cannot fail");
        }
        out
    }

    #[must_use]
    pub fn index_manifest(&self) -> String {
        let mut out = String::new();
        for preview in &self.previews {
            writeln!(out, "{} {}", preview.rel_stem, preview.zoom)
                .expect("index line write cannot fail");
        }
        out
    }
}

pub(crate) struct FrameRecorder {
    cols: u16,
    rows: u16,
    title: String,
    canvas: CanvasPalette,
    frames: Vec<(String, String)>,
    poster_frame: Option<usize>,
    manifest: String,
    last_buffer: Option<Buffer>,
}

impl FrameRecorder {
    pub(crate) fn new(
        cols: u16,
        rows: u16,
        title: impl Into<String>,
        canvas: CanvasPalette,
    ) -> Self {
        Self {
            cols,
            rows,
            title: title.into(),
            canvas,
            frames: Vec::new(),
            poster_frame: None,
            manifest: String::new(),
            last_buffer: None,
        }
    }

    pub(crate) fn capture(&mut self, app: &mut App, duration_ms: u32) {
        self.capture_inner(app, duration_ms, None);
    }

    pub(crate) fn capture_with_overlay(
        &mut self,
        app: &mut App,
        duration_ms: u32,
        overlay: &InputOverlay,
    ) {
        self.capture_inner(app, duration_ms, Some(overlay));
    }

    pub(crate) fn capture_animated(&mut self, app: &mut App, total_ms: u32, elapsed_ms: &mut u32) {
        self.capture_animated_inner(app, total_ms, elapsed_ms, None);
    }

    pub(crate) fn capture_animated_with_overlay(
        &mut self,
        app: &mut App,
        total_ms: u32,
        elapsed_ms: &mut u32,
        overlay: &InputOverlay,
    ) {
        self.capture_animated_inner(app, total_ms, elapsed_ms, Some(overlay));
    }

    pub(crate) fn capture_spinner_ticks(&mut self, app: &mut App, ticks: usize, frame_ms: u32) {
        for _ in 0..ticks {
            self.capture(app, frame_ms);
            app.tick_spinner();
        }
    }

    pub(crate) fn capture_spinner_ticks_with_overlay(
        &mut self,
        app: &mut App,
        ticks: usize,
        frame_ms: u32,
        overlay: &InputOverlay,
    ) {
        for _ in 0..ticks {
            self.capture_with_overlay(app, frame_ms, overlay);
            app.tick_spinner();
        }
    }

    pub(crate) fn capture_spinner_overlay_steps(
        &mut self,
        app: &mut App,
        overlay: &InputOverlay,
        opacities: &[f32],
    ) {
        let step_count = u32::try_from(opacities.len()).expect("fade step count fits in u32");
        assert!(
            step_count > 0 && SPINNER_FRAME_MS.is_multiple_of(step_count),
            "fade step count {step_count} must evenly divide {SPINNER_FRAME_MS}ms"
        );
        let step_ms = SPINNER_FRAME_MS / step_count;
        for &opacity in opacities {
            let faded = overlay.clone().with_opacity(opacity);
            self.capture_inner(app, step_ms, Some(&faded));
        }
        app.tick_spinner();
    }

    pub(crate) fn capture_animated_overlay_steps(
        &mut self,
        app: &mut App,
        elapsed_ms: &mut u32,
        overlay: &InputOverlay,
        opacities: &[f32],
    ) {
        app.set_elapsed_turn_secs_override(Some(u64::from(*elapsed_ms / 1000)));
        self.capture_spinner_overlay_steps(app, overlay, opacities);
        *elapsed_ms += SPINNER_FRAME_MS;
    }

    pub(crate) fn find_text_center(&self, needle: &str) -> Option<(u16, u16)> {
        let buffer = self.last_buffer.as_ref()?;
        if needle.is_empty() {
            return None;
        }
        let area = buffer.area;
        for row in 0..area.height {
            let mut row_text = String::with_capacity(usize::from(area.width));
            let mut byte_to_col: Vec<(usize, u16, u16)> =
                Vec::with_capacity(usize::from(area.width));
            let mut col = 0;
            while col < area.width {
                let symbol = buffer[(area.x + col, area.y + row)].symbol();
                let cell_cols = u16::try_from(symbol.width()).unwrap_or(1).max(1);
                byte_to_col.push((row_text.len(), col, col.saturating_add(cell_cols - 1)));
                row_text.push_str(symbol);
                col = col.saturating_add(cell_cols);
            }
            if let Some(start_byte) = row_text.find(needle) {
                let end_byte = start_byte + needle.len();
                let start_col = byte_to_col
                    .iter()
                    .rfind(|(byte, _, _)| *byte <= start_byte)
                    .map_or(0, |(_, start, _)| *start);
                let end_col = byte_to_col
                    .iter()
                    .rfind(|(byte, _, _)| *byte < end_byte)
                    .map_or(start_col, |(_, _, end)| *end);
                let center_col = start_col + (end_col.saturating_sub(start_col)) / 2;
                return Some((center_col, row));
            }
        }
        None
    }

    pub(crate) fn mark_poster(&mut self) {
        let idx = self
            .frames
            .len()
            .checked_sub(1)
            .expect("mark_poster must be called after capturing at least one frame");
        self.poster_frame = Some(idx);
    }

    pub(crate) fn finish(mut self, rel_stem: impl Into<String>, zoom: u8) -> AnimatedPreview {
        if let Some(idx) = self.poster_frame {
            let (filename, _) = &self.frames[idx];
            writeln!(self.manifest, "# poster: {filename}").expect("manifest write must succeed");
        }
        AnimatedPreview {
            rel_stem: rel_stem.into(),
            zoom,
            frames: self.frames,
            poster_frame: self.poster_frame,
            manifest: self.manifest,
        }
    }

    fn capture_inner(&mut self, app: &mut App, duration_ms: u32, overlay: Option<&InputOverlay>) {
        let index = self.frames.len() + 1;
        let filename = format!("frame_{index:03}.svg");
        let (svg, buffer) =
            render_app_frame(app, self.cols, self.rows, &self.title, self.canvas, overlay);
        writeln!(self.manifest, "{filename} {duration_ms}").expect("manifest write must succeed");
        self.frames.push((filename, svg));
        self.last_buffer = Some(buffer);
    }

    fn capture_animated_inner(
        &mut self,
        app: &mut App,
        total_ms: u32,
        elapsed_ms: &mut u32,
        overlay: Option<&InputOverlay>,
    ) {
        assert_eq!(
            total_ms % SPINNER_FRAME_MS,
            0,
            "animated duration {total_ms}ms must be an exact multiple of {SPINNER_FRAME_MS}ms"
        );
        let mut remaining = total_ms;
        while remaining > 0 {
            let step = remaining.min(SPINNER_FRAME_MS);
            app.set_elapsed_turn_secs_override(Some(u64::from(*elapsed_ms / 1000)));
            self.capture_inner(app, step, overlay);
            app.tick_spinner();
            *elapsed_ms += step;
            remaining -= step;
        }
    }
}

type AnimatedSceneBuilder = (&'static str, fn() -> AnimatedPreview);

const ANIMATED_SCENES: &[AnimatedSceneBuilder] = &[
    ("demo/ox-demo", demo_frames::render_demo_preview),
    ("tui/compaction-card", build_compaction_card_preview),
    ("tui/inspector", build_inspector_preview),
    ("tui/notice-bar", build_notice_bar_preview),
    ("tui/task-strip", build_task_strip_preview),
];

#[must_use]
pub fn animated_preview_stems() -> Vec<&'static str> {
    let mut stems: Vec<&'static str> = ANIMATED_SCENES.iter().map(|(stem, _)| *stem).collect();
    stems.sort_unstable();
    stems
}

#[must_use]
pub fn render_animated_preview(rel_stem: &str) -> Option<AnimatedPreview> {
    let &(stem, builder) = ANIMATED_SCENES.iter().find(|(stem, _)| *stem == rel_stem)?;
    let preview = builder();
    assert_eq!(
        preview.rel_stem, stem,
        "animated preview builder rel_stem must match registry entry"
    );
    Some(preview)
}

#[must_use]
pub fn render_animated_previews() -> AnimatedPreviews {
    let mut previews: Vec<AnimatedPreview> = ANIMATED_SCENES
        .iter()
        .map(|&(stem, builder)| {
            let preview = builder();
            assert_eq!(
                preview.rel_stem, stem,
                "animated preview builder rel_stem must match registry entry"
            );
            preview
        })
        .collect();
    previews.sort_by_key(AnimatedPreview::output_path);
    AnimatedPreviews { previews }
}

fn build_compaction_card_preview() -> AnimatedPreview {
    let mut recorder =
        FrameRecorder::new(PREVIEW_COLS, 20, "ox - compaction summary", mocha_canvas());
    let summary_meta = CompactionMetadata {
        summary: indoc! {"
            Hardened plugin RPC timeouts and added session permission rules.

            - Wrapped `transport.request` with `tokio::time::timeout` and `PluginError::Timeout`
            - Added 4-option permission prompts with per-session rule caching
            - Verified `cargo test --workspace` passes with zero warnings"
        }
        .to_owned(),
        archived_session_id: Some("s-rpc-timeout".to_owned()),
        archived_seq_range: Some((1, 18)),
        ..CompactionMetadata::default()
    };
    let summary_msg =
        Message::user(render_compaction_summary(&summary_meta)).with_compaction(summary_meta);
    let mut app = base_app(mocha_theme(), false).with_messages(vec![
        summary_msg,
        Message::user("Continue with the remaining ACP session/resume tests."),
        Message::assistant(
            "Continuing from the summary: adding `session/resume` coverage in `crates/ox-acp/tests/stdio.rs`.",
        ),
    ]);
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 28_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));

    // Collapsed by default with single-line preview and archival lookup hint.
    recorder.capture(&mut app, 2_200);

    // Expand via Ctrl+O to inspect full structured summary.
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    recorder.capture(&mut app, 3_200);

    // Collapse back via Ctrl+O.
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    recorder.capture(&mut app, 1_400);

    recorder.finish("tui/compaction-card", FEATURE_ANIMATED_ZOOM)
}

fn build_notice_bar_preview() -> AnimatedPreview {
    let mut recorder = FrameRecorder::new(PREVIEW_COLS, 12, "ox - notice bar", mocha_canvas());
    let mut app = base_app(mocha_theme(), false);
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: CONTEXT_TOKENS_26_PCT,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    _ = app.submit_user_message(
        "Run the workspace test suite and check plugin health.".to_owned(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_bash_1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({ "command": "cargo test --workspace" }),
        summary: Some("cargo test --workspace".to_owned()),
    });

    let base_now = Instant::now();
    app.notices_mut().upsert_at(
        Notice::new(
            "plugin.mcp.down",
            NoticeSeverity::Error,
            "ox-plugin-mcp: connection lost",
        )
        .with_action(NoticeAction::OpenPluginStatus)
        .with_default_action_hint()
        .queued(),
        base_now,
    );
    app.notices_mut().upsert_at(
        Notice::new(
            "service.cache.degraded",
            NoticeSeverity::Warn,
            "proxy/cache: degraded",
        )
        .with_action(NoticeAction::OpenPluginStatus)
        .with_default_action_hint()
        .queued(),
        base_now,
    );
    app.notices_mut().upsert_at(
        Notice::new(
            "clipboard.copied",
            NoticeSeverity::Info,
            "Copied last message to clipboard",
        )
        .queued(),
        base_now,
    );

    let mut elapsed_ms = 4_000;
    recorder.capture_animated(&mut app, 1_440, &mut elapsed_ms);

    let after_first = base_now + Duration::from_secs(5);
    _ = app.prune_expired_notices(after_first);
    recorder.capture_animated(&mut app, 1_320, &mut elapsed_ms);

    let after_second = after_first + Duration::from_secs(5);
    _ = app.prune_expired_notices(after_second);
    recorder.capture_animated(&mut app, 1_200, &mut elapsed_ms);

    let after_third = after_second + Duration::from_secs(5);
    _ = app.prune_expired_notices(after_third);
    recorder.capture_animated(&mut app, 960, &mut elapsed_ms);

    let compact_at = after_third + Duration::from_secs(1);
    app.notices_mut().upsert_at(
        Notice::new(
            "compact.queued",
            NoticeSeverity::Info,
            "Queued /compact for after the current turn.",
        )
        .with_action_hint("Esc to cancel"),
        compact_at,
    );
    recorder.capture_animated(&mut app, 1_800, &mut elapsed_ms);

    _ = app.notices_mut().remove_at("compact.queued", compact_at);
    recorder.capture_animated(&mut app, 960, &mut elapsed_ms);

    recorder.finish("tui/notice-bar", FEATURE_ANIMATED_ZOOM)
}

fn build_inspector_preview() -> AnimatedPreview {
    let mut recorder =
        FrameRecorder::new(PREVIEW_COLS, 22, "ox - /doctor inspector", mocha_canvas());
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Check environment, plugin, and hook health before releasing.",
        "Run `/doctor` to inspect offline environment, config, plugin, and hook checks inline.",
        CONTEXT_TOKENS_26_PCT,
    );

    _ = app.open_doctor_overlay();
    app.apply_doctor_result(
        1,
        Ok(DoctorReport {
            checks: vec![
                DoctorCheck {
                    name: "environment".to_owned(),
                    status: DoctorCheckStatus::Pass,
                    summary: format!("ox {}, rustc 1.96.0", env!("CARGO_PKG_VERSION")),
                    details: vec!["cwd: /workspace/oxide-code".to_owned()],
                },
                DoctorCheck {
                    name: "config".to_owned(),
                    status: DoctorCheckStatus::Pass,
                    summary: "~/.config/ox/config.toml (valid)".to_owned(),
                    details: vec!["theme: catppuccin-mocha, preset: nerd".to_owned()],
                },
                DoctorCheck {
                    name: "catalog".to_owned(),
                    status: DoctorCheckStatus::Pass,
                    summary: "3 providers configured, 12 models available".to_owned(),
                    details: vec!["providers: anthropic, openai, google".to_owned()],
                },
                DoctorCheck {
                    name: "plugins".to_owned(),
                    status: DoctorCheckStatus::Warn,
                    summary: "1 plugin degraded (ox-plugin-mcp)".to_owned(),
                    details: vec![
                        "ox-plugin-mcp/github: handshake timed out after 5s".to_owned(),
                        "Hint: run /plugin and press r to restart the service".to_owned(),
                    ],
                },
                DoctorCheck {
                    name: "hooks".to_owned(),
                    status: DoctorCheckStatus::Fail,
                    summary: "1 hook script not executable".to_owned(),
                    details: vec![
                        "~/.config/ox/hooks/pre-tool-guard.sh: permission denied".to_owned(),
                        "Fix: chmod +x ~/.config/ox/hooks/pre-tool-guard.sh".to_owned(),
                    ],
                },
            ],
        }),
    );

    // Auto-focused on the first warning (`plugins`), collapsed.
    recorder.capture(&mut app, 1_400);

    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    recorder.capture(&mut app, 1_100);

    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture(&mut app, 2_200);

    _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    recorder.capture(&mut app, 900);

    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture(&mut app, 2_200);

    recorder.finish("tui/inspector", FEATURE_ANIMATED_ZOOM)
}

fn build_task_strip_preview() -> AnimatedPreview {
    let mut recorder =
        FrameRecorder::new(PREVIEW_COLS, 18, "ox - background tasks", mocha_canvas());
    let mut app = base_app(mocha_theme(), false);
    let mut tui_config = app.tui_config().clone();
    tui_config.tasks.max_visible = 3;
    app = app.with_tui_config(tui_config);

    apply_completed_turn(
        &mut app,
        "Fan out review, tests, docs, and benchmark checks in parallel.",
        "Spawned background subagents and plugin tasks below the composer. Press `Down` to inspect.",
        CONTEXT_TOKENS_26_PCT,
    );

    seed_task_strip_tasks(&mut app);

    recorder.capture_spinner_ticks(&mut app, 4, SPINNER_FRAME_MS);

    _ = app.focus_task_strip();
    recorder.capture_spinner_ticks(&mut app, 4, SPINNER_FRAME_MS);

    for _ in 0..4 {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        recorder.capture_spinner_ticks(&mut app, 4, SPINNER_FRAME_MS);
    }

    for _ in 0..4 {
        _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        recorder.capture_spinner_ticks(&mut app, 3, SPINNER_FRAME_MS);
    }

    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture_spinner_ticks(&mut app, 12, SPINNER_FRAME_MS);

    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !app.is_task_strip_focused(),
        "closing task detail view should leave the task strip unfocused"
    );
    recorder.capture_spinner_ticks(&mut app, 6, SPINNER_FRAME_MS);

    assert_eq!(
        app.spinner_tick() % 6,
        0,
        "task-strip spinner tick must land on a multiple of the 6-frame spinner cycle"
    );

    recorder.finish("tui/task-strip", FEATURE_ANIMATED_ZOOM)
}

#[derive(Clone, Copy)]
pub(crate) struct TeammateSeed<'a> {
    pub(crate) name: &'a str,
    pub(crate) description: &'a str,
    pub(crate) profile: Option<&'a str>,
    pub(crate) model: &'a str,
    pub(crate) turns: usize,
    pub(crate) session_id: &'a str,
}

pub(crate) struct TeammateToolCall<'a> {
    pub(crate) call_id: &'a str,
    pub(crate) tool_name: &'a str,
    pub(crate) arguments: serde_json::Value,
    pub(crate) summary: &'a str,
    pub(crate) content: &'a str,
    pub(crate) display: ToolDisplay,
}

pub(crate) fn spawn_running_teammate(app: &mut App, seed: TeammateSeed<'_>, started_at: Instant) {
    app.apply_team_event_at(
        TeamEvent::Spawned(TeammateSnapshot {
            name: seed.name.to_owned(),
            description: seed.description.to_owned(),
            profile: seed.profile.map(str::to_owned),
            model: seed.model.to_owned(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: seed.turns,
            session_id: Some(seed.session_id.to_owned()),
        }),
        started_at,
    );
}

pub(crate) fn apply_teammate_tool_call(
    app: &mut App,
    teammate: &str,
    call: TeammateToolCall<'_>,
    at: Instant,
) {
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: teammate.to_owned(),
            event: AgentEvent::ToolCallStart {
                id: call.call_id.to_owned(),
                name: call.tool_name.to_owned(),
                arguments: call.arguments,
                summary: Some(call.summary.to_owned()),
            },
        },
        at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: teammate.to_owned(),
            event: AgentEvent::ToolResult {
                call_id: call.call_id.to_owned(),
                name: call.tool_name.to_owned(),
                content: call.content.to_owned(),
                is_error: false,
                display: serde_json::to_value(call.display).ok(),
            },
        },
        at,
    );
}

fn seed_task_strip_tasks(app: &mut App) {
    let origin = Instant::now();
    let now = origin + Duration::from_secs(65);
    app.set_task_clock_override(Some(now));

    let anthropic = showcase_model(SHOWCASE_MODEL_ANTHROPIC).display_name();
    let openai = showcase_model(SHOWCASE_MODEL_OPENAI).display_name();
    let google = showcase_model(SHOWCASE_MODEL_GOOGLE).display_name();

    let t_bench = origin;
    let t_tester = origin + Duration::from_secs(23);
    let t_plugin = origin + Duration::from_secs(38);
    let t_reviewer = origin + Duration::from_secs(47);
    let t_docs = origin + Duration::from_secs(54);

    seed_reviewer_task(app, google, t_reviewer);
    seed_tester_task(app, openai, t_tester);

    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "doc-writer",
            description: "Tighten docs/reference/tui/tui.md",
            profile: Some("doc-writer"),
            model: anthropic,
            turns: 1,
            session_id: "s-sub-docs",
        },
        t_docs,
    );

    app.apply_plugin_task_event_at(
        PluginTaskEvent::Started {
            plugin_name: "ox-plugin-bash".to_owned(),
            params: TaskStartedParams {
                task_id: "cargo-clippy".to_owned(),
                kind: "bash".to_owned(),
                label: "clippy-all".to_owned(),
                description: Some("cargo clippy --all-targets -- -D warnings".to_owned()),
                output_path: None,
                agent_id: None,
                session_id: None,
            },
        },
        t_plugin,
    );

    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "bench",
            description: "Startup and RSS benchmark passed (18.4ms, 14.2 MiB)",
            profile: None,
            model: google,
            turns: 1,
            session_id: "s-sub-bench",
        },
        t_bench,
    );
    app.apply_team_event_at(
        TeamEvent::StateChanged {
            name: "bench".to_owned(),
            model: google.to_owned(),
            state: TeammateState::Completed,
            turns: 1,
            session_id: Some("s-sub-bench".to_owned()),
        },
        t_bench + Duration::from_secs(34),
    );
}

fn seed_reviewer_task(app: &mut App, model: &str, started_at: Instant) {
    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "reviewer",
            description: "Audit diff pane and inspector focus transitions",
            profile: None,
            model,
            turns: 2,
            session_id: "s-sub-reviewer",
        },
        started_at,
    );
    apply_teammate_tool_call(
        app,
        "reviewer",
        TeammateToolCall {
            call_id: "rev_read_1",
            tool_name: "read",
            arguments: json!({ "path": "crates/ox-tui/src/app/tasks.rs" }),
            summary: "crates/ox-tui/src/app/tasks.rs",
            content: "Checked focus_task_strip and open_task_preview_selected",
            display: ToolDisplay::default()
                .with_summary("crates/ox-tui/src/app/tasks.rs")
                .with_preview("84 lines")
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".to_owned()),
                    title: None,
                    start_line: Some(655),
                    content: "pub fn focus_task_strip(&mut self) -> bool { ... }".to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
        },
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "reviewer".to_owned(),
            event: AgentEvent::TextDelta(
                "Verified TaskPreview focus restore and scroll bounds.".to_owned(),
            ),
        },
        started_at,
    );
}

fn seed_tester_task(app: &mut App, model: &str, started_at: Instant) {
    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "tester",
            description: "Run cargo test -p ox-tui render::ui",
            profile: Some("tester"),
            model,
            turns: 1,
            session_id: "s-sub-tester",
        },
        started_at,
    );
    apply_teammate_tool_call(
        app,
        "tester",
        TeammateToolCall {
            call_id: "test_bash_1",
            tool_name: "bash",
            arguments: json!({ "command": "cargo test -p ox-tui render::ui" }),
            summary: "cargo test -p ox-tui render::ui",
            content: "test result: ok. 42 passed; 0 failed",
            display: ToolDisplay::default()
                .with_summary("cargo test -p ox-tui render::ui")
                .with_preview("42 passed")
                .with_block(DisplayBlock::Text {
                    title: None,
                    content: "test result: ok. 42 passed; 0 failed".to_owned(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }),
        },
        started_at,
    );
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    use super::*;

    #[test]
    fn find_text_center_handles_empty_missing_ascii_and_wide_prefixes() {
        let mut recorder = FrameRecorder::new(40, 4, "test", mocha_canvas());
        assert_eq!(recorder.find_text_center("Context"), None);

        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 4));
        buf.set_string(2, 1, "1 Overview  7 Context", Style::default());
        buf.set_string(0, 2, "日本語 · Context", Style::default());
        recorder.last_buffer = Some(buf);

        assert_eq!(recorder.find_text_center(""), None);
        assert_eq!(recorder.find_text_center("Missing"), None);

        // Row 1: "1 Overview  7 " is 14 cols => "Context" spans cols 16..=22, center = 19.
        assert_eq!(recorder.find_text_center("Context"), Some((19, 1)));

        // Row 2: "日本語" spans cols 0..=5 (center = 2), and "· Context" spans cols 7..=15 (center = 11).
        assert_eq!(recorder.find_text_center("日本語"), Some((2, 2)));
        assert_eq!(recorder.find_text_center("· Context"), Some((11, 2)));
    }
}
