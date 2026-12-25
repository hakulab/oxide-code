//! Unified keyboard dismissal policies for overlays, pickers, and fullscreen views.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissPolicy {
    EscOnly,
    EscOrQ,
}

impl DismissPolicy {
    #[must_use]
    pub const fn matches(self, key: KeyEvent) -> bool {
        if !matches!(key.kind, KeyEventKind::Press) || !key.modifiers.is_empty() {
            return false;
        }
        match self {
            Self::EscOnly => matches!(key.code, KeyCode::Esc),
            Self::EscOrQ => matches!(key.code, KeyCode::Esc | KeyCode::Char('q')),
        }
    }

    #[must_use]
    pub fn hint_label(self, verb: &str) -> String {
        match self {
            Self::EscOnly => format!("Esc {verb}"),
            Self::EscOrQ => format!("Esc/q {verb}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    use super::DismissPolicy;

    #[test]
    fn matches_enforces_press_kind_and_empty_modifiers() {
        let cases = [
            (
                "esc_only accepts plain Esc",
                DismissPolicy::EscOnly,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                true,
            ),
            (
                "esc_only rejects plain q",
                DismissPolicy::EscOnly,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                false,
            ),
            (
                "esc_or_q accepts plain Esc",
                DismissPolicy::EscOrQ,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                true,
            ),
            (
                "esc_or_q accepts plain q",
                DismissPolicy::EscOrQ,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                true,
            ),
            (
                "esc_or_q rejects uppercase Q with Shift",
                DismissPolicy::EscOrQ,
                KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT),
                false,
            ),
            (
                "esc_or_q rejects Ctrl+q",
                DismissPolicy::EscOrQ,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
                false,
            ),
            (
                "esc_only rejects Alt+Esc",
                DismissPolicy::EscOnly,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT),
                false,
            ),
            (
                "esc_or_q rejects key release",
                DismissPolicy::EscOrQ,
                KeyEvent::new_with_kind(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                false,
            ),
        ];

        for (name, policy, key, expected) in cases {
            assert_eq!(policy.matches(key), expected, "case `{name}`");
        }
    }

    #[test]
    fn hint_label_formats_verb_consistently() {
        assert_eq!(DismissPolicy::EscOnly.hint_label("cancel"), "Esc cancel");
        assert_eq!(DismissPolicy::EscOrQ.hint_label("close"), "Esc/q close");
        assert_eq!(DismissPolicy::EscOrQ.hint_label("back"), "Esc/q back");
    }
}
