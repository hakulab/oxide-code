//! Statusline layout, segment, and context usage threshold configuration.

use serde::{Deserialize, Serialize};

use crate::protocol::ThemeStyle;

const DEFAULT_CONTEXT_WARN_PCT: u8 = 50;
const DEFAULT_CONTEXT_ERROR_PCT: u8 = 80;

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
    /// Alternating pill backgrounds joined by powerline chevron transitions.
    Powerline,
}

/// Underlying segment kind carried by [`StatusSegment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusSegmentKind {
    /// Active model display name or wire model identifier.
    Model,
    /// Active [`SessionMode`](crate::protocol::SessionMode) execution posture.
    Mode,
    /// Context token usage with configurable color thresholds.
    Context,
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

    /// Creates a built-in `context` segment.
    pub fn context() -> Self {
        Self::new(StatusSegmentKind::Context)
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
                StatusSegmentKind::Mode => 80,
                StatusSegmentKind::Status => 60,
                StatusSegmentKind::Context => 50,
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
            | StatusSegmentKind::Context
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
    Context,
    Expanded,
    Status,
}

impl BuiltinSegmentName {
    const fn into_kind(self) -> StatusSegmentKind {
        match self {
            Self::Model => StatusSegmentKind::Model,
            Self::Mode => StatusSegmentKind::Mode,
            Self::Context => StatusSegmentKind::Context,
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
            StatusSegmentKind::Context => (Some(BuiltinSegmentName::Context), None),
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
pub struct StatusLineConfig {
    /// Visual layout style (see [`StatusLineStyle`]).
    #[serde(default)]
    pub style: StatusLineStyle,
    /// Left-aligned segments.
    #[serde(default = "default_left_segments")]
    pub left: Vec<StatusSegment>,
    /// Right-aligned segments.
    #[serde(default = "default_right_segments")]
    pub right: Vec<StatusSegment>,
    /// Percentage thresholds for context usage color tiers.
    #[serde(default)]
    pub context_thresholds: ContextThresholds,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            style: StatusLineStyle::Pill,
            left: default_left_segments(),
            right: default_right_segments(),
            context_thresholds: ContextThresholds::default(),
        }
    }
}

impl StatusLineConfig {
    /// Creates a configuration with custom left and right segment lists.
    pub const fn with_segments(left: Vec<StatusSegment>, right: Vec<StatusSegment>) -> Self {
        Self {
            style: StatusLineStyle::Pill,
            left,
            right,
            context_thresholds: ContextThresholds {
                warn_pct: DEFAULT_CONTEXT_WARN_PCT,
                error_pct: DEFAULT_CONTEXT_ERROR_PCT,
            },
        }
    }

    /// Overrides the statusline visual layout style.
    #[must_use]
    pub const fn with_style(mut self, style: StatusLineStyle) -> Self {
        self.style = style;
        self
    }
}

fn default_left_segments() -> Vec<StatusSegment> {
    vec![
        StatusSegment::model(),
        StatusSegment::mode(),
        StatusSegment::context(),
    ]
}

fn default_right_segments() -> Vec<StatusSegment> {
    vec![StatusSegment::expanded()]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{StatusLineConfig, StatusSegment};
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
            vec![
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
            ]
        );
        assert_eq!(
            cfg.right,
            vec![
                StatusSegment::expanded().with_style(ThemeStyle {
                    fg: Some("yellow".into()),
                    ..ThemeStyle::default()
                }),
                StatusSegment::status(),
            ]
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

        assert_eq!(cfg.left[0].priority, Some(120));
        assert_eq!(cfg.left[0].effective_priority(), 120);
        assert!(!cfg.left[0].has_style_override());
        assert_eq!(cfg.left[1], StatusSegment::context());
        assert_eq!(cfg.left[1].priority, None);
        assert_eq!(cfg.left[1].effective_priority(), 50);
        assert_eq!(cfg.left[2].priority, Some(-5));
        assert_eq!(cfg.left[2].effective_priority(), -5);
        assert!(cfg.left[2].has_style_override());
        assert_eq!(cfg.left[3].priority, None);
        assert_eq!(cfg.left[3].effective_priority(), 40);
        assert_eq!(cfg.right[0].priority, Some(90));
        assert_eq!(cfg.right[0].effective_priority(), 90);
        assert_eq!(cfg.right[1].priority, None);
        assert_eq!(cfg.right[1].effective_priority(), 60);
        assert_eq!(StatusSegment::model().effective_priority(), 100);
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
            default_cfg.left,
            vec![
                StatusSegment::model(),
                StatusSegment::mode(),
                StatusSegment::context(),
            ]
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
        assert_eq!(
            cfg.left,
            vec![
                StatusSegment::mode(),
                StatusSegment::mode(),
                StatusSegment::mode().with_priority(95),
            ]
        );
        assert_eq!(cfg.left[2].effective_priority(), 95);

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
    fn status_segment_rejects_invalid_and_ambiguous_objects() {
        for raw in [
            json!({ "left": ["unknown"] }),
            json!({ "left": [{ "segment": "unknown", "fg": "red" }] }),
            json!({ "left": [{ "segment": "model", "command": ["echo", "hi"] }] }),
            json!({ "left": [{ "fg": "#ffffff" }] }),
        ] {
            let result = serde_json::from_value::<StatusLineConfig>(raw.clone());
            assert!(result.is_err(), "expected error for {raw}");
        }
    }
}
