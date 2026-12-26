//! Statusline layout, segment, and context usage threshold configuration.

use serde::{Deserialize, Serialize};

use crate::protocol::ThemeStyle;

const DEFAULT_CONTEXT_WARN_PCT: u8 = 50;
const DEFAULT_CONTEXT_ERROR_PCT: u8 = 80;

/// Maximum number of statusline rows rendered (matching `ox-tui`'s
/// `MAX_EXTERNAL_STATUSLINE_LINES`).
pub const MAX_STATUSLINE_ROWS: usize = 4;

/// Formatting style for the built-in `dir` segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirStyle {
    /// Last path component only (`~` for `$HOME`, `/` at filesystem root).
    #[default]
    Basename,
    /// Fish-shell style abbreviated ancestor directories with a full final component.
    Fish,
    /// Path relative to the enclosing Git repository root, falling back to [`Self::Basename`].
    RelativeToGit,
    /// Full path with `$HOME` contracted to `~`.
    Full,
}

/// Configuration for the built-in `dir` segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirConfig {
    /// Path formatting style.
    #[serde(default)]
    pub style: DirStyle,
    /// Optional maximum trailing path components to keep.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
}

/// Configuration for the built-in `git` segment.
#[expect(
    clippy::struct_excessive_bools,
    reason = "TOML configuration struct exposes independent boolean display flags"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConfig {
    /// Show working tree status markers (`+`, `!`, `?`, `=`).
    #[serde(default = "default_true")]
    pub show_status: bool,
    /// Show numeric file counts beside working tree status markers (`+2 !3 ?1 =1`).
    #[serde(default = "default_true")]
    pub show_counts: bool,
    /// Show ahead / behind upstream commit counts.
    #[serde(default = "default_true")]
    pub show_ahead_behind: bool,
    /// Include untracked files (`?`) in working tree status.
    #[serde(default = "default_true")]
    pub show_untracked: bool,
    /// Show a linked worktree indicator when inside a secondary Git worktree.
    #[serde(default = "default_true")]
    pub show_worktree: bool,
    /// Optional maximum branch display width before truncation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_branch_len: Option<usize>,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            show_status: true,
            show_counts: true,
            show_ahead_behind: true,
            show_untracked: true,
            show_worktree: true,
            max_branch_len: None,
        }
    }
}

/// Display mode for the built-in `cost` segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostDisplayMode {
    /// Cumulative estimated spend for the current session.
    #[default]
    Session,
    /// Cumulative estimated spend for the current local calendar day.
    Today,
    /// Both session spend and current local calendar day spend.
    SessionAndToday,
}

/// Configuration for the built-in `cost` segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostConfig {
    /// Cost display mode.
    #[serde(default)]
    pub mode: CostDisplayMode,
}

/// Display options for the built-in `expanded` segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandedConfig {
    /// Show compact transcript view shortcut hints in `normal` view mode.
    #[serde(default = "default_true")]
    pub show_hint: bool,
}

impl Default for ExpandedConfig {
    fn default() -> Self {
        Self { show_hint: true }
    }
}

const fn default_true() -> bool {
    true
}

/// Left and right segment groups for a single statusline row.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineRow {
    /// Left-aligned segments on this row.
    #[serde(default)]
    pub left: Vec<StatusSegment>,
    /// Right-aligned segments on this row.
    #[serde(default)]
    pub right: Vec<StatusSegment>,
    /// Optional per-row visual layout style override (defaults to [`StatusLineConfig::style`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<StatusLineStyle>,
}

impl StatusLineRow {
    /// Creates a row with `left` and `right` segment lists and no style override.
    pub const fn new(left: Vec<StatusSegment>, right: Vec<StatusSegment>) -> Self {
        Self {
            left,
            right,
            style: None,
        }
    }

    /// Overrides the visual layout style for this row.
    #[must_use]
    pub const fn with_style(mut self, style: StatusLineStyle) -> Self {
        self.style = Some(style);
        self
    }
}

