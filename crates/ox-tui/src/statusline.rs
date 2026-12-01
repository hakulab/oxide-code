//! Dual-mode TUI statusline: built-in configurable segments and external ANSI command mode.

use std::io::Write as _;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde::{Deserialize, Serialize};

use crate::app::{App, AppStatus};
use crate::theme::{RenderCtx, Theme};

/// Default percentage threshold where context usage transitions from ok to warning.
const DEFAULT_CONTEXT_WARN_PCT: u8 = 50;
/// Default percentage threshold where context usage transitions from warning to error.
const DEFAULT_CONTEXT_ERROR_PCT: u8 = 80;

/// Percentage thresholds controlling context usage color tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextThresholds {
    /// Percentage at or above which context usage uses the warning style.
    pub warn_pct: u8,
    /// Percentage at or above which context usage uses the error style.
    pub error_pct: u8,
}

impl Default for ContextThresholds {
    fn default() -> Self {
        Self {
            warn_pct: DEFAULT_CONTEXT_WARN_PCT,
            error_pct: DEFAULT_CONTEXT_ERROR_PCT,
        }
    }
}

/// Built-in or command-backed segment rendered in segment mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSegment {
    /// Active model identifier.
    Model,
    /// Context token usage with 3-tier color thresholds.
    Context,
    /// Tool expansion indicator (shown only when expanded).
    Expanded,
    /// Active agent status (shown only when busy).
    Status,
    /// Output of an external command rendered as a single segment.
    Command(Vec<String>),
}

/// Configuration for the TUI statusline.
///
/// When `command` is set, its stdout (with ANSI SGR styling) replaces the built-in segment layout.
/// Otherwise, `left` and `right` segments are rendered with clean spacing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    /// Full external command replacement (`statusline.command`).
    pub command: Option<Vec<String>>,
    /// Left-aligned segments in built-in segment mode.
    #[serde(default = "default_left_segments")]
    pub left: Vec<StatusSegment>,
    /// Right-aligned segments in built-in segment mode.
    #[serde(default = "default_right_segments")]
    pub right: Vec<StatusSegment>,
    /// Percentage thresholds for context usage color tiers.
    #[serde(default)]
    pub context_thresholds: ContextThresholds,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            command: None,
            left: default_left_segments(),
            right: default_right_segments(),
            context_thresholds: ContextThresholds::default(),
        }
    }
}

impl StatusLineConfig {
    /// Creates a statusline configuration that replaces the entire bar with an external command.
    #[must_use]
    pub fn with_command(command: Vec<String>) -> Self {
        Self {
            command: Some(command),
            ..Self::default()
        }
    }

    /// Creates a built-in segment configuration with custom left and right segment lists.
    #[must_use]
    pub const fn with_segments(left: Vec<StatusSegment>, right: Vec<StatusSegment>) -> Self {
        Self {
            command: None,
            left,
            right,
            context_thresholds: ContextThresholds {
                warn_pct: DEFAULT_CONTEXT_WARN_PCT,
                error_pct: DEFAULT_CONTEXT_ERROR_PCT,
            },
        }
    }

    /// Overrides the context usage color thresholds.
    #[must_use]
    pub const fn with_context_thresholds(mut self, thresholds: ContextThresholds) -> Self {
        self.context_thresholds = thresholds;
        self
    }
}

fn default_left_segments() -> Vec<StatusSegment> {
    vec![StatusSegment::Model, StatusSegment::Context]
}

fn default_right_segments() -> Vec<StatusSegment> {
    vec![StatusSegment::Expanded, StatusSegment::Status]
}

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
    /// Cumulative tokens used in the session.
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

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&payload)
            .with_context(|| format!("write stdin to `{program}`"))?;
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
    /// Active model identifier.
    pub model: &'a str,
    /// Active working directory path, if configured.
    pub cwd: Option<&'a str>,
    /// Cumulative tokens used in the session.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub context_window: Option<u64>,
    /// Current agent activity state.
    pub status: &'a AppStatus,
    /// Whether collapsible tool details are expanded.
    pub expanded: bool,
    /// Available statusline width in terminal cells.
    pub width: u16,
    /// Cached stdout from an external statusline command, if any.
    pub external_output: Option<&'a str>,
}

