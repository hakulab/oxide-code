//! Parsed, sanitized, and ANSI-cached fullscreen plugin view payload types.

use std::borrow::Cow;

use anyhow::{Context as _, Result, bail};
use ratatui::text::Line;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::render::plugin_render::parse_single_ansi_line;

/// Maximum number of tabs retained in a [`CachedPluginView`].
pub const MAX_VIEW_TABS: usize = 8;

/// Maximum number of top-level filters retained in a [`CachedPluginView`].
pub const MAX_VIEW_FILTERS: usize = 8;

/// Maximum number of ANSI lines retained per tab.
pub const MAX_VIEW_LINES_PER_TAB: usize = 2_000;

/// Maximum UTF-8 byte length retained per raw ANSI line before parsing.
pub const MAX_VIEW_LINE_BYTES: usize = 4_096;

/// Maximum cumulative UTF-8 bytes retained across all ANSI lines in a view.
pub const MAX_VIEW_TOTAL_BYTES: usize = 512 * 1024;

/// Maximum Unicode scalar values retained in single-line chrome labels.
pub const MAX_VIEW_LABEL_CHARS: usize = 120;

/// Interactive filter preset shown in a plugin view header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewFilter {
    /// Stable filter identifier.
    pub id: String,
    /// Short display label for the filter.
    pub label: String,
    /// Raw command argument string passed to `command/invoke` when selected.
    pub args: String,
}

/// Pre-parsed tab inside a [`CachedPluginView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedViewTab {
    /// Stable tab identifier.
    pub id: String,
    /// Short display label for the tab.
    pub label: String,
    /// Optional secondary scope label (for example `"Last 7 days"` or `"Current session"`).
    pub scope_label: Option<String>,
    /// Whether top-level view filters apply to this tab.
    pub filterable: bool,
    /// Pre-parsed Ratatui lines ready for `O(viewport_height)` slicing.
    pub lines: Vec<Line<'static>>,
}

/// Sanitized and pre-parsed fullscreen plugin view ready for rendering.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CachedPluginView {
    /// Human-readable view title.
    pub title: String,
    /// Optional secondary subtitle displayed alongside the title.
    pub subtitle: Option<String>,
    /// Optional filter presets that re-invoke the command with [`ViewFilter::args`].
    pub filters: Vec<ViewFilter>,
    /// Identifier of the currently active filter, if any.
    pub active_filter: Option<String>,
    /// Optional custom footer note displayed in the footer chrome.
    pub footer: Option<String>,
    /// Ordered content tabs rendered in the view.
    pub tabs: Vec<CachedViewTab>,
    /// Whether this view was parsed from the minimal single-tab `{ title?, lines }` shorthand.
    pub single_tab_shorthand: bool,
}

