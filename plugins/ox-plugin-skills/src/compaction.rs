//! Fair-budget `<active-skills>` preservation for `PreCompact` hooks.

use std::collections::BTreeSet;

use indoc::formatdoc;
use ox_protocol::budget::{allocate_fair_budgets, truncate_chars_with_marker};

use crate::registry::{
    SKILL_TAG_PREFIX, SkillActivation, SkillRegistry, format_skill_block, skill_tag,
};

/// Maximum total characters of active on-demand skill bodies preserved across compaction.
pub const MAX_PRESERVED_SKILLS_CHARS: usize = 16_000;

const ACTIVE_SKILLS_OPEN_TAG: &str = "<active-skills>";
const ACTIVE_SKILLS_CLOSE_TAG: &str = "</active-skills>";
const MIN_PRESERVED_SKILL_CHARS: usize = 64;
const TRUNCATION_MARKER: &str = "\n[truncated]";

/// Resolves `active_context_tags` against `skills` (matching both `"skill:<name>"` and legacy
/// bare `"<name>"` tags), skips [`SkillActivation::Always`] and `pinned_context` skills, and
/// formats a fair-budget `<active-skills>` block bounded by [`MAX_PRESERVED_SKILLS_CHARS`].
///
/// Returns `(preserved_block, preserved_context_tags)`.
#[must_use]
pub fn format_preserved_skills_block(
    active_context_tags: &[String],
    pinned_context: &[String],
    skills: &SkillRegistry,
) -> (Option<String>, Vec<String>) {
    format_preserved_skills_block_with_budget(
        active_context_tags,
        pinned_context,
        skills,
        MAX_PRESERVED_SKILLS_CHARS,
    )
}

/// Formats an `<active-skills>` block with an explicit character budget `max_chars`.
#[must_use]
pub fn format_preserved_skills_block_with_budget(
    active_context_tags: &[String],
    pinned_context: &[String],
    skills: &SkillRegistry,
    max_chars: usize,
) -> (Option<String>, Vec<String>) {
    let pinned: BTreeSet<&str> = pinned_context
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(|name| name.strip_prefix(SKILL_TAG_PREFIX).unwrap_or(name))
        .collect();

    let mut names = BTreeSet::new();
    for raw_tag in active_context_tags {
        let candidate = raw_tag.strip_prefix(SKILL_TAG_PREFIX).unwrap_or(raw_tag);
        if !candidate.is_empty() && !pinned.contains(candidate) {
            names.insert(candidate);
        }
    }

    let mut loaded = Vec::new();
    for name in names {
        let Some(skill) = skills.get(name) else {
            continue;
        };
        if skill.activation == SkillActivation::Always {
            continue;
        }
        let Ok(body) = skills.load_body(name) else {
            continue;
        };
        loaded.push((name, body));
    }

    if loaded.is_empty() {
        return (None, Vec::new());
    }

    let preserved_tags: Vec<String> = loaded.iter().map(|(name, _)| skill_tag(name)).collect();

    let wrapper_overhead: usize = loaded
        .iter()
        .map(|(name, _)| format_skill_block(name, "").chars().count() + 1)
        .sum();
    let body_budget = max_chars.saturating_sub(wrapper_overhead);
    let body_lengths: Vec<usize> = loaded
        .iter()
        .map(|(_, body)| body.chars().count())
        .collect();
    let allocations = allocate_fair_budgets(&body_lengths, body_budget);

    let mut entries = String::new();
    for (((name, body), body_len), alloc) in loaded.into_iter().zip(body_lengths).zip(allocations) {
        if !entries.is_empty() {
            entries.push('\n');
        }

        if body_len <= alloc {
            let entry = format_skill_block(name, &body);
            entries.push_str(&entry);
        } else if alloc < MIN_PRESERVED_SKILL_CHARS {
            let pointer = format!(r#"<!-- omitted over budget: call load_skill("{name}") -->"#);
            entries.push_str(&pointer);
        } else {
            let truncated = truncate_chars_with_marker(&body, alloc, TRUNCATION_MARKER);
            let entry = format_skill_block(name, &truncated);
            entries.push_str(&entry);
        }
    }

    (
        Some(formatdoc! {"
            {ACTIVE_SKILLS_OPEN_TAG}
            {entries}
            {ACTIVE_SKILLS_CLOSE_TAG}"
        }),
        preserved_tags,
    )
}
