//! Interactive modal prompt for approving project-local workspace resources.

use std::io;
use std::path::PathBuf;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use crate::render::wrapping::truncate_to_width;
use crate::runner::TerminalGuard;
use crate::style::theme::Theme;

const MAX_MODAL_WIDTH: u16 = 72;
const MODAL_HORIZONTAL_MARGIN: u16 = 2;
const MODAL_HORIZONTAL_PADDING: u16 = 1;
const MODAL_BORDER_CHROME: u16 = 2;

const OPTIONS: [TrustOption; 3] = [
    TrustOption {
        label: "Trust this workspace",
        choice: TrustPromptChoice::Trust,
    },
    TrustOption {
        label: "Continue untrusted",
        choice: TrustPromptChoice::Untrusted,
    },
    TrustOption {
        label: "Quit",
        choice: TrustPromptChoice::Quit,
    },
];

struct TrustOption {
    label: &'static str,
    choice: TrustPromptChoice,
}

/// Workspace context shown in the interactive trust confirmation modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrustPrompt {
    pub workdir: PathBuf,
    pub detected_items: Vec<String>,
}

/// User selection returned by the workspace trust confirmation modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustPromptChoice {
    Trust,
    Untrusted,
    Quit,
}

/// Selection state for the workspace trust confirmation modal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrustPromptState {
    selected: usize,
}

impl TrustPromptState {
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Processes a single key event, returning `Some(choice)` once the user confirms or cancels.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<TrustPromptChoice> {
        if key.kind == KeyEventKind::Release {
            return None;
        }

        let ctrl_or_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(TrustPromptChoice::Quit)
            }

            KeyCode::Esc => Some(TrustPromptChoice::Quit),
            KeyCode::Char('q' | 'Q') if !ctrl_or_alt => Some(TrustPromptChoice::Quit),
            KeyCode::Char('y' | 'Y') if !ctrl_or_alt => Some(TrustPromptChoice::Trust),
            KeyCode::Char('n' | 'N') if !ctrl_or_alt => Some(TrustPromptChoice::Untrusted),

            KeyCode::Up | KeyCode::BackTab => {
                self.selected = (self.selected + OPTIONS.len() - 1) % OPTIONS.len();
                None
            }

            KeyCode::Char('k') if !ctrl_or_alt => {
                self.selected = (self.selected + OPTIONS.len() - 1) % OPTIONS.len();
                None
            }

            KeyCode::Down | KeyCode::Tab => {
                self.selected = (self.selected + 1) % OPTIONS.len();
                None
            }

            KeyCode::Char('j') if !ctrl_or_alt => {
                self.selected = (self.selected + 1) % OPTIONS.len();
                None
            }

            KeyCode::Enter => Some(OPTIONS[self.selected].choice),
            _ => None,
        }
    }
}

/// Runs the workspace trust confirmation modal on the alternate screen and restores terminal state
/// on exit or panic.
pub fn prompt_workspace_trust_tui(
    prompt: &WorkspaceTrustPrompt,
    theme: &Theme,
) -> io::Result<TrustPromptChoice> {
    let mut guard = TerminalGuard::enter(false).map_err(io::Error::other)?;
    let mut state = TrustPromptState::default();

    loop {
        guard
            .terminal_mut()
            .draw(|frame| render_trust_prompt(frame, prompt, &state, theme))?;

        if let Event::Key(key) = event::read()?
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && let Some(choice) = state.handle_key(key)
        {
            return Ok(choice);
        }
    }
}

/// Renders a centered workspace trust confirmation modal using `theme`.
pub fn render_trust_prompt(
    frame: &mut Frame<'_>,
    prompt: &WorkspaceTrustPrompt,
    state: &TrustPromptState,
    theme: &Theme,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let modal_width = area
        .width
        .saturating_sub(MODAL_HORIZONTAL_MARGIN * 2)
        .clamp(1, MAX_MODAL_WIDTH)
        .min(area.width);
    let inner_width =
        usize::from(modal_width.saturating_sub(MODAL_BORDER_CHROME + MODAL_HORIZONTAL_PADDING * 2));
    let max_body_rows = usize::from(area.height.saturating_sub(MODAL_BORDER_CHROME));
    let lines = build_modal_lines(prompt, *state, theme, inner_width, max_body_rows);

    let modal_height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(MODAL_BORDER_CHROME)
        .min(area.height);
    let modal_area = centered_rect(area, modal_width, modal_height);

    let block = Block::default()
        .title(Span::styled(" Workspace Trust ", theme.overlay.title))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.chrome.border_focused)
        .padding(Padding::horizontal(MODAL_HORIZONTAL_PADDING));

    frame.render_widget(Clear, modal_area);
    frame.render_widget(Paragraph::new(lines).block(block), modal_area);
}

