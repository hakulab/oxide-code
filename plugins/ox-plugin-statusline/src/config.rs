//! Statusline layout, segment, and context usage threshold configuration.

use std::fmt;

use serde::de::{self, IntoDeserializer as _, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// Optional per-segment foreground, background, and text modifier overrides.
///
/// Colors accept `#RRGGBB` hex strings or named ANSI colors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentStyle {
    /// Foreground color (`#RRGGBB` hex or ANSI color name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    /// Background color (`#RRGGBB` hex or ANSI color name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    /// Bold text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    /// Dim text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dim: Option<bool>,
    /// Italic text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    /// Underlined text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlined: Option<bool>,
}

impl SegmentStyle {
    /// Returns `true` when no color or modifier override is configured.
    pub const fn is_empty(&self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && self.bold.is_none()
            && self.dim.is_none()
            && self.italic.is_none()
            && self.underlined.is_none()
    }
}

/// Underlying segment kind carried by [`StatusSegment::Styled`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusSegmentKind {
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

/// Borrowed view of a [`StatusSegment`] without its optional style or priority overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusSegmentRef<'a> {
    /// Active model identifier.
    Model,
    /// Context token usage with 3-tier color thresholds.
    Context,
    /// Tool expansion indicator (shown only when expanded).
    Expanded,
    /// Active agent status (shown only when busy).
    Status,
    /// Output of an external command rendered as a single segment.
    Command(&'a [String]),
}

/// Built-in or command-backed segment rendered in segment mode.
///
/// Accepts bare string names (`"model"`, `"context"`, `"expanded"`, `"status"`), command objects
/// (`{ "command": ["..."] }`), or configured objects (`{ "segment": "model", "fg": "...", "bg": "...", "priority": 100 }`
/// and `{ "command": ["..."], "fg": "...", "bg": "...", "priority": 80 }`).
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Built-in or command segment paired with per-segment style or priority overrides.
    Styled {
        /// Underlying segment kind.
        segment: StatusSegmentKind,
        /// Per-segment foreground, background, and modifier overrides.
        style: SegmentStyle,
        /// Optional layout priority override (higher values survive narrower widths longer).
        priority: Option<i32>,
    },
}

impl StatusSegment {
    /// Attaches per-segment style overrides, preserving any priority override and returning the
    /// bare variant when both `style` and `priority` are unset.
    #[must_use]
    pub fn with_style(self, style: SegmentStyle) -> Self {
        let (kind, _, priority) = self.into_parts();
        if style.is_empty() && priority.is_none() {
            Self::from_kind(kind)
        } else {
            Self::Styled {
                segment: kind,
                style,
                priority,
            }
        }
    }

    /// Attaches an explicit layout priority override, preserving any style overrides.
    #[must_use]
    pub fn with_priority(self, priority: i32) -> Self {
        let (kind, style, _) = self.into_parts();
        Self::Styled {
            segment: kind,
            style,
            priority: Some(priority),
        }
    }

