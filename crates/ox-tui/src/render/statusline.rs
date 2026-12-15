//! Plugin-backed and external-command TUI statusline wire types and rendering.

mod config;

use std::io::{ErrorKind, Write as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
pub use ox_protocol::tui::{
    ContextInput, ModelInput, StatusLineInput, StatusLineOutput, ThemeInput,
};
use ox_sys::process::ProcessGroupGuard;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use serde_json::Value;

use crate::app::{App, AppStatus};
use crate::render::plugin_render::{
    glyphs_input_from_config, parse_single_ansi_line, theme_style_from_style,
};
use crate::style::theme::Theme;

pub use self::config::StatusLineConfig;

/// Maximum number of lines rendered in the statusline bar.
pub const MAX_EXTERNAL_STATUSLINE_LINES: usize = 4;

/// Builds a [`ThemeInput`] from the active TUI [`Theme`].
pub fn theme_input_from_theme(theme: &Theme) -> ThemeInput {
    ThemeInput {
        status_bar: Some(theme_style_from_style(theme.chrome.status_bar)),
        muted: Some(theme_style_from_style(theme.chrome.muted)),
        border: Some(theme_style_from_style(theme.chrome.border)),
        border_focused: Some(theme_style_from_style(theme.chrome.border_focused)),
        selected: Some(theme_style_from_style(theme.overlay.selected)),
        tool_ok: Some(theme_style_from_style(theme.tool.ok)),
        tool_running: Some(theme_style_from_style(theme.tool.running)),
        tool_error: Some(theme_style_from_style(theme.tool.error)),
        model: theme.statusline.model.map(theme_style_from_style),
        expanded: theme.statusline.expanded.map(theme_style_from_style),
        command: theme.statusline.command.map(theme_style_from_style),
    }
}

/// Builds a [`StatusLineInput`] snapshot from `app` and the live terminal `width`.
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
    let active_count = app.active_subagent_count();
    let active_subagents =
        (active_count > 0).then(|| u32::try_from(active_count).unwrap_or(u32::MAX));
    let reasoning_effort = app.reasoning_effort().map(|effort| effort.to_string());
    let config = serde_json::to_value(&app.statusline().options).unwrap_or(Value::Null);

    StatusLineInput {
        cwd,
        model: ModelInput {
            id: app.model().to_owned(),
            display_name,
        },
        reasoning_effort,
        context: ContextInput {
            used_tokens: app.latest_context_tokens(),
            window_size: app.context_window(),
        },
        cost_usd: app.session_cost_usd(),
        output_tokens_per_sec: app.output_tokens_per_sec(),
        status,
        active_subagents,
        width,
        expanded: app.expanded(),
        theme: theme_input_from_theme(app.theme()),
        glyphs: glyphs_input_from_config(&app.tui_config().glyphs),
        config,
    }
}

/// Runs a one-shot external statusline command with `input` as JSON on stdin, returning stdout.
///
/// # Errors
///
/// Returns an error if `command` is empty, spawning fails, writing stdin fails, or the command
/// exits with a non-zero status.
pub fn run_statusline_command(command: &[String], input: &StatusLineInput) -> Result<String> {
    let Some((program, args)) = command.split_first() else {
        bail!("statusline command cannot be empty");
    };

    let payload = serde_json::to_vec(input).context("serialize statusline input")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawn statusline command `{program}`"))?;
    let mut pg_guard = ProcessGroupGuard::from_raw_pid(child.id());

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&payload)
        && err.kind() != ErrorKind::BrokenPipe
    {
        return Err(err).with_context(|| format!("write stdin to `{program}`"));
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for statusline command `{program}`"))?;
    pg_guard.disarm();

    if !output.status.success() {
        bail!(
            "statusline command `{program}` exited with {}",
            output.status
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

/// Computes the vertical row height required for the statusline bar.
///
/// Returns `0` when the statusline is disabled or no rendered lines are cached, collapsing the
/// slot completely. Otherwise returns the cached line count clamped to
/// `1..=MAX_EXTERNAL_STATUSLINE_LINES`.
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

/// Renders the cached statusline lines for `app` into `area`.
pub fn render_statusline(app: &App, frame: &mut Frame, area: Rect) {
    if area.height == 0 || !app.statusline().enabled {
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
}

/// Parses up to [`MAX_EXTERNAL_STATUSLINE_LINES`] ANSI SGR-styled lines into Ratatui [`Line`]s.
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus standard SGR
/// modifiers and resets. Drops empty trailing lines and falls back to raw text per line if ANSI
/// parsing fails.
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
