//! Statusline layout and context usage threshold configuration.

use std::fmt;

use serde::de::{self, IntoDeserializer as _, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// Visual layout style for the built-in statusline.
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
/// Colors accept the same `#RRGGBB` hex or ANSI color name format used by theme files.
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
    #[must_use]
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

/// Borrowed view of a [`StatusSegment`] without its optional style override.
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
/// Accepts bare string names (`"model"`, `"context"`, `"expanded"`, `"status"`), command tables
/// (`{ command = ["..."] }`), or styled tables (`{ segment = "model", fg = "...", bg = "..." }` and
/// `{ command = ["..."], fg = "...", bg = "..." }`).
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
    /// Built-in or command segment paired with per-segment style overrides.
    Styled {
        /// Underlying segment kind.
        segment: StatusSegmentKind,
        /// Per-segment foreground, background, and modifier overrides.
        style: SegmentStyle,
    },
}

impl StatusSegment {
    /// Attaches per-segment style overrides, returning the unstyled variant when `style` is empty.
    #[must_use]
    pub fn with_style(self, style: SegmentStyle) -> Self {
        let kind = match self {
            Self::Model => StatusSegmentKind::Model,
            Self::Context => StatusSegmentKind::Context,
            Self::Expanded => StatusSegmentKind::Expanded,
            Self::Status => StatusSegmentKind::Status,
            Self::Command(cmd) => StatusSegmentKind::Command(cmd),
            Self::Styled { segment, .. } => segment,
        };
        if style.is_empty() {
            Self::from_kind(kind)
        } else {
            Self::Styled {
                segment: kind,
                style,
            }
        }
    }

    /// Returns a borrowed view of the underlying segment kind without style overrides.
    #[must_use]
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
    #[must_use]
    pub const fn style(&self) -> Option<&SegmentStyle> {
        match self {
            Self::Styled { style, .. } => Some(style),
            Self::Model | Self::Context | Self::Expanded | Self::Status | Self::Command(_) => None,
        }
    }

    /// Returns the command argv if this segment is command-backed.
    #[must_use]
    pub fn command(&self) -> Option<&[String]> {
        match self.kind_ref() {
            StatusSegmentRef::Command(cmd) => Some(cmd),
            StatusSegmentRef::Model
            | StatusSegmentRef::Context
            | StatusSegmentRef::Expanded
            | StatusSegmentRef::Status => None,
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
            }
            .serialize(serializer),
            Self::Styled { segment, style } => {
                if style.is_empty() {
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
                     or a segment table with `segment` or `command`",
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
                            "statusline segment table must specify either `segment` or `command`",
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
                Ok(StatusSegment::from_kind(kind).with_style(style))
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
}

/// Configuration for the TUI statusline.
///
/// When `command` is set, its stdout (with ANSI SGR styling) replaces the built-in segment layout.
/// Otherwise, `left` and `right` segments are rendered with clean spacing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    /// Full external command replacement (`statusline.command`).
    pub command: Option<Vec<String>>,
    /// Visual layout style for built-in segment mode (`pill`, `plain`, or `powerline`).
    #[serde(default)]
    pub style: StatusLineStyle,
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
            style: StatusLineStyle::Pill,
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
            style: StatusLineStyle::Pill,
            left,
            right,
            context_thresholds: ContextThresholds {
                warn_pct: DEFAULT_CONTEXT_WARN_PCT,
                error_pct: DEFAULT_CONTEXT_ERROR_PCT,
            },
        }
    }

    /// Overrides the built-in statusline visual layout style.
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
    use super::{SegmentStyle, StatusLineConfig, StatusSegment, StatusSegmentKind};

    #[test]
    fn status_segment_deserializes_bare_strings_and_command_tables() {
        let toml = r#"
            left = ["model", "context", { command = ["git", "branch", "--show-current"] }]
            right = ["expanded", "status"]
        "#;
        let cfg: StatusLineConfig = toml::from_str(toml).expect("parse statusline config");
        assert_eq!(
            cfg.left,
            vec![
                StatusSegment::Model,
                StatusSegment::Context,
                StatusSegment::Command(vec![
                    "git".into(),
                    "branch".into(),
                    "--show-current".into(),
                ]),
            ]
        );
        assert_eq!(
            cfg.right,
            vec![StatusSegment::Expanded, StatusSegment::Status]
        );
    }

    #[test]
    fn status_segment_roundtrips_styled_builtin_and_command_tables() {
        let toml = r##"
            left = [
                { segment = "model", fg = "#1e1e2e", bg = "#cba6f7", bold = false, italic = true },
                { segment = "context" },
                { command = ["git", "branch", "--show-current"], fg = "#1e1e2e", bg = "#a6e3a1", dim = true, underlined = true },
            ]
            right = [{ segment = "expanded", fg = "yellow" }]
        "##;
        let cfg: StatusLineConfig = toml::from_str(toml).expect("parse styled segments");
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
                },
            ]
        );
        assert_eq!(
            cfg.right,
            vec![StatusSegment::Expanded.with_style(SegmentStyle {
                fg: Some("yellow".into()),
                ..SegmentStyle::default()
            })]
        );
        assert_eq!(
            cfg.left[2].command(),
            Some(
                [
                    "git".to_owned(),
                    "branch".to_owned(),
                    "--show-current".to_owned(),
                ]
                .as_slice()
            )
        );

        let serialized = toml::to_string(&cfg).expect("serialize statusline config");
        let reparsed: StatusLineConfig =
            toml::from_str(&serialized).expect("reparse statusline config");
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn status_segment_rejects_invalid_and_ambiguous_tables() {
        for raw in [
            r#"left = ["unknown"]"#,
            r#"left = [{ segment = "unknown", fg = "red" }]"#,
            r#"left = [{ segment = "model", command = ["echo", "hi"] }]"#,
            r##"left = [{ fg = "#ffffff" }]"##,
            r#"left = [{ segment = "model", extra = true }]"#,
        ] {
            let result = toml::from_str::<StatusLineConfig>(raw);
            assert!(result.is_err(), "expected error for: {raw}");
        }
    }
}