/// Percentage thresholds controlling context usage color tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextThresholds {
    /// Percentage at or above which context usage uses the warning style.
    #[serde(default = "default_warn_pct")]
    pub warn_pct: u8,
    /// Percentage at or above which context usage uses the error style.
    #[serde(default = "default_error_pct")]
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

const fn default_warn_pct() -> u8 {
    DEFAULT_CONTEXT_WARN_PCT
}

const fn default_error_pct() -> u8 {
    DEFAULT_CONTEXT_ERROR_PCT
}

/// Visual layout style for the statusline.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusLineStyle {
    /// Rounded pill badges with theme-derived backgrounds and semantic icons.
    #[default]
    Pill,
    /// Spaced segments with a clean accent model label and theme separator.
    Plain,
    /// Semantic segment backgrounds joined by powerline chevron transitions.
    Powerline,
}

/// Underlying segment kind carried by [`StatusSegment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusSegmentKind {
    /// Active model display name or wire model identifier.
    Model,
    /// Active [`SessionMode`](crate::protocol::SessionMode) execution posture.
    Mode,
    /// Current working directory formatted according to [`DirConfig`].
    Dir,
    /// Git branch and working-tree status summary.
    Git,
    /// Context token usage with configurable color thresholds.
    Context,
    /// Estimated session cost in USD (omitted when unset or under `$0.005`).
    Cost,
    /// Tool expansion indicator (shown only when expanded).
    Expanded,
    /// Active agent status (shown only when busy).
    Status,
    /// Output of an external command rendered as a single segment.
    Command(Vec<String>),
}

/// Built-in or command-backed segment rendered in the statusline.
///
/// Deserializes from a built-in segment name string or an object specifying `segment` or `command`
/// with optional [`ThemeStyle`] fields and a `priority` override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SegmentRepr", into = "SegmentRepr")]
pub struct StatusSegment {
    /// Underlying segment kind.
    pub kind: StatusSegmentKind,
    /// Per-segment foreground, background, and modifier overrides.
    pub style: ThemeStyle,
    /// Optional layout priority override (higher values survive narrower widths longer).
    pub priority: Option<i32>,
}

impl StatusSegment {
    /// Creates a segment of `kind` with default style and priority.
    pub fn new(kind: StatusSegmentKind) -> Self {
        Self {
            kind,
            style: ThemeStyle::default(),
            priority: None,
        }
    }

    /// Creates a built-in `model` segment.
    pub fn model() -> Self {
        Self::new(StatusSegmentKind::Model)
    }

    /// Creates a built-in `mode` segment.
    pub fn mode() -> Self {
        Self::new(StatusSegmentKind::Mode)
    }

    /// Creates a built-in `dir` segment.
    pub fn dir() -> Self {
        Self::new(StatusSegmentKind::Dir)
    }

    /// Creates a built-in `git` segment.
    pub fn git() -> Self {
        Self::new(StatusSegmentKind::Git)
    }

    /// Creates a built-in `context` segment.
    pub fn context() -> Self {
        Self::new(StatusSegmentKind::Context)
    }

    /// Creates a built-in `cost` segment.
    pub fn cost() -> Self {
        Self::new(StatusSegmentKind::Cost)
    }

    /// Creates a built-in `expanded` segment.
    pub fn expanded() -> Self {
        Self::new(StatusSegmentKind::Expanded)
    }

    /// Creates a built-in `status` segment.
    pub fn status() -> Self {
        Self::new(StatusSegmentKind::Status)
    }

    /// Creates a command-backed segment.
    pub fn command_segment(argv: Vec<String>) -> Self {
        Self::new(StatusSegmentKind::Command(argv))
    }

    /// Attaches per-segment style overrides.
    #[must_use]
    pub fn with_style(mut self, style: ThemeStyle) -> Self {
        self.style = style;
        self
    }

    /// Attaches an explicit layout priority override.
    #[must_use]
    pub const fn with_priority(mut self, priority: i32) -> Self {
        self.priority = Some(priority);
        self
    }

