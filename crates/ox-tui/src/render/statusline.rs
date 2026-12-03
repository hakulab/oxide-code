//! Dual-mode TUI statusline: built-in configurable segments and external ANSI command mode.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write as _};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
pub use ox_core::config::{ContextThresholds, StatusLineConfig, StatusLineStyle, StatusSegment};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde::{Deserialize, Serialize};

use crate::app::{App, AppStatus};
use crate::style::theme::{RenderCtx, Theme};

/// Workspace metadata passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInput {
    /// Active working directory path.
    pub current_dir: String,
}

/// Model metadata passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInput {
    /// Active model identifier.
    pub id: String,
}

/// Context window usage passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInput {
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub window_size: Option<u64>,
}

/// JSON payload written to stdin of external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineInput {
    /// Active working directory path.
    pub cwd: String,
    /// Workspace details compatible with Claude Code statusline scripts.
    pub workspace: WorkspaceInput,
    /// Active model details.
    pub model: ModelInput,
    /// Context usage details.
    pub context: ContextInput,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    pub status: String,
}

/// Runs an external statusline command, passing `input` as JSON on stdin and returning stdout.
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
        .spawn()
        .with_context(|| format!("spawn statusline command `{program}`"))?;

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&payload)
        && err.kind() != ErrorKind::BrokenPipe
    {
        return Err(err).with_context(|| format!("write stdin to `{program}`"));
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for statusline command `{program}`"))?;

    if !output.status.success() {
        bail!(
            "statusline command `{program}` exited with {}",
            output.status
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

/// Snapshot of UI state passed to a [`StatusLineProvider`] during rendering.
#[derive(Debug, Clone)]
pub struct StatusContext<'a> {
    /// Active wire model identifier.
    pub model: &'a str,
    /// Human-friendly model display name shown in the built-in statusline.
    pub model_display: &'a str,
    /// Active working directory path, if configured.
    pub cwd: Option<&'a str>,
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub context_window: Option<u64>,
    /// Current agent activity state.
    pub status: &'a AppStatus,
    /// Whether collapsible tool details are expanded.
    pub expanded: bool,
    /// Available statusline width in terminal cells.
    pub width: u16,
    /// Separator placed between adjacent statusline segments.
    pub separator: &'a str,
    /// Whether ASCII-only fallback glyphs should be used instead of Unicode/Powerline symbols.
    pub ascii: bool,
    /// Cached stdout from an external statusline command, if any.
    pub external_output: Option<&'a str>,
    /// Cached stdout values for configured [`StatusSegment::Command`] entries.
    pub command_outputs: &'a BTreeMap<Vec<String>, String>,
}

impl<'a> StatusContext<'a> {
    /// Builds a [`StatusContext`] from `app`, `ctx`, and `width`.
    #[must_use]
    pub fn from_app(app: &'a App, ctx: RenderCtx<'_>, width: u16) -> Self {
        Self {
            model: app.model(),
            model_display: app.model_display_name(),
            cwd: app.cwd(),
            used_tokens: app.latest_context_tokens(),
            context_window: app.context_window(),
            status: app.status(),
            expanded: ctx.expanded,
            width,
            separator: app.tui_config().glyphs.status_separator.as_str(),
            ascii: app.tui_config().glyphs.is_ascii(),
            external_output: app.external_statusline(),
            command_outputs: app.command_segment_outputs(),
        }
    }

    /// Converts this snapshot into the JSON payload expected by external statusline commands.
    #[must_use]
    pub fn to_input(&self) -> StatusLineInput {
        let cwd = self.cwd.map_or_else(
            || {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            },
            str::to_owned,
        );
        let status = match self.status {
            AppStatus::Idle => "idle".to_owned(),
            AppStatus::Thinking => "thinking".to_owned(),
            AppStatus::Streaming => "streaming".to_owned(),
            AppStatus::RunningTool(name) => format!("tool:{name}"),
        };
        StatusLineInput {
            cwd: cwd.clone(),
            workspace: WorkspaceInput { current_dir: cwd },
            model: ModelInput {
                id: self.model.to_owned(),
            },
            context: ContextInput {
                used_tokens: self.used_tokens,
                window_size: self.context_window,
            },
            status,
        }
    }
}

/// Extension point for rendering the single-row TUI statusline.
///
/// The built-in [`SegmentStatusLine`] implements this trait as the default official provider,
/// alongside [`CommandStatusLine`] and custom plugin providers.
pub trait StatusLineProvider: std::fmt::Debug + Send + Sync {
    /// Renders a single Ratatui [`Line`] from `ctx` and `theme`.
    fn render(&self, ctx: &StatusContext<'_>, theme: &Theme) -> Line<'static>;
}

/// Built-in default [`StatusLineProvider`] rendering configurable left and right segments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SegmentStatusLine {
    /// Segment layout and context threshold configuration.
    pub config: StatusLineConfig,
}

impl SegmentStatusLine {
    /// Creates a [`SegmentStatusLine`] from `config`.
    #[must_use]
    pub const fn new(config: StatusLineConfig) -> Self {
        Self { config }
    }
}

impl StatusLineProvider for SegmentStatusLine {
    fn render(&self, ctx: &StatusContext<'_>, theme: &Theme) -> Line<'static> {
        match self.config.style {
            StatusLineStyle::Default => render_default_bar(&self.config, ctx, theme),
            StatusLineStyle::Compact => render_compact_bar(&self.config, ctx, theme),
            StatusLineStyle::Powerline => render_powerline_bar(&self.config, ctx, theme),
        }
    }
}

/// External command [`StatusLineProvider`] that renders ANSI SGR output from a user command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStatusLine {
    /// Command and arguments invoked when no cached output is provided.
    pub command: Vec<String>,
}

impl CommandStatusLine {
    /// Creates a [`CommandStatusLine`] for `command`.
    #[must_use]
    pub const fn new(command: Vec<String>) -> Self {
        Self { command }
    }
}

impl StatusLineProvider for CommandStatusLine {
    fn render(&self, ctx: &StatusContext<'_>, _theme: &Theme) -> Line<'static> {
        if let Some(raw) = ctx.external_output {
            return parse_ansi_line(raw);
        }
        let input = ctx.to_input();
        run_statusline_command(&self.command, &input)
            .map(|raw| parse_ansi_line(&raw))
            .unwrap_or_default()
    }
}

/// Renders the statusline for `app` into `area`.
pub fn render_statusline(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let line = build_statusline(app, ctx, area.width);
    let widget = Paragraph::new(line).style(ctx.theme.chrome.status_bar);
    frame.render_widget(widget, area);
}

/// Builds a single Ratatui [`Line`] for the current statusline mode and state.
#[must_use]
pub fn build_statusline(app: &App, ctx: RenderCtx<'_>, width: u16) -> Line<'static> {
    let status_ctx = StatusContext::from_app(app, ctx, width);
    if let Some(command) = app.statusline().command.as_ref()
        && status_ctx.external_output.is_some()
    {
        return CommandStatusLine::new(command.clone()).render(&status_ctx, ctx.theme);
    }
    SegmentStatusLine::new(app.statusline().clone()).render(&status_ctx, ctx.theme)
}

fn render_default_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let left_spans = render_segments(
        &config.left,
        config.context_thresholds,
        ctx,
        theme,
        ctx.separator,
        false,
    );
    let right_spans = render_segments(
        &config.right,
        config.context_thresholds,
        ctx,
        theme,
        ctx.separator,
        false,
    );

    let mut spans = Vec::new();
    spans.push(Span::raw(" "));
    spans.extend(left_spans);

    if !right_spans.is_empty() {
        let left_width: usize = spans.iter().map(Span::width).sum();
        let right_width: usize = right_spans.iter().map(Span::width).sum();
        let total = usize::from(ctx.width);
        let pad = total
            .saturating_sub(left_width)
            .saturating_sub(right_width)
            .saturating_sub(1);
        spans.push(Span::raw(" ".repeat(pad.max(2))));
        spans.extend(right_spans);
    }

    Line::from(spans)
}

fn render_compact_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let left_spans = render_segments(
        &config.left,
        config.context_thresholds,
        ctx,
        theme,
        " ",
        true,
    );
    let right_spans = render_segments(
        &config.right,
        config.context_thresholds,
        ctx,
        theme,
        " ",
        true,
    );

    let mut spans = left_spans;
    if !right_spans.is_empty() {
        let left_width: usize = spans.iter().map(Span::width).sum();
        let right_width: usize = right_spans.iter().map(Span::width).sum();
        let total = usize::from(ctx.width);
        let pad = total.saturating_sub(left_width).saturating_sub(right_width);
        spans.push(Span::raw(" ".repeat(pad.max(1))));
        spans.extend(right_spans);
    }

    Line::from(spans)
}

fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let left_items: Vec<Span<'static>> = config
        .left
        .iter()
        .filter_map(|seg| render_segment(seg, config.context_thresholds, ctx, theme, false))
        .collect();
    let right_items: Vec<Span<'static>> = config
        .right
        .iter()
        .filter_map(|seg| render_segment(seg, config.context_thresholds, ctx, theme, false))
        .collect();

    let left_chevron = if ctx.ascii { ">" } else { "\u{e0b0}" };
    let right_chevron = if ctx.ascii { "<" } else { "\u{e0b2}" };

    let mut spans = build_powerline_left(&left_items, left_chevron, theme);
    let right_spans = build_powerline_right(&right_items, right_chevron, theme);

    if !right_spans.is_empty() {
        let left_width: usize = spans.iter().map(Span::width).sum();
        let right_width: usize = right_spans.iter().map(Span::width).sum();
        let total = usize::from(ctx.width);
        let pad = total.saturating_sub(left_width).saturating_sub(right_width);
        spans.push(Span::styled(
            " ".repeat(pad.max(1)),
            theme.chrome.status_bar,
        ));
        spans.extend(right_spans);
    }

    Line::from(spans)
}

fn powerline_pill_style(index: usize, theme: &Theme) -> Style {
    if index.is_multiple_of(2) {
        theme.overlay.selected
    } else {
        theme.chrome.status_bar
    }
}

fn apply_pill_bg(span: &Span<'static>, pill_style: Style) -> Span<'static> {
    let style = match pill_style.bg {
        Some(bg) => span.style.bg(bg),
        None => span.style,
    };
    Span::styled(span.content.clone(), style)
}

fn chevron_style(from_style: Style, to_style: Style) -> Style {
    let mut style = Style::default();
    if let Some(fg) = from_style.bg {
        style = style.fg(fg);
    }
    if let Some(bg) = to_style.bg {
        style = style.bg(bg);
    }
    style
}

fn build_powerline_left(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let next_bg = if idx + 1 < items.len() {
            powerline_pill_style(idx + 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill));
        out.push(Span::styled(" ", pill));
        out.push(Span::styled(chevron, chevron_style(pill, next_bg)));
    }
    out
}

fn build_powerline_right(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let prev_bg = if idx > 0 {
            powerline_pill_style(idx - 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(chevron, chevron_style(pill, prev_bg)));
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill));
        out.push(Span::styled(" ", pill));
    }
    out
}