impl<'a> StatusContext<'a> {
    /// Builds a [`StatusContext`] from `app`, `ctx`, and `width`.
    #[must_use]
    pub fn from_app(app: &'a App, ctx: RenderCtx<'_>, width: u16) -> Self {
        let usage = app.usage();
        Self {
            model: app.model(),
            cwd: app.cwd(),
            used_tokens: usage.input_tokens.saturating_add(usage.output_tokens),
            context_window: app.context_window(),
            status: app.status(),
            expanded: ctx.expanded,
            width,
            external_output: app.external_statusline(),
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
        let left_spans = render_segments(
            &self.config.left,
            self.config.context_thresholds,
            ctx,
            theme,
        );
        let right_spans = render_segments(
            &self.config.right,
            self.config.context_thresholds,
            ctx,
            theme,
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
    let widget = Paragraph::new(line).style(ctx.theme.status_bar);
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

fn render_segments(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some(span) = render_segment(segment, thresholds, ctx, theme) else {
            continue;
        };
        if !first {
            out.push(Span::styled("  ", theme.muted));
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
) -> Option<Span<'static>> {
    match segment {
        StatusSegment::Model => Some(Span::styled(
            ctx.model.to_owned(),
            theme.status_bar.add_modifier(Modifier::BOLD),
        )),

        StatusSegment::Context => Some(render_context_segment(thresholds, ctx, theme)),

        StatusSegment::Expanded => ctx.expanded.then(|| Span::styled("expanded", theme.muted)),

        StatusSegment::Status => match ctx.status {
            AppStatus::Idle => None,
            AppStatus::Thinking => Some(Span::styled("thinking", theme.tool_running)),
            AppStatus::Streaming => Some(Span::styled("streaming", theme.tool_ok)),
            AppStatus::RunningTool(name) => Some(Span::styled(name.clone(), theme.tool_running)),
        },

        StatusSegment::Command(cmd) => {
            let input = ctx.to_input();
            let output = run_statusline_command(cmd, &input).ok()?;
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
) -> Span<'static> {
    let used_label = format_tokens_k(ctx.used_tokens);

    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let window_label = format_tokens_k(window);
        let style = if pct >= u64::from(thresholds.error_pct) {
            theme.tool_error
        } else if pct >= u64::from(thresholds.warn_pct) {
            theme.tool_running
        } else {
            theme.tool_ok
        };
        Span::styled(format!("Ctx: {pct}% ({used_label}/{window_label})"), style)
    } else {
        Span::styled(format!("Ctx: {used_label}"), theme.status_bar)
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
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus bold, dim,
/// italic, underline, and reset modifiers. Unknown or incomplete escape sequences are skipped.
#[must_use]
pub fn parse_ansi_line(input: &str) -> Line<'static> {
    let line = input.lines().next().unwrap_or_default();
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut style = Style::default();
    let mut text_start = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if i > text_start {
                spans.push(Span::styled(line[text_start..i].to_owned(), style));
            }
            let seq_start = i + 2;
            let mut j = seq_start;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() {
                if bytes[j] == b'm' {
                    apply_sgr(&mut style, &line[seq_start..j]);
                }
                i = j + 1;
                text_start = i;
            } else {
                // Incomplete CSI sequence at end of line
                text_start = bytes.len();
                break;
            }
        } else {
            i += 1;
        }
    }

    if text_start < bytes.len() {
        spans.push(Span::styled(line[text_start..].to_owned(), style));
    }

    Line::from(spans)
}

fn apply_sgr(style: &mut Style, params: &str) {
    if params.is_empty() {
        *style = Style::default();
        return;
    }

    let codes: Vec<u16> = params
        .split(';')
        .map(|part| part.parse::<u16>().unwrap_or(0))
        .collect();

    let mut idx = 0;
    while idx < codes.len() {
        match codes[idx] {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            30..=37 => *style = style.fg(ansi_basic_color(codes[idx] - 30, false)),
            39 => *style = style.fg(Color::Reset),
            40..=47 => *style = style.bg(ansi_basic_color(codes[idx] - 40, false)),
            49 => *style = style.bg(Color::Reset),
            90..=97 => *style = style.fg(ansi_basic_color(codes[idx] - 90, true)),
            100..=107 => *style = style.bg(ansi_basic_color(codes[idx] - 100, true)),

            38 | 48 => {
                let is_fg = codes[idx] == 38;
                if let Some((color, consumed)) = parse_extended_color(&codes[idx + 1..]) {
                    *style = if is_fg {
                        style.fg(color)
                    } else {
                        style.bg(color)
                    };
                    idx += consumed;
                }
            }

            _ => {}
        }
        idx += 1;
    }
}

fn parse_extended_color(rest: &[u16]) -> Option<(Color, usize)> {
    match rest.first().copied() {
        Some(5) => {
            let index = u8::try_from(*rest.get(1)?).ok()?;
            Some((Color::Indexed(index), 2))
        }

        Some(2) => {
            let r = u8::try_from(*rest.get(1)?).ok()?;
            let g = u8::try_from(*rest.get(2)?).ok()?;
            let b = u8::try_from(*rest.get(3)?).ok()?;
            Some((Color::Rgb(r, g, b), 4))
        }

        _ => None,
    }
}

const fn ansi_basic_color(offset: u16, bright: bool) -> Color {
    match (offset, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        _ => Color::White,
    }
}

#[cfg(test)]
mod tests {
    use ox_core::agent::AgentEvent;
    use ox_core::client::Usage;
    use ratatui::style::{Color, Modifier, Style};

    use crate::app::App;
    use crate::theme::{RenderCtx, Theme};

    use super::{
        ContextInput, ContextThresholds, ModelInput, StatusLineConfig, StatusLineInput,
        StatusSegment, WorkspaceInput, build_statusline, parse_ansi_line, run_statusline_command,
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

        app.submit_user_message("hi".into());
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
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 1% (1.5k/100k)");
        assert_eq!(ctx_span.style, theme.tool_ok);

        // >= 50%: warning
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 50_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 51% (51k/100k)");
        assert_eq!(ctx_span.style, theme.tool_running);

        // >= 80%: error
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 30_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let ctx_span = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(ctx_span.content.as_ref(), "Ctx: 81% (81k/100k)");
        assert_eq!(ctx_span.style, theme.tool_error);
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
        assert_eq!(warn_span.content.as_ref(), "Ctx: 25% (25k/100k)");
        assert_eq!(warn_span.style, theme.tool_running);

        // 45% triggers error under custom thresholds
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 20_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        let err_line = build_statusline(&app, render_ctx(&theme, false), 80);
        let err_span = err_line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Ctx:"))
            .expect("context span");
        assert_eq!(err_span.content.as_ref(), "Ctx: 45% (45k/100k)");
        assert_eq!(err_span.style, theme.tool_error);

        // Serde defaults populate 50 / 80 when omitted
        let parsed: StatusLineConfig = toml::from_str("").expect("deserialize empty config");
        assert_eq!(parsed.context_thresholds, ContextThresholds::default());
    }

    #[test]
    fn build_statusline_supports_command_segment_and_full_external_mode() {
        let theme = Theme::default();
        let app = App::new("m").with_statusline(StatusLineConfig::with_segments(
            vec![StatusSegment::Command(vec![
                "printf".into(),
                "custom-seg".into(),
            ])],
            vec![],
        ));
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("custom-seg"));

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
        assert_eq!(ext_line.spans[1].style, Style::default());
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
        assert_eq!(line.spans[4].style, Style::default());
    }
}
