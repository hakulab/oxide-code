//! Inline `$skill` trigger scanning and block expansion for `UserPromptSubmit`.

use std::collections::HashSet;

use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_width::UnicodeWidthChar as _;

use crate::registry::{SkillRegistry, format_skill_block, skill_tag, tag_matches_skill};

/// Scans `text` for unique `user_invocable` `<trigger><name>` tokens in order of first appearance,
/// skipping unknown names and skills already represented in `active_context_tags`.
///
/// Returns `(blocks, context_tags)` where each tag uses the canonical `"skill:<name>"` form.
#[must_use]
pub fn collect_inline_skill_blocks(
    text: &str,
    trigger: char,
    skills: &SkillRegistry,
    active_context_tags: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut blocks = Vec::new();
    let mut context_tags = Vec::new();

    for (idx, ch) in text.char_indices() {
        if ch != trigger || !is_inline_trigger_start(text, idx, trigger) {
            continue;
        }

        let name_start = idx + ch.len_utf8();
        let rest = &text[name_start..];
        let raw_len = rest
            .char_indices()
            .find(|(_, c)| !is_skill_name_char(*c, trigger))
            .map_or(rest.len(), |(i, _)| i);
        let name = rest[..raw_len].trim_end_matches([':', '.']);
        if name.is_empty() {
            continue;
        }

        let after = rest[raw_len..].chars().next();
        if !is_inline_skill_trailing_boundary(after) || !seen.insert(name) {
            continue;
        }
        let Some(meta) = skills.get(name) else {
            continue;
        };
        if !meta.user_invocable {
            continue;
        }
        if active_context_tags
            .iter()
            .any(|tag| tag_matches_skill(tag, name))
        {
            continue;
        }
        let Ok(body) = skills.load_body(name) else {
            continue;
        };
        context_tags.push(skill_tag(name));
        blocks.push(format_skill_block(name, body.trim()));
    }

    (blocks, context_tags)
}

fn is_inline_trigger_start(text: &str, idx: usize, trigger: char) -> bool {
    let prev_ok = text[..idx]
        .chars()
        .next_back()
        .is_none_or(|prev| prev != trigger && is_inline_trigger_leading_boundary(prev));
    let next_repeats = text[idx + trigger.len_utf8()..].starts_with(trigger);
    prev_ok && !next_repeats
}

fn is_inline_trigger_leading_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(ch, '(' | '[' | '{' | '<' | ',' | ';' | ':')
        || is_wide_or_unicode_punctuation(ch)
}

fn is_skill_name_char(ch: char, trigger: char) -> bool {
    ch != trigger && (ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
}

fn is_inline_skill_trailing_boundary(next: Option<char>) -> bool {
    next.is_none_or(|ch| {
        ch.is_whitespace()
            || matches!(
                ch,
                ')' | ']' | '}' | '>' | '!' | '?' | '"' | '\'' | '`' | ',' | ';' | ':'
            )
            || is_wide_or_unicode_punctuation(ch)
    })
}

fn is_wide_or_unicode_punctuation(ch: char) -> bool {
    ch.width() == Some(2)
        || (!ch.is_ascii()
            && matches!(
                get_general_category(ch),
                GeneralCategory::OpenPunctuation
                    | GeneralCategory::ClosePunctuation
                    | GeneralCategory::InitialPunctuation
                    | GeneralCategory::FinalPunctuation
                    | GeneralCategory::OtherPunctuation
                    | GeneralCategory::DashPunctuation
            ))
}