fn render_segments(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
    separator: &str,
    compact: bool,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some(span) = render_segment(segment, thresholds, ctx, theme, compact) else {
            continue;
        };
        if !first {
            out.push(Span::styled(separator.to_owned(), theme.chrome.muted));
        }
        out.push(span);
        first = false;
    }

    out
}

fn render_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
    compact: bool,
) -> Option<Span<'static>> {
    match segment {
        StatusSegment::Model => Some(Span::styled(
            ctx.model_display.to_owned(),
            theme.chrome.status_bar.add_modifier(Modifier::BOLD),
        )),

        StatusSegment::Context => Some(render_context_segment(thresholds, ctx, theme, compact)),

        StatusSegment::Expanded => ctx
            .expanded
            .then(|| Span::styled("expanded", theme.chrome.muted)),

        StatusSegment::Status => match ctx.status {
            AppStatus::Idle => None,
            AppStatus::Thinking => Some(Span::styled("thinking", theme.tool.running)),
            AppStatus::Streaming => Some(Span::styled("streaming", theme.tool.ok)),
            AppStatus::RunningTool(name) => Some(Span::styled(name.clone(), theme.tool.running)),
        },

        StatusSegment::Command(cmd) => {
            let output = ctx.command_outputs.get(cmd)?;
            let first_line = output.lines().next().unwrap_or_default().trim();
            if first_line.is_empty() {
                None
            } else {
                Some(Span::raw(first_line.to_owned()))
            }
        }
    }
}