#[derive(Debug, Deserialize)]
struct RawPluginView {
    #[serde(default)]
    title: String,
    subtitle: Option<String>,
    #[serde(default)]
    filters: Vec<RawViewFilter>,
    active_filter: Option<String>,
    footer: Option<String>,
    tabs: Option<Vec<RawViewTab>>,
    lines: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct RawViewFilter {
    id: String,
    label: String,
    #[serde(default)]
    args: String,
}

#[derive(Debug, Deserialize)]
struct RawViewTab {
    id: Option<String>,
    label: String,
    scope_label: Option<String>,
    #[serde(default)]
    filterable: bool,
    #[serde(default)]
    lines: Vec<String>,
}

impl CachedPluginView {
    /// Parses, validates, clamps, and ANSI-decodes a raw JSON `view` payload in a single pass.
    ///
    /// Supports both multi-tab views (`tabs: [{ label, lines, ... }]`) and minimal single-tab
    /// shorthand (`{ title?, lines: [...] }`).
    pub fn from_value(raw: Value) -> Result<Self> {
        let parsed: RawPluginView =
            serde_json::from_value(raw).context("invalid plugin view payload")?;

        let title = sanitize_label(&parsed.title).unwrap_or_default();
        let subtitle = parsed.subtitle.as_deref().and_then(sanitize_label);
        let footer = parsed.footer.as_deref().and_then(sanitize_label);
        let filters: Vec<ViewFilter> = parsed
            .filters
            .iter()
            .take(MAX_VIEW_FILTERS)
            .filter_map(|filter| {
                let id = sanitize_label(&filter.id)?;
                let label = sanitize_label(&filter.label)?;
                let args = sanitize_label(&filter.args).unwrap_or_default();
                Some(ViewFilter { id, label, args })
            })
            .collect();
        let active_filter = parsed.active_filter.as_deref().and_then(sanitize_label);

        let mut remaining_bytes = MAX_VIEW_TOTAL_BYTES;
        let (tabs, single_tab_shorthand) = match (parsed.tabs, parsed.lines) {
            (Some(raw_tabs), _) if !raw_tabs.is_empty() => {
                let tabs = raw_tabs
                    .into_iter()
                    .take(MAX_VIEW_TABS)
                    .enumerate()
                    .filter_map(|(idx, raw_tab)| {
                        let label = sanitize_label(&raw_tab.label)?;
                        let id = raw_tab
                            .id
                            .as_deref()
                            .and_then(sanitize_label)
                            .unwrap_or_else(|| format!("tab-{idx}"));
                        let scope_label = raw_tab.scope_label.as_deref().and_then(sanitize_label);
                        let lines = parse_tab_lines(&raw_tab.lines, &mut remaining_bytes);
                        Some(CachedViewTab {
                            id,
                            label,
                            scope_label,
                            filterable: raw_tab.filterable,
                            lines,
                        })
                    })
                    .collect::<Vec<_>>();
                if tabs.is_empty() {
                    bail!("plugin view contained no valid tabs");
                }
                (tabs, false)
            }

            (_, Some(raw_lines)) => {
                let label = if title.is_empty() {
                    "View".to_owned()
                } else {
                    title.clone()
                };
                let lines = parse_tab_lines(&raw_lines, &mut remaining_bytes);
                let tab = CachedViewTab {
                    id: "main".to_owned(),
                    label,
                    scope_label: subtitle.clone(),
                    filterable: !filters.is_empty(),
                    lines,
                };
                (vec![tab], true)
            }

            _ => bail!("plugin view must specify non-empty `tabs` or `lines`"),
        };

        Ok(Self {
            title,
            subtitle,
            filters,
            active_filter,
            footer,
            tabs,
            single_tab_shorthand,
        })
    }
}

fn parse_tab_lines(raw_lines: &[String], remaining_bytes: &mut usize) -> Vec<Line<'static>> {
    let cap = raw_lines.len().min(MAX_VIEW_LINES_PER_TAB);
    let mut out = Vec::with_capacity(cap);
    for raw in raw_lines.iter().take(MAX_VIEW_LINES_PER_TAB) {
        if *remaining_bytes == 0 {
            break;
        }
        let cleaned: Cow<'_, str> = if raw.contains(['\r', '\n']) {
            Cow::Owned(raw.replace(['\r', '\n'], ""))
        } else {
            Cow::Borrowed(raw.as_str())
        };
        let byte_limit = MAX_VIEW_LINE_BYTES.min(*remaining_bytes);
        let bounded = if cleaned.len() > byte_limit {
            let cut = cleaned.floor_char_boundary(byte_limit);
            &cleaned[..cut]
        } else {
            cleaned.as_ref()
        };
        *remaining_bytes = remaining_bytes.saturating_sub(bounded.len());
        out.push(parse_single_ansi_line(bounded));
    }
    out
}

fn sanitize_label(raw: &str) -> Option<String> {
    let mut normalized = String::new();
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !normalized.is_empty() && !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            normalized.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = normalized.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_VIEW_LABEL_CHARS {
        return Some(trimmed.to_owned());
    }
    let keep = MAX_VIEW_LABEL_CHARS.saturating_sub(3);
    let mut truncated: String = trimmed.chars().take(keep).collect();
    truncated.push_str("...");
    Some(truncated)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_value_parses_full_multi_tab_and_single_tab_shorthand() {
        let multi = CachedPluginView::from_value(json!({
            "title": "Stats",
            "filters": [{ "id": "7d", "label": "7d", "args": "7d" }],
            "active_filter": "7d",
            "tabs": [
                {
                    "id": "overview",
                    "label": "Overview",
                    "scope_label": "Last 7 days",
                    "filterable": true,
                    "lines": [concat!("\x1b[1m", "Hello", "\x1b[0m"), "Line 2"],
                },
                {
                    "label": "Models",
                    "lines": ["Model row"],
                },
            ],
        }))
        .unwrap();
        assert!(!multi.single_tab_shorthand);
        assert_eq!(multi.title, "Stats");
        assert_eq!(multi.tabs.len(), 2);
        assert_eq!(multi.tabs[0].id, "overview");
        assert_eq!(multi.tabs[1].id, "tab-1");
        assert_eq!(multi.tabs[0].lines.len(), 2);

        let short = CachedPluginView::from_value(json!({
            "title": "Quick View",
            "lines": ["line 1\r\n", "line 2"],
        }))
        .unwrap();
        assert!(short.single_tab_shorthand);
        assert_eq!(short.tabs.len(), 1);
        assert_eq!(short.tabs[0].lines.len(), 2);
        assert_eq!(short.tabs[0].lines[0].to_string(), "line 1");
    }

    #[test]
    fn from_value_enforces_caps_and_rejects_empty_views() {
        let err = CachedPluginView::from_value(json!({ "title": "Empty" })).unwrap_err();
        assert!(err.to_string().contains("tabs"));

        let oversized_line = "é".repeat(MAX_VIEW_LINE_BYTES);
        let parsed = CachedPluginView::from_value(json!({
            "title": "A".repeat(MAX_VIEW_LABEL_CHARS + 20),
            "lines": [oversized_line],
        }))
        .unwrap();
        assert_eq!(parsed.title.chars().count(), MAX_VIEW_LABEL_CHARS);
        assert!(parsed.title.ends_with("..."));
        assert!(parsed.tabs[0].lines[0].to_string().len() <= MAX_VIEW_LINE_BYTES);
    }
}