fn build_modal_lines(
    prompt: &WorkspaceTrustPrompt,
    state: TrustPromptState,
    theme: &Theme,
    inner_width: usize,
    max_body_rows: usize,
) -> Vec<Line<'static>> {
    if inner_width == 0 || max_body_rows == 0 {
        return Vec::new();
    }

    let path_text = sanitize_display_text(&prompt.workdir.display().to_string());
    let path_prefix = "Workspace: ";
    let path_budget = inner_width.saturating_sub(path_prefix.width());
    let path_line = Line::from(vec![
        Span::styled(path_prefix, theme.chrome.muted),
        Span::styled(
            truncate_to_width(&path_text, path_budget, false),
            theme.overlay.title,
        ),
    ]);

    let intro_lines: Vec<Line<'static>> = textwrap::wrap(
        "Trusting this workspace loads project-local configuration:",
        inner_width,
    )
    .into_iter()
    .map(|line| {
        Line::from(Span::styled(
            line.into_owned(),
            theme.message.assistant_body,
        ))
    })
    .collect();

    let sanitized_items: Vec<String> = prompt
        .detected_items
        .iter()
        .map(|item| sanitize_display_text(item))
        .collect();

    let option_lines = build_option_lines(state, theme, inner_width);
    let footer_line = Line::from(Span::styled(
        truncate_to_width(
            "↑/↓ navigate · Enter select · y trust · n untrusted · Esc quit",
            inner_width,
            false,
        ),
        theme.chrome.muted,
    ));

    // Fixed rows outside detected items: path (1) + blank (1) + intro + blank (1) + options (3) +
    // blank (1) + footer (1).
    let base_rows = 1 + 1 + intro_lines.len() + 1 + option_lines.len() + 1 + 1;
    let item_lines = build_detected_item_lines(
        &sanitized_items,
        theme,
        inner_width,
        max_body_rows.saturating_sub(base_rows),
    );

    let mut lines = Vec::with_capacity(base_rows + item_lines.len());
    lines.push(path_line);
    if max_body_rows >= 8 {
        lines.push(Line::default());
        lines.extend(intro_lines);
        lines.extend(item_lines);
        lines.push(Line::default());
    }
    lines.extend(option_lines);
    if lines.len() + 2 <= max_body_rows {
        lines.push(Line::default());
        lines.push(footer_line);
    } else if lines.len() < max_body_rows {
        lines.push(footer_line);
    }

    lines.truncate(max_body_rows);
    lines
}

fn build_detected_item_lines(
    items: &[String],
    theme: &Theme,
    inner_width: usize,
    row_budget: usize,
) -> Vec<Line<'static>> {
    if items.is_empty() || row_budget == 0 {
        return Vec::new();
    }

    if items.len() <= row_budget {
        let bullet_prefix = "  • ";
        let item_budget = inner_width.saturating_sub(bullet_prefix.width());
        return items
            .iter()
            .map(|item| {
                Line::from(vec![
                    Span::styled(bullet_prefix, theme.chrome_accent_style()),
                    Span::styled(
                        truncate_to_width(item, item_budget, false),
                        theme.markdown.inline_code,
                    ),
                ])
            })
            .collect();
    }

    let joined = items.join(", ");
    let wrapped: Vec<String> = textwrap::wrap(&joined, inner_width.saturating_sub(2))
        .into_iter()
        .map(std::borrow::Cow::into_owned)
        .collect();
    wrapped
        .into_iter()
        .take(row_budget)
        .map(|row| {
            Line::from(vec![
                Span::raw("  "),
                Span::styled(row, theme.markdown.inline_code),
            ])
        })
        .collect()
}

fn build_option_lines(
    state: TrustPromptState,
    theme: &Theme,
    inner_width: usize,
) -> Vec<Line<'static>> {
    OPTIONS
        .iter()
        .enumerate()
        .map(|(idx, option)| {
            let is_selected = idx == state.selected();
            let prefix = if is_selected { "› " } else { "  " };
            let text = truncate_to_width(&format!("{prefix}{}", option.label), inner_width, false);
            let style = if is_selected {
                theme.overlay.selected
            } else {
                theme.overlay.item
            };
            Line::from(Span::styled(text, style))
        })
        .collect()
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);
    Rect::new(x, y, width, height)
}