fn render_context_segment(
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
    compact: bool,
) -> Span<'static> {
    let used_label = format_tokens_k(ctx.used_tokens);

    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let style = if pct >= u64::from(thresholds.error_pct) {
            theme.tool.error
        } else if pct >= u64::from(thresholds.warn_pct) {
            theme.tool.running
        } else {
            theme.tool.ok
        };
        let label = if compact {
            format!("{pct}%")
        } else {
            format!("Ctx: {pct}%")
        };
        Span::styled(label, style)
    } else {
        let label = if compact {
            used_label
        } else {
            format!("Ctx: {used_label}")
        };
        Span::styled(label, theme.chrome.status_bar)
    }
}

fn format_tokens_k(tokens: u64) -> String {
    if tokens == 0 {
        return "0k".to_owned();
    }
    if tokens.is_multiple_of(1000) {
        return format!("{}k", tokens / 1000);
    }
    let whole = tokens / 1000;
    let tenths = (tokens % 1000) / 100;
    if whole >= 10 || tenths == 0 {
        format!("{whole}k")
    } else {
        format!("{whole}.{tenths}k")
    }
}

/// Parses the first line of an ANSI SGR-styled string into a Ratatui [`Line`].
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus standard
/// SGR modifiers and resets. Falls back to raw text if ANSI parsing fails.
#[must_use]
pub fn parse_ansi_line(input: &str) -> Line<'static> {
    let first_line = input.lines().next().unwrap_or_default();
    ansi_to_tui::IntoText::into_text(&first_line)
        .ok()
        .and_then(|text| text.lines.into_iter().next())
        .unwrap_or_else(|| Line::raw(first_line.to_owned()))
}

