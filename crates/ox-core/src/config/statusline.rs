//! Statusline layout and context usage threshold configuration.

use serde::{Deserialize, Serialize};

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
    /// Spaced segments with a leading margin and theme separator.
    Plain,
    /// Condensed single-space layout with shorter context labels.
    Compact,
    /// Alternating pill backgrounds joined by powerline chevron transitions.
    Powerline,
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
    /// Visual layout style for built-in segment mode (`pill`, `plain`, `compact`, or `powerline`).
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
    vec![StatusSegment::Expanded, StatusSegment::Status]
}