    /// Returns the effective layout priority, falling back to the segment kind's default.
    ///
    /// Higher values are kept longer and hidden last when horizontal space is tight.
    pub const fn effective_priority(&self) -> i32 {
        match self.priority {
            Some(priority) => priority,
            None => match self.kind {
                StatusSegmentKind::Model => 100,
                StatusSegmentKind::Mode | StatusSegmentKind::Dir => 80,
                StatusSegmentKind::Git => 70,
                StatusSegmentKind::Status => 60,
                StatusSegmentKind::Context => 50,
                StatusSegmentKind::Cost => 45,
                StatusSegmentKind::Command(_) => 40,
                StatusSegmentKind::Expanded => 10,
            },
        }
    }

    /// Returns the command argv if this segment is command-backed.
    pub fn command(&self) -> Option<&[String]> {
        match &self.kind {
            StatusSegmentKind::Command(cmd) => Some(cmd.as_slice()),
            StatusSegmentKind::Model
            | StatusSegmentKind::Mode
            | StatusSegmentKind::Dir
            | StatusSegmentKind::Git
            | StatusSegmentKind::Context
            | StatusSegmentKind::Cost
            | StatusSegmentKind::Expanded
            | StatusSegmentKind::Status => None,
        }
    }

    /// Returns `true` when any per-segment style override is configured.
    pub fn has_style_override(&self) -> bool {
        self.style != ThemeStyle::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BuiltinSegmentName {
    Model,
    #[serde(alias = "session_mode")]
    Mode,
    Dir,
    Git,
    Context,
    Cost,
    Expanded,
    Status,
}

impl BuiltinSegmentName {
    const fn into_kind(self) -> StatusSegmentKind {
        match self {
            Self::Model => StatusSegmentKind::Model,
            Self::Mode => StatusSegmentKind::Mode,
            Self::Dir => StatusSegmentKind::Dir,
            Self::Git => StatusSegmentKind::Git,
            Self::Context => StatusSegmentKind::Context,
            Self::Cost => StatusSegmentKind::Cost,
            Self::Expanded => StatusSegmentKind::Expanded,
            Self::Status => StatusSegmentKind::Status,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SegmentRepr {
    Builtin(BuiltinSegmentName),
    Object {
        #[serde(skip_serializing_if = "Option::is_none")]
        segment: Option<BuiltinSegmentName>,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<Vec<String>>,
        #[serde(flatten)]
        style: ThemeStyle,
        #[serde(skip_serializing_if = "Option::is_none")]
        priority: Option<i32>,
    },
}

impl From<StatusSegment> for SegmentRepr {
    fn from(seg: StatusSegment) -> Self {
        let is_bare = !seg.has_style_override() && seg.priority.is_none();
        let (segment, command) = match seg.kind {
            StatusSegmentKind::Model => (Some(BuiltinSegmentName::Model), None),
            StatusSegmentKind::Mode => (Some(BuiltinSegmentName::Mode), None),
            StatusSegmentKind::Dir => (Some(BuiltinSegmentName::Dir), None),
            StatusSegmentKind::Git => (Some(BuiltinSegmentName::Git), None),
            StatusSegmentKind::Context => (Some(BuiltinSegmentName::Context), None),
            StatusSegmentKind::Cost => (Some(BuiltinSegmentName::Cost), None),
            StatusSegmentKind::Expanded => (Some(BuiltinSegmentName::Expanded), None),
            StatusSegmentKind::Status => (Some(BuiltinSegmentName::Status), None),
            StatusSegmentKind::Command(cmd) => (None, Some(cmd)),
        };
        if let Some(name) = segment
            && is_bare
        {
            return Self::Builtin(name);
        }
        Self::Object {
            segment,
            command,
            style: seg.style,
            priority: seg.priority,
        }
    }
}

impl TryFrom<SegmentRepr> for StatusSegment {
    type Error = &'static str;

    fn try_from(repr: SegmentRepr) -> Result<Self, Self::Error> {
        match repr {
            SegmentRepr::Builtin(name) => Ok(Self::new(name.into_kind())),
            SegmentRepr::Object {
                segment,
                command,
                style,
                priority,
            } => {
                let kind = match (segment, command) {
                    (Some(name), None) => name.into_kind(),
                    (None, Some(cmd)) => StatusSegmentKind::Command(cmd),
                    (Some(_), Some(_)) => {
                        return Err(
                            "statusline segment cannot specify both `segment` and `command`",
                        );
                    }
                    (None, None) => {
                        return Err(
                            "statusline segment object must specify either `segment` or `command`",
                        );
                    }
                };
                Ok(Self {
                    kind,
                    style,
                    priority,
                })
            }
        }
    }
}

/// Configuration for the statusline plugin renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StatusLineConfigRepr", into = "StatusLineConfigRepr")]
pub struct StatusLineConfig {
    /// Visual layout style (see [`StatusLineStyle`]).
    pub style: StatusLineStyle,
    /// Single-row shorthand left-aligned segments (mutually exclusive with [`Self::rows`]).
    pub left: Option<Vec<StatusSegment>>,
    /// Single-row shorthand right-aligned segments (mutually exclusive with [`Self::rows`]).
    pub right: Option<Vec<StatusSegment>>,
    /// Explicit multi-row layout (up to [`MAX_STATUSLINE_ROWS`] rows, mutually exclusive with
    /// [`Self::left`] and [`Self::right`]).
    pub rows: Option<Vec<StatusLineRow>>,
    /// Percentage thresholds for context usage color tiers.
    pub context_thresholds: ContextThresholds,
    /// Formatting options for the built-in `dir` segment.
    pub dir: DirConfig,
    /// Display options for the built-in `git` segment.
    pub git: GitConfig,
    /// Display options for the built-in `cost` segment.
    pub cost: CostConfig,
    /// Display options for the built-in `expanded` segment.
    pub expanded: ExpandedConfig,
}

#[derive(Serialize, Deserialize)]
struct StatusLineConfigRepr {
    #[serde(default)]
    style: StatusLineStyle,
    #[serde(skip_serializing_if = "Option::is_none")]
    left: Option<Vec<StatusSegment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right: Option<Vec<StatusSegment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<StatusLineRow>>,
    #[serde(default)]
    context_thresholds: ContextThresholds,
    #[serde(default)]
    dir: DirConfig,
    #[serde(default)]
    git: GitConfig,
    #[serde(default)]
    cost: CostConfig,
    #[serde(default)]
    expanded: ExpandedConfig,
}

impl From<StatusLineConfig> for StatusLineConfigRepr {
    fn from(cfg: StatusLineConfig) -> Self {
        Self {
            style: cfg.style,
            left: cfg.left,
            right: cfg.right,
            rows: cfg.rows,
            context_thresholds: cfg.context_thresholds,
            dir: cfg.dir,
            git: cfg.git,
            cost: cfg.cost,
            expanded: cfg.expanded,
        }
    }
}

impl TryFrom<StatusLineConfigRepr> for StatusLineConfig {
    type Error = String;

    fn try_from(repr: StatusLineConfigRepr) -> Result<Self, Self::Error> {
        if repr.rows.is_some() && (repr.left.is_some() || repr.right.is_some()) {
            return Err(
                "statusline config cannot specify both `rows` and top-level `left` / `right`"
                    .to_owned(),
            );
        }
        if repr
            .rows
            .as_ref()
            .is_some_and(|rows| rows.len() > MAX_STATUSLINE_ROWS)
        {
            return Err(format!(
                "statusline `rows` supports at most {MAX_STATUSLINE_ROWS} rows"
            ));
        }
        Ok(Self {
            style: repr.style,
            left: repr.left,
            right: repr.right,
            rows: repr.rows,
            context_thresholds: repr.context_thresholds,
            dir: repr.dir,
            git: repr.git,
            cost: repr.cost,
            expanded: repr.expanded,
        })
    }
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            style: StatusLineStyle::Pill,
            left: None,
            right: None,
            rows: None,
            context_thresholds: ContextThresholds::default(),
            dir: DirConfig::default(),
            git: GitConfig::default(),
            cost: CostConfig::default(),
            expanded: ExpandedConfig::default(),
        }
    }
}

impl StatusLineConfig {
    /// Creates a single-row configuration with custom left and right segment lists.
    pub fn with_segments(left: Vec<StatusSegment>, right: Vec<StatusSegment>) -> Self {
        Self {
            left: Some(left),
            right: Some(right),
            ..Self::default()
        }
    }

    /// Creates a multi-row configuration with explicit `rows`.
    pub fn with_rows(rows: Vec<StatusLineRow>) -> Self {
        Self {
            rows: Some(rows),
            ..Self::default()
        }
    }

    /// Overrides the statusline visual layout style.
    #[must_use]
    pub const fn with_style(mut self, style: StatusLineStyle) -> Self {
        self.style = style;
        self
    }

    /// Returns the effective rows to render, clamped to [`MAX_STATUSLINE_ROWS`].
    pub fn resolved_rows(&self) -> Vec<StatusLineRow> {
        if let Some(rows) = &self.rows {
            return rows.iter().take(MAX_STATUSLINE_ROWS).cloned().collect();
        }
        vec![StatusLineRow::new(
            self.left.clone().unwrap_or_else(default_single_row_left),
            self.right.clone().unwrap_or_else(default_single_row_right),
        )]
    }
}

fn default_single_row_left() -> Vec<StatusSegment> {
    vec![
        StatusSegment::dir(),
        StatusSegment::git(),
        StatusSegment::model(),
        StatusSegment::context(),
        StatusSegment::cost(),
    ]
}

fn default_single_row_right() -> Vec<StatusSegment> {
    vec![StatusSegment::expanded()]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        CostConfig, CostDisplayMode, DirConfig, DirStyle, GitConfig, StatusLineConfig,
        StatusLineRow, StatusLineStyle, StatusSegment, default_single_row_left,
        default_single_row_right,
    };
    use crate::protocol::ThemeStyle;

    #[test]
    fn status_segment_roundtrips_styled_builtin_and_command_objects() {
        let raw = json!({
            "left": [
                { "segment": "model", "fg": "#1e1e2e", "bg": "#cba6f7", "bold": false, "italic": true },
                { "segment": "context" },
                { "command": ["git", "branch", "--show-current"], "fg": "#1e1e2e", "bg": "#a6e3a1", "dim": true, "underlined": true },
            ],
            "right": [
                { "segment": "expanded", "fg": "yellow" },
                "status",
            ],
        });
        let cfg: StatusLineConfig = serde_json::from_value(raw).expect("parse statusline config");
        assert_eq!(
            cfg.left,
            Some(vec![
                StatusSegment::model().with_style(ThemeStyle {
                    fg: Some("#1e1e2e".into()),
                    bg: Some("#cba6f7".into()),
                    bold: Some(false),
                    dim: None,
                    italic: Some(true),
                    underlined: None,
                }),
                StatusSegment::context(),
                StatusSegment::command_segment(vec![
                    "git".into(),
                    "branch".into(),
                    "--show-current".into(),
                ])
                .with_style(ThemeStyle {
                    fg: Some("#1e1e2e".into()),
                    bg: Some("#a6e3a1".into()),
                    bold: None,
                    dim: Some(true),
                    italic: None,
                    underlined: Some(true),
                }),
            ])
        );
        assert_eq!(
            cfg.right,
            Some(vec![
                StatusSegment::expanded().with_style(ThemeStyle {
                    fg: Some("yellow".into()),
                    ..ThemeStyle::default()
                }),
                StatusSegment::status(),
            ])
        );

        let serialized = serde_json::to_value(&cfg).expect("serialize statusline config");
        let reparsed: StatusLineConfig =
            serde_json::from_value(serialized).expect("reparse statusline config");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn status_segment_roundtrips_priority_and_serializes_bare_when_unset() {
        let raw = json!({
            "left": [
                { "segment": "model", "priority": 120 },
                { "segment": "context" },
                { "command": ["git", "branch"], "priority": -5, "fg": "green" },
                { "command": ["hostname"] },
            ],
            "right": [
                { "segment": "expanded", "priority": 90 },
                "status",
            ],
        });
        let cfg: StatusLineConfig = serde_json::from_value(raw).expect("parse statusline config");
        let left = cfg.left.as_ref().expect("left segments");
        let right = cfg.right.as_ref().expect("right segments");

        assert_eq!(left[0].priority, Some(120));
        assert_eq!(left[0].effective_priority(), 120);
        assert!(!left[0].has_style_override());
        assert_eq!(left[1], StatusSegment::context());
        assert_eq!(left[1].priority, None);
        assert_eq!(left[1].effective_priority(), 50);
        assert_eq!(left[2].priority, Some(-5));
        assert_eq!(left[2].effective_priority(), -5);
        assert!(left[2].has_style_override());
        assert_eq!(left[3].priority, None);
        assert_eq!(left[3].effective_priority(), 40);
        assert_eq!(right[0].priority, Some(90));
        assert_eq!(right[0].effective_priority(), 90);
        assert_eq!(right[1].priority, None);
        assert_eq!(right[1].effective_priority(), 60);
        assert_eq!(StatusSegment::model().effective_priority(), 100);
        assert_eq!(StatusSegment::dir().effective_priority(), 80);
        assert_eq!(StatusSegment::git().effective_priority(), 70);
        assert_eq!(StatusSegment::cost().effective_priority(), 45);
        assert_eq!(StatusSegment::expanded().effective_priority(), 10);

        let serialized = serde_json::to_value(&cfg).expect("serialize statusline config");
        assert_eq!(
            serialized["left"],
            json!([
                { "segment": "model", "priority": 120 },
                "context",
                { "command": ["git", "branch"], "fg": "green", "priority": -5 },
                { "command": ["hostname"] },
            ])
        );
        assert_eq!(
            serialized["right"],
            json!([
                { "segment": "expanded", "priority": 90 },
                "status",
            ])
        );

        let reparsed: StatusLineConfig =
            serde_json::from_value(serialized).expect("reparse statusline config");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn mode_segment_parses_canonical_name_and_session_mode_alias() {
        let default_cfg = StatusLineConfig::default();
        assert_eq!(
            default_cfg.resolved_rows(),
            vec![StatusLineRow::new(
                default_single_row_left(),
                default_single_row_right(),
            )]
        );
        assert_eq!(StatusSegment::mode().effective_priority(), 80);

        let raw = json!({
            "left": [
                "mode",
                "session_mode",
                { "segment": "session_mode", "priority": 95 },
            ],
            "right": [],
        });
        let cfg: StatusLineConfig = serde_json::from_value(raw).expect("parse mode segments");
        let left = cfg.left.as_ref().expect("left segments");
        assert_eq!(
            left,
            &vec![
                StatusSegment::mode(),
                StatusSegment::mode(),
                StatusSegment::mode().with_priority(95),
            ]
        );
        assert_eq!(left[2].effective_priority(), 95);

        let serialized = serde_json::to_value(&cfg).expect("serialize mode segments");
        assert_eq!(
            serialized["left"],
            json!([
                "mode",
                "mode",
                { "segment": "mode", "priority": 95 },
            ])
        );
    }

    #[test]
    fn multi_row_dir_git_cost_config_roundtrips_and_validates_constraints() {
        let raw = json!({
            "rows": [
                { "left": ["dir", "git"], "style": "plain" },
                { "left": ["model", "context", "cost"], "right": ["mode", "expanded"] },
            ],
            "dir": { "style": "fish", "max_depth": 3 },
            "git": {
                "show_status": true,
                "show_ahead_behind": false,
                "show_untracked": false,
                "show_worktree": true,
                "max_branch_len": 24,
            },
        });
        let cfg: StatusLineConfig = serde_json::from_value(raw).expect("parse multi-row config");

        assert_eq!(
            cfg.resolved_rows(),
            vec![
                StatusLineRow::new(vec![StatusSegment::dir(), StatusSegment::git()], vec![])
                    .with_style(StatusLineStyle::Plain),
                StatusLineRow::new(
                    vec![
                        StatusSegment::model(),
                        StatusSegment::context(),
                        StatusSegment::cost(),
                    ],
                    vec![StatusSegment::mode(), StatusSegment::expanded()],
                ),
            ]
        );
        assert_eq!(
            cfg.dir,
            DirConfig {
                style: DirStyle::Fish,
                max_depth: Some(3),
            }
        );
        assert_eq!(
            cfg.git,
            GitConfig {
                show_status: true,
                show_counts: true,
                show_ahead_behind: false,
                show_untracked: false,
                show_worktree: true,
                max_branch_len: Some(24),
            }
        );

        let serialized = serde_json::to_value(&cfg).expect("serialize multi-row config");
        let reparsed: StatusLineConfig =
            serde_json::from_value(serialized).expect("reparse multi-row config");
        assert_eq!(reparsed, cfg);

        // Partial single-row shorthand fills the omitted side from single-row defaults.
        let left_only: StatusLineConfig =
            serde_json::from_value(json!({ "left": ["model"] })).expect("left-only config");
        assert_eq!(
            left_only.resolved_rows(),
            vec![StatusLineRow::new(
                vec![StatusSegment::model()],
                vec![StatusSegment::expanded()],
            )]
        );
        let right_only: StatusLineConfig =
            serde_json::from_value(json!({ "right": ["status"] })).expect("right-only config");
        assert_eq!(
            right_only.resolved_rows(),
            vec![StatusLineRow::new(
                vec![
                    StatusSegment::dir(),
                    StatusSegment::git(),
                    StatusSegment::model(),
                    StatusSegment::context(),
                    StatusSegment::cost(),
                ],
                vec![StatusSegment::status()],
            )]
        );
    }

    #[test]
    fn git_config_defaults_show_worktree_to_true() {
        let default_git = GitConfig::default();
        assert!(default_git.show_worktree);

        let parsed: StatusLineConfig =
            serde_json::from_value(json!({})).expect("parse empty statusline config");
        assert!(parsed.git.show_worktree);

        let disabled: StatusLineConfig = serde_json::from_value(json!({
            "git": { "show_worktree": false }
        }))
        .expect("parse show_worktree=false");
        assert!(!disabled.git.show_worktree);
    }

    #[test]
    fn cost_config_mode_roundtrips_and_defaults_to_session() {
        let default_cfg: StatusLineConfig =
            serde_json::from_value(json!({})).expect("parse empty statusline config");
        assert_eq!(default_cfg.cost, CostConfig::default());
        assert_eq!(default_cfg.cost.mode, CostDisplayMode::Session);

        for (wire_mode, expected) in [
            ("session", CostDisplayMode::Session),
            ("today", CostDisplayMode::Today),
            ("session_and_today", CostDisplayMode::SessionAndToday),
        ] {
            let parsed: StatusLineConfig =
                serde_json::from_value(json!({ "cost": { "mode": wire_mode } }))
                    .expect("parse cost mode");
            assert_eq!(parsed.cost.mode, expected);

            let serialized = serde_json::to_value(&parsed).expect("serialize cost mode");
            assert_eq!(serialized["cost"]["mode"], json!(wire_mode));
            let reparsed: StatusLineConfig =
                serde_json::from_value(serialized).expect("reparse cost mode");
            assert_eq!(reparsed, parsed);
        }
    }

    #[test]
    fn status_segment_rejects_invalid_and_ambiguous_objects() {
        for raw in [
            json!({ "left": ["unknown"] }),
            json!({ "left": [{ "segment": "unknown", "fg": "red" }] }),
            json!({ "left": [{ "segment": "model", "command": ["echo", "hi"] }] }),
            json!({ "left": [{ "fg": "#ffffff" }] }),
            json!({ "left": ["model"], "rows": [{ "left": ["dir"] }] }),
            json!({ "right": ["expanded"], "rows": [{ "left": ["dir"] }] }),
            json!({
                "rows": [
                    { "left": ["dir"] },
                    { "left": ["git"] },
                    { "left": ["model"] },
                    { "left": ["context"] },
                    { "left": ["cost"] },
                ]
            }),
        ] {
            let result = serde_json::from_value::<StatusLineConfig>(raw.clone());
            assert!(result.is_err(), "expected error for {raw}");
        }
    }
}