#[cfg(test)]
mod tests {
    use ox_core::agent::AgentEvent;
    use ox_core::client::Usage;
    use ratatui::style::{Color, Modifier, Style};

    use crate::app::App;
    use crate::style::theme::{RenderCtx, Theme};

    use super::{
        ContextInput, ContextThresholds, ModelInput, StatusLineConfig, StatusLineInput,
        StatusLineStyle, StatusSegment, WorkspaceInput, build_statusline, parse_ansi_line,
        run_statusline_command,
    };

    fn render_ctx(theme: &Theme, expanded: bool) -> RenderCtx<'_> {
        RenderCtx {
            width: 80,
            theme,
            expanded,
        }
    }

    #[test]
    fn default_config_uses_model_context_and_busy_status_segments() {
        let cfg = StatusLineConfig::default();
        assert_eq!(cfg.command, None);
        assert_eq!(cfg.left, vec![StatusSegment::Model, StatusSegment::Context]);
        assert_eq!(
            cfg.right,
            vec![StatusSegment::Expanded, StatusSegment::Status]
        );
    }

    #[test]
    fn with_command_and_with_segments_construct_expected_configs() {
        let cmd_cfg = StatusLineConfig::with_command(vec!["my-statusline".into()]);
        assert_eq!(cmd_cfg.command, Some(vec!["my-statusline".into()]));

        let seg_cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::Context, StatusSegment::Model],
            vec![StatusSegment::Status],
        );
        assert_eq!(seg_cfg.command, None);
        assert_eq!(
            seg_cfg.left,
            vec![StatusSegment::Context, StatusSegment::Model]
        );
        assert_eq!(seg_cfg.right, vec![StatusSegment::Status]);
    }

    #[test]
    fn run_statusline_command_passes_json_and_reads_stdout() {
        let input = StatusLineInput {
            cwd: "/tmp/repo".into(),
            workspace: WorkspaceInput {
                current_dir: "/tmp/repo".into(),
            },
            model: ModelInput {
                id: "gemini-4-hydrogen".into(),
            },
            context: ContextInput {
                used_tokens: 12_000,
                window_size: Some(200_000),
            },
            status: "idle".into(),
        };

        let out = run_statusline_command(&["cat".into()], &input).expect("run cat");
        let parsed: StatusLineInput = serde_json::from_str(&out).expect("parse echoed json");
        assert_eq!(parsed, input);
    }

    #[test]
    fn run_statusline_command_ignores_broken_pipe_when_child_exits_early() {
        let input = StatusLineInput {
            cwd: format!("/tmp/{}", "a".repeat(128 * 1024)),
            workspace: WorkspaceInput {
                current_dir: "/tmp".into(),
            },
            model: ModelInput { id: "m".into() },
            context: ContextInput {
                used_tokens: 0,
                window_size: None,
            },
            status: "idle".into(),
        };

        let out = run_statusline_command(
            &[
                "sh".into(),
                "-c".into(),
                "exec <&-; printf 'fast-ok'".into(),
            ],
            &input,
        )
        .expect("broken pipe on stdin should be ignored");
        assert_eq!(out, "fast-ok");
    }

    #[test]
    fn run_statusline_command_rejects_empty_and_failing_commands() {
        let input = StatusLineInput {
            cwd: "/tmp".into(),
            workspace: WorkspaceInput {
                current_dir: "/tmp".into(),
            },
            model: ModelInput { id: "m".into() },
            context: ContextInput {
                used_tokens: 0,
                window_size: None,
            },
            status: "idle".into(),
        };

        assert!(run_statusline_command(&[], &input).is_err());
        assert!(run_statusline_command(&["false".into()], &input).is_err());
    }

    #[test]
    fn build_statusline_renders_minimal_idle_and_busy_states() {
        let theme = Theme::default();
        let mut app = App::new("gemini-4-hydrogen");

        let idle_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let idle_text: String = idle_line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(idle_text.contains("gemini-4-hydrogen"));
        assert!(idle_text.contains("Ctx: 0k"));
        assert!(!idle_text.contains("idle"));
        assert!(!idle_text.contains("expanded"));

        app.submit_user_message("hi".into(), Vec::new());
        let thinking_line = build_statusline(&app, render_ctx(&theme, true), 80);
        let thinking_text: String = thinking_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(thinking_text.contains("expanded"));
        assert!(thinking_text.contains("thinking"));

        app.apply_agent_event(AgentEvent::TextDelta("hello".into()));
        let streaming_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let streaming_text: String = streaming_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(streaming_text.contains("streaming"));

        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "t1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
        });
        let tool_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let tool_text: String = tool_line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(tool_text.contains("read"));
    }

    #[test]
    fn build_statusline_applies_context_three_tier_thresholds() {
        let theme = Theme::default();

        // < 50%: ok
        let mut app = App::new("m").with_context_window(100_000);
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 1_500,
            output_tokens: 0,
            ..Usage::default()
        }));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 1%");
        assert_eq!(ctx_span.style, theme.tool.ok);

        // >= 50%: warning
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 51_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 51%");
        assert_eq!(ctx_span.style, theme.tool.running);

        // >= 80%: error
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 81_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 81%");
        assert_eq!(ctx_span.style, theme.tool.error);
    }

    #[test]
    fn build_statusline_uses_latest_turn_context_fill_and_resets_on_compaction() {
        use ox_core::compaction::CompactionTrigger;

        let theme = Theme::default();
        let mut app = App::new("m").with_context_window(100_000);

        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 40_000,
            output_tokens: 5_000,
            cache_read_tokens: 10_000,
            ..Usage::default()
        }));
        // Latest context fill is input + output + cache_read + cache_write = 55_000 (55%).
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 55%");

        // A subsequent smaller turn replaces latest_context_tokens rather than accumulating.
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 19_000,
            output_tokens: 1_000,
            ..Usage::default()
        }));
        assert_eq!(app.latest_context_tokens(), 20_000);
        assert_eq!(app.usage().input_tokens, 59_000);
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 20%");

        // Compaction resets latest_context_tokens to 0.
        app.apply_agent_event(AgentEvent::Compacted {
            before_messages: 10,
            after_messages: 3,
            summary_chars: 420,
            trigger: CompactionTrigger::Manual,
        });
        assert_eq!(app.latest_context_tokens(), 0);
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 0%");
    }

    #[test]
    fn build_statusline_respects_custom_context_thresholds() {
        let theme = Theme::default();
        let config = StatusLineConfig::default().with_context_thresholds(ContextThresholds {
            warn_pct: 20,
            error_pct: 40,
        });
        let mut app = App::new("m")
            .with_context_window(100_000)
            .with_statusline(config);

        // 25% triggers warning under custom thresholds
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 25_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let warn_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let warn_span = warn_line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(warn_span.content.as_ref(), "Ctx: 25%");
        assert_eq!(warn_span.style, theme.tool.running);

        // 45% triggers error under custom thresholds
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 45_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let err_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let err_span = err_line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(err_span.content.as_ref(), "Ctx: 45%");
        assert_eq!(err_span.style, theme.tool.error);

        // Serde defaults populate 50 / 80 when omitted
        let parsed: StatusLineConfig = toml::from_str("").expect("deserialize empty config");
        assert_eq!(parsed.context_thresholds, ContextThresholds::default());
    }

    #[test]
    fn build_statusline_supports_cached_command_segment_and_full_external_mode() {
        let theme = Theme::default();
        let cmd = vec!["nonexistent-statusline-binary-must-not-spawn".into()];
        let mut app = App::new("m").with_statusline(StatusLineConfig::with_segments(
            vec![StatusSegment::Command(cmd.clone())],
            vec![],
        ));

        // Before async refresh populates the cache, rendering does not spawn the command.
        let uncached_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let uncached_text: String = uncached_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(uncached_text.trim(), "");

        // Once cached, rendering reads the cached first line without spawning a subprocess.
        app.set_command_segment_output(cmd, Some("custom-seg\nsecond-line".into()));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("custom-seg"));
        assert!(!text.contains("second-line"));

        let mut ext_app = App::new("m")
            .with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));
        ext_app.set_external_statusline(Some("\x1b[1;32mok\x1b[0m plain".into()));
        let ext_line = build_statusline(&ext_app, render_ctx(&theme, false), 80);
        assert_eq!(ext_line.spans.len(), 2);
        assert_eq!(ext_line.spans[0].content.as_ref(), "ok");
        assert_eq!(
            ext_line.spans[0].style,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        );
        assert_eq!(ext_line.spans[1].content.as_ref(), " plain");
        assert_eq!(ext_line.spans[1].style, Style::reset());
    }

    #[test]
    fn parse_ansi_line_handles_sgr_colors_modifiers_and_incomplete_sequences() {
        let line = parse_ansi_line(concat!(
            "\x1b[1;2;3;4;31;44m",
            "hi",
            "\x1b[22;23;24;39;49m",
            " mid ",
            "\x1b[38;5;208;48;2;10;20;30m",
            "rgb",
            "\x1b[92;100m",
            "br",
            "\x1b[m",
            " end",
            "\x1b[38;5",
        ));
        assert_eq!(line.spans.len(), 5);
        assert_eq!(line.spans[0].content.as_ref(), "hi");
        assert_eq!(
            line.spans[0].style,
            Style::default()
                .fg(Color::Red)
                .bg(Color::Blue)
                .add_modifier(
                    Modifier::BOLD | Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED
                )
        );
        let cleared = Modifier::BOLD | Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED;
        assert_eq!(line.spans[1].content.as_ref(), " mid ");
        assert_eq!(
            line.spans[1].style,
            Style::default()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .remove_modifier(cleared)
        );
        assert_eq!(line.spans[2].content.as_ref(), "rgb");
        assert_eq!(
            line.spans[2].style,
            Style::default()
                .fg(Color::Indexed(208))
                .bg(Color::Rgb(10, 20, 30))
                .remove_modifier(cleared)
        );
        assert_eq!(line.spans[3].content.as_ref(), "br");
        assert_eq!(
            line.spans[3].style,
            Style::default()
                .fg(Color::LightGreen)
                .bg(Color::DarkGray)
                .remove_modifier(cleared)
        );
        assert_eq!(line.spans[4].content.as_ref(), " end");
        assert_eq!(line.spans[4].style, Style::reset());
    }

    #[test]
    fn build_statusline_supports_compact_and_powerline_styles() {
        let theme = Theme::default();

        // Compact style: no leading space, single-space separator, short context label.
        let mut compact_app = App::new("gemini-4")
            .with_context_window(100_000)
            .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Compact));
        compact_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 25_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        compact_app.submit_user_message("hi".into(), Vec::new());

        let compact_line = build_statusline(&compact_app, render_ctx(&theme, false), 40);
        let compact_text: String = compact_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(compact_text.starts_with("gemini-4 25%"));
        assert!(!compact_text.contains("Ctx:"));
        assert!(compact_text.ends_with("thinking"));

        // Powerline style (Unicode): pill backgrounds and powerline chevrons.
        let mut pl_app = App::new("gemini-4")
            .with_context_window(100_000)
            .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Powerline));
        pl_app.submit_user_message("hi".into(), Vec::new());
        let pl_line = build_statusline(&pl_app, render_ctx(&theme, false), 60);
        let pl_text: String = pl_line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(pl_text.contains('\u{e0b0}'));
        assert!(pl_text.contains('\u{e0b2}'));
        assert!(pl_text.contains("gemini-4"));
        assert!(pl_text.contains("thinking"));

        // Powerline style (ASCII fallback): '>' and '<' chevrons.
        let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
        let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
        let mut ascii_app = App::new("gemini-4")
            .with_tui_config(ascii_tui)
            .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Powerline));
        ascii_app.submit_user_message("hi".into(), Vec::new());
        let ascii_line = build_statusline(&ascii_app, render_ctx(&theme, false), 60);
        let ascii_text: String = ascii_line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(ascii_text.contains('>'));
        assert!(ascii_text.contains('<'));
        assert!(!ascii_text.contains('\u{e0b0}'));
        assert!(!ascii_text.contains('\u{e0b2}'));

        // Serde deserialization for all three styles.
        let parsed_compact: StatusLineConfig =
            toml::from_str("style = \"compact\"").expect("parse compact");
        assert_eq!(parsed_compact.style, StatusLineStyle::Compact);
        let parsed_powerline: StatusLineConfig =
            toml::from_str("style = \"powerline\"").expect("parse powerline");
        assert_eq!(parsed_powerline.style, StatusLineStyle::Powerline);

        // Narrow widths (width = 5 and width = 0) never panic and keep at least 1-space gap.
        for width in [5_u16, 0_u16] {
            let narrow_compact = build_statusline(&compact_app, render_ctx(&theme, false), width);
            let narrow_compact_text: String = narrow_compact
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert!(narrow_compact_text.contains("gemini-4"));
            assert!(narrow_compact_text.contains("thinking"));

            let narrow_pl = build_statusline(&pl_app, render_ctx(&theme, false), width);
            let narrow_pl_text: String =
                narrow_pl.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(narrow_pl_text.contains("gemini-4"));
            assert!(narrow_pl_text.contains("thinking"));
        }
    }

    #[test]
    fn parse_ansi_line_handles_empty_and_multiline_inputs() {
        let empty = parse_ansi_line("");
        assert_eq!(
            empty
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            ""
        );

        let multi = parse_ansi_line(concat!("\x1b[32m", "first\nsecond"));
        assert_eq!(multi.spans.len(), 1);
        assert_eq!(multi.spans[0].content.as_ref(), "first");
        assert_eq!(multi.spans[0].style, Style::default().fg(Color::Green));
    }
}