    /// Returns a borrowed view of the underlying segment kind without style or priority overrides.
    pub fn kind_ref(&self) -> StatusSegmentRef<'_> {
        match self {
            Self::Model
            | Self::Styled {
                segment: StatusSegmentKind::Model,
                ..
            } => StatusSegmentRef::Model,
            Self::Context
            | Self::Styled {
                segment: StatusSegmentKind::Context,
                ..
            } => StatusSegmentRef::Context,
            Self::Expanded
            | Self::Styled {
                segment: StatusSegmentKind::Expanded,
                ..
            } => StatusSegmentRef::Expanded,
            Self::Status
            | Self::Styled {
                segment: StatusSegmentKind::Status,
                ..
            } => StatusSegmentRef::Status,
            Self::Command(cmd)
            | Self::Styled {
                segment: StatusSegmentKind::Command(cmd),
                ..
            } => StatusSegmentRef::Command(cmd.as_slice()),
        }
    }

    /// Returns the per-segment style overrides, if any.
    pub const fn style(&self) -> Option<&SegmentStyle> {
        match self {
            Self::Styled { style, .. } if !style.is_empty() => Some(style),
            Self::Model
            | Self::Context
            | Self::Expanded
            | Self::Status
            | Self::Command(_)
            | Self::Styled { .. } => None,
        }
    }

    /// Returns the explicit layout priority override, if configured.
    pub const fn priority(&self) -> Option<i32> {
        match self {
            Self::Styled { priority, .. } => *priority,
            Self::Model | Self::Context | Self::Expanded | Self::Status | Self::Command(_) => None,
        }
    }

    /// Returns the effective layout priority, falling back to the segment kind's default.
    ///
    /// Higher values are kept longer and hidden last when horizontal space is tight.
    pub fn effective_priority(&self) -> i32 {
        self.priority().unwrap_or(match self.kind_ref() {
            StatusSegmentRef::Model => 100,
            StatusSegmentRef::Status => 60,
            StatusSegmentRef::Context => 50,
            StatusSegmentRef::Command(_) => 40,
            StatusSegmentRef::Expanded => 10,
        })
    }

    /// Returns the command argv if this segment is command-backed.
    pub fn command(&self) -> Option<&[String]> {
        match self.kind_ref() {
            StatusSegmentRef::Command(cmd) => Some(cmd),
            StatusSegmentRef::Model
            | StatusSegmentRef::Context
            | StatusSegmentRef::Expanded
            | StatusSegmentRef::Status => None,
        }
    }

    fn into_parts(self) -> (StatusSegmentKind, SegmentStyle, Option<i32>) {
        match self {
            Self::Model => (StatusSegmentKind::Model, SegmentStyle::default(), None),
            Self::Context => (StatusSegmentKind::Context, SegmentStyle::default(), None),
            Self::Expanded => (StatusSegmentKind::Expanded, SegmentStyle::default(), None),
            Self::Status => (StatusSegmentKind::Status, SegmentStyle::default(), None),
            Self::Command(cmd) => (
                StatusSegmentKind::Command(cmd),
                SegmentStyle::default(),
                None,
            ),
            Self::Styled {
                segment,
                style,
                priority,
            } => (segment, style, priority),
        }
    }

    fn from_kind(kind: StatusSegmentKind) -> Self {
        match kind {
            StatusSegmentKind::Model => Self::Model,
            StatusSegmentKind::Context => Self::Context,
            StatusSegmentKind::Expanded => Self::Expanded,
            StatusSegmentKind::Status => Self::Status,
            StatusSegmentKind::Command(cmd) => Self::Command(cmd),
        }
    }
}

