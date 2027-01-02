//! Parsed, sanitized, and ANSI-cached fullscreen plugin view payload types.

use std::borrow::Cow;

use anyhow::{Context as _, Result, bail};
use ox_protocol::display::sanitize_single_line_checked;
pub use ox_protocol::tui::ViewFilter;
use ox_protocol::tui::{HitRegionAction, PluginViewPayload, SurfaceHitRegion};
use ratatui::text::Line;
use serde_json::Value;

use crate::render::hit_map::StatuslineSlashCommand;
use crate::render::plugin_render::parse_single_ansi_line;

pub const MAX_VIEW_TABS: usize = 8;
pub const MAX_VIEW_FILTERS: usize = 8;
pub const MAX_VIEW_LINES_PER_TAB: usize = 2_000;
pub const MAX_VIEW_LINE_BYTES: usize = 4_096;
pub const MAX_VIEW_TOTAL_BYTES: usize = 512 * 1024;
pub const MAX_VIEW_LABEL_CHARS: usize = 120;
pub const MAX_VIEW_HIT_REGIONS: usize = 256;
pub const MAX_VIEW_INSPECT_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedViewTab {
    pub id: String,
    pub label: String,
    pub scope_label: Option<String>,
    pub filterable: bool,
    pub lines: Vec<Line<'static>>,
    pub regions: Vec<SurfaceHitRegion>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachedPluginView {
    pub title: String,
    pub subtitle: Option<String>,
    pub filters: Vec<ViewFilter>,
    pub active_filter: Option<String>,
    pub footer: Option<String>,
    pub tabs: Vec<CachedViewTab>,
    pub single_tab_shorthand: bool,
}

impl CachedPluginView {
    /// Accepts either multi-tab (`tabs`) or single-tab shorthand (`{ title?, lines }`) payloads,
    /// clamping to `MAX_VIEW_*` limits.
    pub fn from_value(raw: Value) -> Result<Self> {
        let parsed: PluginViewPayload =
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
                        let regions = parse_tab_regions(&raw_tab.regions, lines.len());
                        Some(CachedViewTab {
                            id,
                            label,
                            scope_label,
                            filterable: raw_tab.filterable,
                            lines,
                            regions,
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
                let regions = parse_tab_regions(&parsed.regions, lines.len());
                let tab = CachedViewTab {
                    id: "main".to_owned(),
                    label,
                    scope_label: subtitle.clone(),
                    filterable: !filters.is_empty(),
                    lines,
                    regions,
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

    /// Formats the tab at `tab_idx` as deterministic plain text / Markdown suitable for
    /// clipboard copy, stripping ANSI styles and trailing right-edge padding.
    #[must_use]
    pub fn format_tab_text(&self, tab_idx: usize) -> Option<String> {
        let tab = self.tabs.get(tab_idx)?;
        let heading = self.format_tab_heading(tab);

        let raw_lines: Vec<String> = tab
            .lines
            .iter()
            .map(|line| {
                let mut text = String::new();
                for span in &line.spans {
                    text.push_str(span.content.as_ref());
                }
                text.trim_end().to_owned()
            })
            .collect();

        let first_non_empty = raw_lines.iter().position(|line| !line.is_empty());
        let last_non_empty = raw_lines.iter().rposition(|line| !line.is_empty());
        let body = match (first_non_empty, last_non_empty) {
            (Some(start), Some(end)) => Some(raw_lines[start..=end].join("\n")),
            _ => None,
        };

        match (heading, body) {
            (Some(heading), Some(body)) => Some(format!("# {heading}\n\n{body}")),
            (Some(heading), None) => Some(format!("# {heading}")),
            (None, Some(body)) => Some(body),
            (None, None) => None,
        }
    }

    fn format_tab_heading(&self, tab: &CachedViewTab) -> Option<String> {
        let primary = if self.single_tab_shorthand {
            (!self.title.is_empty()).then(|| self.title.clone())
        } else if self.title.is_empty() || self.title == tab.label {
            Some(tab.label.clone())
        } else {
            Some(format!("{} — {}", self.title, tab.label))
        }?;

        let active_filter_label = tab
            .filterable
            .then(|| {
                let active_id = self.active_filter.as_deref()?;
                self.filters
                    .iter()
                    .find(|filter| filter.id == active_id)
                    .map(|filter| filter.label.as_str())
            })
            .flatten();
        let context = tab
            .scope_label
            .as_deref()
            .or(active_filter_label)
            .or(self.subtitle.as_deref());

        match context {
            Some(context) if !context.is_empty() => Some(format!("{primary} ({context})")),
            _ => Some(primary),
        }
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
            if cut == 0 {
                *remaining_bytes = 0;
                break;
            }
            &cleaned[..cut]
        } else {
            cleaned.as_ref()
        };
        *remaining_bytes = remaining_bytes.saturating_sub(bounded.len());
        out.push(parse_single_ansi_line(bounded));
    }
    out
}

fn parse_tab_regions(raw_regions: &[SurfaceHitRegion], line_count: usize) -> Vec<SurfaceHitRegion> {
    raw_regions
        .iter()
        .take(MAX_VIEW_HIT_REGIONS)
        .filter_map(|region| {
            if region.width == 0 || region.height == 0 || usize::from(region.row) >= line_count {
                return None;
            }
            let action = match &region.action {
                HitRegionAction::SlashCommand { command } => {
                    let parsed = StatuslineSlashCommand::parse(command)?;
                    HitRegionAction::SlashCommand {
                        command: format!("/{}", parsed.command_name()),
                    }
                }
                HitRegionAction::Reinvoke { args } => HitRegionAction::Reinvoke {
                    args: sanitize_label(args).unwrap_or_default(),
                },
                HitRegionAction::Inspect { title, content } => {
                    let content = sanitize_inspect_content(content)?;
                    let title = title.as_deref().and_then(sanitize_label);
                    HitRegionAction::Inspect { title, content }
                }
            };
            Some(SurfaceHitRegion {
                row: region.row,
                col: region.col,
                width: region.width,
                height: region.height,
                action,
            })
        })
        .collect()
}

pub(crate) fn format_inspect_notice(title: Option<&str>, content: &str) -> Option<String> {
    let content = sanitize_inspect_content(content)?;
    let title = title.and_then(sanitize_label);
    Some(match title {
        Some(title) => format!("{title}: {content}"),
        None => content,
    })
}

fn sanitize_label(raw: &str) -> Option<String> {
    sanitize_single_line_checked(raw, MAX_VIEW_LABEL_CHARS).0
}

fn sanitize_inspect_content(raw: &str) -> Option<String> {
    sanitize_single_line_checked(raw, MAX_VIEW_INSPECT_CHARS).0
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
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
                    "lines": ["\x1b[1mHello\x1b[0m", "Line 2"],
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

        let invalid_tabs_err = CachedPluginView::from_value(json!({
            "tabs": [
                { "label": "   ", "lines": ["ignored"] },
                { "label": "\x1b[31m\x1b[0m", "lines": ["also ignored"] },
            ],
        }))
        .unwrap_err();
        assert!(
            invalid_tabs_err.to_string().contains("no valid tabs"),
            "unexpected error: {invalid_tabs_err:#}"
        );

        let oversized_line = "é".repeat(MAX_VIEW_LINE_BYTES);
        let parsed = CachedPluginView::from_value(json!({
            "title": "A".repeat(MAX_VIEW_LABEL_CHARS + 20),
            "lines": [oversized_line],
        }))
        .unwrap();
        assert_eq!(parsed.title.chars().count(), MAX_VIEW_LABEL_CHARS);
        assert!(parsed.title.ends_with("..."));
        assert!(parsed.tabs[0].lines[0].to_string().len() <= MAX_VIEW_LINE_BYTES);

        let many_filters: Vec<Value> = (0..=MAX_VIEW_FILTERS + 2)
            .map(|i| json!({ "id": format!("f{i}"), "label": format!("F{i}"), "args": "" }))
            .collect();
        let many_tabs: Vec<Value> = (0..=MAX_VIEW_TABS + 2)
            .map(|i| json!({ "label": format!("Tab {i}"), "lines": ["row"] }))
            .collect();
        let capped_tabs = CachedPluginView::from_value(json!({
            "title": "Capped",
            "filters": many_filters,
            "tabs": many_tabs,
        }))
        .unwrap();
        assert_eq!(capped_tabs.filters.len(), MAX_VIEW_FILTERS);
        assert_eq!(capped_tabs.tabs.len(), MAX_VIEW_TABS);

        let many_lines: Vec<String> = (0..MAX_VIEW_LINES_PER_TAB + 25)
            .map(|i| format!("r{i}"))
            .collect();
        let capped_lines = CachedPluginView::from_value(json!({
            "title": "Lines",
            "lines": many_lines,
        }))
        .unwrap();
        assert_eq!(capped_lines.tabs[0].lines.len(), MAX_VIEW_LINES_PER_TAB);

        // Exercise MAX_VIEW_TOTAL_BYTES across lines and verify UTF-8 char-boundary truncation
        // when the remaining byte budget is odd against 2-byte UTF-8 characters.
        let chunk = "a".repeat(MAX_VIEW_LINE_BYTES);
        let full_chunks = MAX_VIEW_TOTAL_BYTES / MAX_VIEW_LINE_BYTES;
        let mut total_lines = vec![chunk; full_chunks - 1];
        total_lines.push("b".repeat(MAX_VIEW_LINE_BYTES - 3));
        total_lines.push("ééé".to_owned());
        total_lines.push("dropped-after-budget".to_owned());
        let capped_bytes = CachedPluginView::from_value(json!({
            "title": "Bytes",
            "lines": total_lines,
        }))
        .unwrap();
        // Remaining budget before "ééé" is 3 bytes -> truncates to "é" (2 bytes), then 1 byte
        // remains for the last line ("d").
        assert_eq!(capped_bytes.tabs[0].lines.len(), full_chunks + 2);
        assert_eq!(capped_bytes.tabs[0].lines[full_chunks].to_string(), "é");
        assert_eq!(capped_bytes.tabs[0].lines[full_chunks + 1].to_string(), "d");
        let total_rendered_bytes: usize = capped_bytes.tabs[0]
            .lines
            .iter()
            .map(|line| line.to_string().len())
            .sum();
        assert!(total_rendered_bytes <= MAX_VIEW_TOTAL_BYTES);
    }

    #[test]
    fn parse_tab_lines_stops_when_remaining_budget_cannot_fit_multibyte_char() {
        let mut remaining_bytes = 1;
        let raw_lines = vec![
            "éé".to_owned(),
            "éé".to_owned(),
            "trailing-ascii".to_owned(),
        ];

        let parsed = parse_tab_lines(&raw_lines, &mut remaining_bytes);

        assert_eq!(parsed, Vec::<Line<'static>>::new());
        assert_eq!(remaining_bytes, 0);
    }

    #[test]
    fn format_tab_text_strips_ansi_and_trailing_space_and_formats_headings() {
        let multi = CachedPluginView::from_value(json!({
            "title": "Stats",
            "filters": [{ "id": "30d", "label": "30d", "args": "30d" }],
            "active_filter": "30d",
            "tabs": [
                {
                    "id": "overview",
                    "label": "Overview",
                    "scope_label": "Last 30 days",
                    "filterable": true,
                    "lines": [
                        "   ",
                        "\x1b[1;38;2;137;180;250mTokens\x1b[0m   12.4k   ",
                        "",
                        "  Cost   $1.20  ",
                        "   ",
                    ],
                },
                {
                    "id": "models",
                    "label": "Models",
                    "filterable": true,
                    "lines": ["model-a  100%"],
                },
                {
                    "id": "empty",
                    "label": "Empty",
                    "filterable": false,
                    "lines": ["   ", ""],
                },
            ],
        }))
        .unwrap();

        assert_eq!(
            multi.format_tab_text(0).as_deref(),
            Some(indoc! {"
                # Stats — Overview (Last 30 days)

                Tokens   12.4k

                  Cost   $1.20"
            })
        );
        assert_eq!(
            multi.format_tab_text(1).as_deref(),
            Some(indoc! {"
                # Stats — Models (30d)

                model-a  100%"
            })
        );
        assert_eq!(multi.format_tab_text(2).as_deref(), Some("# Stats — Empty"));
        assert_eq!(multi.format_tab_text(3), None);

        let titled_short = CachedPluginView::from_value(json!({
            "title": "Logs",
            "subtitle": "Live tail",
            "lines": ["row 1   ", "row 2"],
        }))
        .unwrap();
        assert_eq!(
            titled_short.format_tab_text(0).as_deref(),
            Some(indoc! {"
                # Logs (Live tail)

                row 1
                row 2"
            })
        );

        let untitled_short = CachedPluginView::from_value(json!({
            "lines": ["\x1b[32mok\x1b[0m  "],
        }))
        .unwrap();
        assert_eq!(untitled_short.format_tab_text(0).as_deref(), Some("ok"));

        let blank_untitled = CachedPluginView::from_value(json!({
            "lines": ["   "],
        }))
        .unwrap();
        assert_eq!(blank_untitled.format_tab_text(0), None);
    }

    #[test]
    fn from_value_validates_and_sanitizes_hit_regions() {
        let multi = CachedPluginView::from_value(json!({
            "title": "Stats",
            "tabs": [
                {
                    "id": "overview",
                    "label": "Overview",
                    "lines": ["row 0", "row 1"],
                    "regions": [
                        {
                            "row": 0, "col": 0, "width": 0, "height": 1,
                            "action": { "type": "reinvoke", "args": "ignored" },
                        },
                        {
                            "row": 0, "col": 0, "width": 4, "height": 0,
                            "action": { "type": "reinvoke", "args": "ignored" },
                        },
                        {
                            "row": 2, "col": 0, "width": 4, "height": 1,
                            "action": { "type": "reinvoke", "args": "out-of-bounds" },
                        },
                        {
                            "row": 0, "col": 0, "width": 4, "height": 1,
                            "action": { "type": "slash_command", "command": "/quit" },
                        },
                        {
                            "row": 0, "col": 0, "width": 4, "height": 1,
                            "action": { "type": "inspect", "title": "Day", "content": "   \t " },
                        },
                        {
                            "row": 0, "col": 1, "width": 5,
                            "action": { "type": "reinvoke", "args": "  30d\n--sort cost  " },
                        },
                        {
                            "row": 1, "col": 2, "width": 3,
                            "action": { "type": "slash_command", "command": " /context " },
                        },
                        {
                            "row": 1, "col": 6, "width": 1,
                            "action": {
                                "type": "inspect",
                                "title": "2026-04-15\x1b[31m",
                                "content": "12.4k tokens\n$0.42",
                            },
                        },
                    ],
                }
            ],
        }))
        .unwrap();

        assert_eq!(
            multi.tabs[0].regions,
            vec![
                SurfaceHitRegion {
                    row: 0,
                    col: 1,
                    width: 5,
                    height: 1,
                    action: HitRegionAction::Reinvoke {
                        args: "30d --sort cost".to_owned(),
                    },
                },
                SurfaceHitRegion {
                    row: 1,
                    col: 2,
                    width: 3,
                    height: 1,
                    action: HitRegionAction::SlashCommand {
                        command: "/context".to_owned(),
                    },
                },
                SurfaceHitRegion {
                    row: 1,
                    col: 6,
                    width: 1,
                    height: 1,
                    action: HitRegionAction::Inspect {
                        title: Some("2026-04-15".to_owned()),
                        content: "12.4k tokens $0.42".to_owned(),
                    },
                },
            ]
        );
    }

    #[test]
    fn from_value_caps_hit_regions_to_max() {
        let many_regions: Vec<Value> = (0..MAX_VIEW_HIT_REGIONS + 10)
            .map(|i| {
                json!({
                    "row": 0,
                    "col": u16::try_from(i % 80).unwrap_or(0),
                    "width": 1,
                    "action": { "type": "reinvoke", "args": format!("arg-{i}") },
                })
            })
            .collect();
        let capped = CachedPluginView::from_value(json!({
            "title": "Single",
            "lines": ["only row"],
            "regions": many_regions,
        }))
        .unwrap();
        assert_eq!(capped.tabs[0].regions.len(), MAX_VIEW_HIT_REGIONS);
    }
}