fn sanitize_display_text(raw: &str) -> String {
    crate::sanitize_single_line_text(raw).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::{TrustPromptChoice, TrustPromptState, WorkspaceTrustPrompt, render_trust_prompt};
    use crate::style::theme::Theme;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn render_to_string(
        prompt: &WorkspaceTrustPrompt,
        state: TrustPromptState,
        width: u16,
        height: u16,
    ) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        let theme = Theme::default();

        terminal
            .draw(|frame| render_trust_prompt(frame, prompt, &state, &theme))
            .expect("render trust prompt");

        let buffer = terminal.backend().buffer();
        let mut lines = Vec::with_capacity(usize::from(height));
        for y in 0..height {
            let mut row = String::with_capacity(usize::from(width));
            for x in 0..width {
                row.push_str(buffer[(x, y)].symbol());
            }
            lines.push(row);
        }
        lines.join("\n")
    }

    #[test]
    fn key_navigation_and_shortcuts_resolve_expected_choices() {
        let cases = [
            (
                "default enter trusts",
                vec![key(KeyCode::Enter)],
                Some(TrustPromptChoice::Trust),
            ),
            (
                "down then enter continues untrusted",
                vec![key(KeyCode::Down), key(KeyCode::Enter)],
                Some(TrustPromptChoice::Untrusted),
            ),
            (
                "j twice then enter quits",
                vec![
                    key(KeyCode::Char('j')),
                    key(KeyCode::Char('j')),
                    key(KeyCode::Enter),
                ],
                Some(TrustPromptChoice::Quit),
            ),
            (
                "tab wraps around to trust",
                vec![
                    key(KeyCode::Tab),
                    key(KeyCode::Tab),
                    key(KeyCode::Tab),
                    key(KeyCode::Enter),
                ],
                Some(TrustPromptChoice::Trust),
            ),
            (
                "up wraps from first option to quit",
                vec![key(KeyCode::Up), key(KeyCode::Enter)],
                Some(TrustPromptChoice::Quit),
            ),
            (
                "k moves up from quit to untrusted",
                vec![
                    key(KeyCode::Up),
                    key(KeyCode::Char('k')),
                    key(KeyCode::Enter),
                ],
                Some(TrustPromptChoice::Untrusted),
            ),
            (
                "backtab wraps up",
                vec![
                    key_with(KeyCode::BackTab, KeyModifiers::SHIFT),
                    key(KeyCode::Enter),
                ],
                Some(TrustPromptChoice::Quit),
            ),
            (
                "y shortcut trusts immediately",
                vec![key(KeyCode::Char('y'))],
                Some(TrustPromptChoice::Trust),
            ),
            (
                "Y shortcut trusts immediately",
                vec![key_with(KeyCode::Char('Y'), KeyModifiers::SHIFT)],
                Some(TrustPromptChoice::Trust),
            ),
            (
                "n shortcut continues untrusted",
                vec![key(KeyCode::Char('n'))],
                Some(TrustPromptChoice::Untrusted),
            ),
            (
                "N shortcut continues untrusted",
                vec![key_with(KeyCode::Char('N'), KeyModifiers::SHIFT)],
                Some(TrustPromptChoice::Untrusted),
            ),
            (
                "esc quits",
                vec![key(KeyCode::Esc)],
                Some(TrustPromptChoice::Quit),
            ),
            (
                "q quits",
                vec![key(KeyCode::Char('q'))],
                Some(TrustPromptChoice::Quit),
            ),
            (
                "ctrl-c quits",
                vec![key_with(KeyCode::Char('c'), KeyModifiers::CONTROL)],
                Some(TrustPromptChoice::Quit),
            ),
        ];

        for (label, events, expected) in cases {
            let mut state = TrustPromptState::default();
            let mut outcome = None;
            for ev in events {
                outcome = state.handle_key(ev);
                if outcome.is_some() {
                    break;
                }
            }
            assert_eq!(outcome, expected, "{label}");
        }
    }

    #[test]
    fn key_release_events_are_ignored() {
        let mut state = TrustPromptState::default();
        let release_enter = KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };

        let outcome = state.handle_key(release_enter);

        assert_eq!(outcome, None);
        assert_eq!(state.selected(), 0);
    }

    #[test]
    fn render_displays_workspace_items_and_options_across_terminal_sizes() {
        let prompt = WorkspaceTrustPrompt {
            workdir: PathBuf::from("/home/u/src/demo-repo"),
            detected_items: vec![
                "AGENTS.md".to_owned(),
                ".ox/skills/".to_owned(),
                ".ox/mcp.toml".to_owned(),
            ],
        };
        let state = TrustPromptState::default();

        for (label, width, height) in [("standard 80x24", 80, 24), ("narrow 50x16", 50, 16)] {
            let rendered = render_to_string(&prompt, state, width, height);

            assert!(rendered.contains("Workspace Trust"), "{label}:\n{rendered}");
            assert!(
                rendered.contains("/home/u/src/demo-repo"),
                "{label}:\n{rendered}"
            );
            assert!(rendered.contains("AGENTS.md"), "{label}:\n{rendered}");
            assert!(rendered.contains(".ox/skills/"), "{label}:\n{rendered}");
            assert!(rendered.contains(".ox/mcp.toml"), "{label}:\n{rendered}");
            assert!(
                rendered.contains("Trust this workspace"),
                "{label}:\n{rendered}"
            );
            assert!(
                rendered.contains("Continue untrusted"),
                "{label}:\n{rendered}"
            );
            assert!(rendered.contains("Quit"), "{label}:\n{rendered}");
        }
    }

    #[test]
    fn render_handles_tiny_terminal_without_panicking() {
        let prompt = WorkspaceTrustPrompt {
            workdir: PathBuf::from("/home/u/src/demo-repo"),
            detected_items: vec!["AGENTS.md".to_owned()],
        };
        let state = TrustPromptState::default();

        let rendered = render_to_string(&prompt, state, 12, 6);

        assert_ne!(rendered, "");
    }
}