impl Serialize for StatusSegment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Model => serializer.serialize_str("model"),
            Self::Context => serializer.serialize_str("context"),
            Self::Expanded => serializer.serialize_str("expanded"),
            Self::Status => serializer.serialize_str("status"),
            Self::Command(cmd) => StatusSegmentTable {
                segment: None,
                command: Some(cmd.clone()),
                fg: None,
                bg: None,
                bold: None,
                dim: None,
                italic: None,
                underlined: None,
                priority: None,
            }
            .serialize(serializer),
            Self::Styled {
                segment,
                style,
                priority,
            } => {
                if style.is_empty() && priority.is_none() {
                    return Self::from_kind(segment.clone()).serialize(serializer);
                }
                let (builtin, command) = match segment {
                    StatusSegmentKind::Model => (Some(BuiltinSegmentName::Model), None),
                    StatusSegmentKind::Context => (Some(BuiltinSegmentName::Context), None),
                    StatusSegmentKind::Expanded => (Some(BuiltinSegmentName::Expanded), None),
                    StatusSegmentKind::Status => (Some(BuiltinSegmentName::Status), None),
                    StatusSegmentKind::Command(cmd) => (None, Some(cmd.clone())),
                };
                StatusSegmentTable {
                    segment: builtin,
                    command,
                    fg: style.fg.clone(),
                    bg: style.bg.clone(),
                    bold: style.bold,
                    dim: style.dim,
                    italic: style.italic,
                    underlined: style.underlined,
                    priority: *priority,
                }
                .serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for StatusSegment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StatusSegmentVisitor;

        impl<'de> Visitor<'de> for StatusSegmentVisitor {
            type Value = StatusSegment;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a built-in segment name (`model`, `context`, `expanded`, `status`) \
                     or a segment object with `segment` or `command`",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let builtin = BuiltinSegmentName::deserialize(value.into_deserializer())?;
                Ok(StatusSegment::from_kind(builtin.into_kind()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let table = StatusSegmentTable::deserialize(MapAccessDeserializer::new(map))?;
                let kind = match (table.segment, table.command) {
                    (Some(builtin), None) => builtin.into_kind(),
                    (None, Some(cmd)) => StatusSegmentKind::Command(cmd),
                    (Some(_), Some(_)) => {
                        return Err(de::Error::custom(
                            "statusline segment cannot specify both `segment` and `command`",
                        ));
                    }
                    (None, None) => {
                        return Err(de::Error::custom(
                            "statusline segment object must specify either `segment` or `command`",
                        ));
                    }
                };
                let style = SegmentStyle {
                    fg: table.fg,
                    bg: table.bg,
                    bold: table.bold,
                    dim: table.dim,
                    italic: table.italic,
                    underlined: table.underlined,
                };
                let seg = StatusSegment::from_kind(kind).with_style(style);
                Ok(match table.priority {
                    Some(priority) => seg.with_priority(priority),
                    None => seg,
                })
            }
        }

        deserializer.deserialize_any(StatusSegmentVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BuiltinSegmentName {
    Model,
    Context,
    Expanded,
    Status,
}

impl BuiltinSegmentName {
    const fn into_kind(self) -> StatusSegmentKind {
        match self {
            Self::Model => StatusSegmentKind::Model,
            Self::Context => StatusSegmentKind::Context,
            Self::Expanded => StatusSegmentKind::Expanded,
            Self::Status => StatusSegmentKind::Status,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusSegmentTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<BuiltinSegmentName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bold: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dim: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    italic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    underlined: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<i32>,
}

/// Configuration for the statusline plugin renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    /// Optional external command replacement field accepted for compatibility with host configs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Visual layout style (`pill`, `plain`, or `powerline`).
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
            command: None,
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
            command: None,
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
    vec![StatusSegment::Expanded]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{SegmentStyle, StatusLineConfig, StatusSegment, StatusSegmentKind};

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
                StatusSegment::Styled {
                    segment: StatusSegmentKind::Model,
                    style: SegmentStyle {
                        fg: Some("#1e1e2e".into()),
                        bg: Some("#cba6f7".into()),
                        bold: Some(false),
                        dim: None,
                        italic: Some(true),
                        underlined: None,
                    },
                    priority: None,
                },
                StatusSegment::Context,
                StatusSegment::Styled {
                    segment: StatusSegmentKind::Command(vec![
                        "git".into(),
                        "branch".into(),
                        "--show-current".into(),
                    ]),
                    style: SegmentStyle {
                        fg: Some("#1e1e2e".into()),
                        bg: Some("#a6e3a1".into()),
                        bold: None,
                        dim: Some(true),
                        italic: None,
                        underlined: Some(true),
                    },
                    priority: None,
                },
            ]
        );
        assert_eq!(
            cfg.right,
            vec![
                StatusSegment::Expanded.with_style(SegmentStyle {
                    fg: Some("yellow".into()),
                    ..SegmentStyle::default()
                }),
                StatusSegment::Status,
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

        assert_eq!(cfg.left[0].priority(), Some(120));
        assert_eq!(cfg.left[0].effective_priority(), 120);
        assert_eq!(cfg.left[0].style(), None);
        assert_eq!(cfg.left[1], StatusSegment::Context);
        assert_eq!(cfg.left[1].priority(), None);
        assert_eq!(cfg.left[1].effective_priority(), 50);
        assert_eq!(cfg.left[2].priority(), Some(-5));
        assert_eq!(cfg.left[2].effective_priority(), -5);
        assert!(cfg.left[2].style().is_some());
        assert_eq!(cfg.left[3].priority(), None);
        assert_eq!(cfg.left[3].effective_priority(), 40);
        assert_eq!(cfg.right[0].priority(), Some(90));
        assert_eq!(cfg.right[0].effective_priority(), 90);
        assert_eq!(cfg.right[1].priority(), None);
        assert_eq!(cfg.right[1].effective_priority(), 60);

        assert_eq!(StatusSegment::Model.effective_priority(), 100);
        assert_eq!(StatusSegment::Status.effective_priority(), 60);
        assert_eq!(StatusSegment::Context.effective_priority(), 50);
        assert_eq!(
            StatusSegment::Command(vec!["echo".into()]).effective_priority(),
            40
        );
        assert_eq!(StatusSegment::Expanded.effective_priority(), 10);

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

        let bare_styled = StatusSegment::Styled {
            segment: StatusSegmentKind::Model,
            style: SegmentStyle::default(),
            priority: None,
        };
        assert_eq!(
            serde_json::to_value(&bare_styled).expect("serialize bare styled"),
            json!("model")
        );

        let reparsed: StatusLineConfig =
            serde_json::from_value(serialized).expect("reparse statusline config");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn status_segment_rejects_invalid_and_ambiguous_objects() {
        for raw in [
            json!({ "left": ["unknown"] }),
            json!({ "left": [{ "segment": "unknown", "fg": "red" }] }),
            json!({ "left": [{ "segment": "model", "command": ["echo", "hi"] }] }),
            json!({ "left": [{ "fg": "#ffffff" }] }),
            json!({ "left": [{ "segment": "model", "extra": true }] }),
        ] {
            let result = serde_json::from_value::<StatusLineConfig>(raw);
            assert!(result.is_err(), "expected error");
        }
    }
}
