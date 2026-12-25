//! Plugin-backed and external-command TUI statusline wire types and rendering.

mod config;

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use ox_core::context::effective_context_tokens;
pub use ox_protocol::tui::{
    ContextInput, HitRegionAction, MAX_HIT_REGIONS, ModelInput, StatusLineInput, StatusLineOutput,
    SurfaceHitRegion, ThemeInput, TranscriptViewHintsInput,
};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

pub use self::config::StatusLineConfig;
use crate::app::{App, AppStatus};
use crate::input::keymap::{CommandId, Keymap};
use crate::render::hit_map::{HitMap, HitTarget, StatuslineSlashCommand};
use crate::render::plugin_render::{
    glyphs_input_from_config, parse_single_ansi_line, theme_style_from_style,
};
use crate::style::theme::Theme;

pub const MAX_EXTERNAL_STATUSLINE_LINES: usize = 4;
const MAX_STATUSLINE_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatuslineHitRegion {
    pub(crate) local_area: Rect,
    pub(crate) target: HitTarget,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RenderedStatusline {
    lines: Vec<Line<'static>>,
    regions: Vec<StatuslineHitRegion>,
}

impl RenderedStatusline {
    #[must_use]
    pub(crate) fn from_output(output: &StatusLineOutput) -> Self {
        let lines = parse_ansi_lines(&output.lines);
        let regions = parse_statusline_regions(&output.regions, lines.len());
        Self { lines, regions }
    }

    #[must_use]
    pub(crate) fn from_lines(lines: Vec<Line<'static>>) -> Self {
        Self {
            lines,
            regions: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }

    #[must_use]
    pub(crate) fn regions(&self) -> &[StatuslineHitRegion] {
        &self.regions
    }
}

pub fn theme_input_from_theme(theme: &Theme) -> ThemeInput {
    let success = theme
        .diff
        .added
        .fg
        .or(theme.code.string.fg)
        .map(|fg| theme_style_from_style(Style::default().fg(fg)));
    ThemeInput {
        status_bar: Some(theme_style_from_style(theme.chrome.status_bar)),
        muted: Some(theme_style_from_style(theme.chrome.muted)),
        border: Some(theme_style_from_style(theme.chrome.border)),
        border_focused: Some(theme_style_from_style(theme.chrome.border_focused)),
        selected: Some(theme_style_from_style(theme.overlay.selected)),
        tool_ok: Some(theme_style_from_style(theme.tool.ok)),
        success,
        tool_running: Some(theme_style_from_style(theme.tool.running)),
        tool_error: Some(theme_style_from_style(theme.tool.error)),
        model: theme.statusline.model.map(theme_style_from_style),
        expanded: theme.statusline.expanded.map(theme_style_from_style),
        command: theme.statusline.command.map(theme_style_from_style),
    }
}

pub fn statusline_input_from_app(app: &App, width: u16) -> StatusLineInput {
    let cwd = app.cwd().map_or_else(
        || {
            std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        },
        str::to_owned,
    );
    let status = match app.status() {
        AppStatus::Idle => "idle".to_owned(),
        AppStatus::Thinking => "thinking".to_owned(),
        AppStatus::Streaming => "streaming".to_owned(),
        AppStatus::RunningTool(name) => format!("tool:{name}"),
        AppStatus::Compacting { .. } => "compacting".to_owned(),
    };
    let display_name =
        (!app.model_display_name().is_empty()).then(|| app.model_display_name().to_owned());
    let active_count = app.active_task_count();
    let active_tasks = (active_count > 0).then(|| u32::try_from(active_count).unwrap_or(u32::MAX));
    let reasoning_effort = app.reasoning_effort().map(|effort| effort.to_string());
    let config = serde_json::to_value(&app.statusline().options).unwrap_or(Value::Null);

    let used_tokens = if app.latest_context_tokens() > 0 {
        app.latest_context_tokens()
    } else if !app.messages().is_empty() {
        effective_context_tokens(&app.session_context_snapshot())
    } else {
        0
    };

    let hints = TranscriptViewHintsInput {
        expand: compact_key_label(app.keymap(), CommandId::ToggleExpand),
        focus: compact_key_label(app.keymap(), CommandId::ToggleFocus),
    };
    let view_hints = (!hints.is_empty()).then_some(hints);

    StatusLineInput {
        cwd,
        model: ModelInput {
            id: app.model().to_owned(),
            display_name,
        },
        reasoning_effort,
        context: ContextInput {
            used_tokens,
            window_size: app.context_window(),
        },
        cost_usd: app.session_cost_usd(),
        output_tokens_per_sec: app.output_tokens_per_sec(),
        status,
        session_mode: app.visible_session_mode(),
        active_tasks,
        width,
        expanded: app.expanded(),
        transcript_view: Some(app.transcript_view()),
        view_hints,
        theme: theme_input_from_theme(app.theme()),
        glyphs: glyphs_input_from_config(&app.tui_config().glyphs),
        config,
    }
}

fn compact_key_label(keymap: &Keymap, cmd: CommandId) -> Option<String> {
    keymap
        .sequences_for(cmd)
        .into_iter()
        .map(|seq| {
            let chord_count = seq.len();
            let modifier_count: u32 = seq
                .chords()
                .iter()
                .map(|chord| chord.modifiers.bits().count_ones())
                .sum();
            let label = seq.to_string();
            let width = label.width();
            ((chord_count, modifier_count, width), label)
        })
        .min_by(|(a_key, a_label), (b_key, b_label)| {
            a_key.cmp(b_key).then_with(|| a_label.cmp(b_label))
        })
        .map(|(_, label)| label)
}

/// Runs a one-shot statusline command with `input` serialized as JSON on stdin and returns trimmed
/// stdout, terminating its process group if `timeout` elapses.
pub async fn run_statusline_command(
    command: &[String],
    input: &StatusLineInput,
    timeout: Duration,
) -> Result<String> {
    let Some((program, args)) = command.split_first() else {
        bail!("statusline command cannot be empty");
    };

    let payload = serde_json::to_vec(input).context("serialize statusline input")?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ProcessGroupChild::spawn(&mut cmd)
        .with_context(|| format!("spawn statusline command `{program}`"))?;

    let output = match child
        .wait_with_bounded_output(
            Some(&payload),
            Some(timeout),
            None,
            MAX_STATUSLINE_OUTPUT_BYTES,
        )
        .await
        .with_context(|| format!("wait for statusline command `{program}`"))?
    {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut => {
            bail!("statusline command `{program}` timed out after {timeout:?}");
        }
        ProcessOutput::Cancelled => {
            bail!("statusline command `{program}` was cancelled");
        }
    };

    if !output.status.success() {
        bail!(
            "statusline command `{program}` exited with {}",
            output.status
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

#[must_use]
pub(crate) fn statusline_height(app: &App) -> u16 {
    if !app.statusline().enabled {
        return 0;
    }
    let cached = app.statusline_lines();
    if cached.is_empty() {
        return 0;
    }
    u16::try_from(cached.len().min(MAX_EXTERNAL_STATUSLINE_LINES)).unwrap_or(1)
}

pub(crate) fn render_statusline_with_hits(
    app: &App,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    render_statusline_inner(app, frame, area, Some(hits));
}

pub fn render_statusline(app: &App, frame: &mut Frame, area: Rect) {
    render_statusline_inner(app, frame, area, None);
}

fn render_statusline_inner(app: &App, frame: &mut Frame, area: Rect, hits: Option<&mut HitMap>) {
    if area.height == 0 || area.width == 0 || !app.statusline().enabled {
        return;
    }
    let cached = app.statusline_lines();
    if cached.is_empty() {
        return;
    }
    let count = cached
        .len()
        .min(MAX_EXTERNAL_STATUSLINE_LINES)
        .min(usize::from(area.height));
    for (offset, line) in cached[..count].iter().enumerate() {
        let row_y = area
            .y
            .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        frame.render_widget(line, Rect::new(area.x, row_y, area.width, 1));
    }
    if let Some(hits) = hits {
        let rendered_area = Rect::new(
            area.x,
            area.y,
            area.width,
            u16::try_from(count).unwrap_or(area.height),
        );
        for region in app.statusline_regions() {
            hits.push_local(rendered_area, region.local_area, region.target);
        }
    }
}

/// Validates and maps plugin-supplied statusline hit regions to allowlisted host targets.
#[must_use]
pub(crate) fn parse_statusline_regions(
    regions: &[SurfaceHitRegion],
    line_count: usize,
) -> Vec<StatuslineHitRegion> {
    let max_rows = line_count.min(MAX_EXTERNAL_STATUSLINE_LINES);
    regions
        .iter()
        .take(MAX_HIT_REGIONS)
        .filter_map(|region| {
            if region.width == 0 || region.height == 0 || usize::from(region.row) >= max_rows {
                return None;
            }
            let target = match &region.action {
                HitRegionAction::SlashCommand { command } => {
                    HitTarget::StatuslineCommand(StatuslineSlashCommand::parse(command)?)
                }
            };
            Some(StatuslineHitRegion {
                local_area: Rect::new(region.col, region.row, region.width, region.height),
                target,
            })
        })
        .collect()
}

/// Parses up to `MAX_EXTERNAL_STATUSLINE_LINES` ANSI lines, dropping trailing empties and
/// falling back to raw text on parse errors.
#[must_use]
pub fn parse_ansi_lines<I, S>(lines: I) -> Vec<Line<'static>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut items: Vec<S> = lines
        .into_iter()
        .take(MAX_EXTERNAL_STATUSLINE_LINES)
        .collect();
    while items.last().is_some_and(|line| line.as_ref().is_empty()) {
        items.pop();
    }
    items
        .iter()
        .map(|line| parse_single_ansi_line(line.as_ref()))
        .collect()
}

#[cfg(test)]
mod tests;
