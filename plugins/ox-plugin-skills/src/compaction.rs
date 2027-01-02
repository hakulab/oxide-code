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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{
        MIN_PRESERVED_SKILL_CHARS, format_preserved_skills_block,
        format_preserved_skills_block_with_budget,
    };
    use crate::registry::{SKILL_FILENAME, SkillRegistry};

    fn write_skill(root: &std::path::Path, dir: &str, name: &str, activation: &str, body: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join(SKILL_FILENAME),
            format!(
                "---\nname: {name}\ndescription: Desc\nactivation: {activation}\n---\n\n{body}\n"
            ),
        )
        .expect("write SKILL.md");
    }

    #[test]
    fn fair_budget_truncates_oversized_and_emits_pointers_below_floor() {
        let dir = TempDir::new().expect("tempdir");
        write_skill(dir.path(), "small", "small", "on-demand", "short body");
        let large_body = "x".repeat(600);
        write_skill(dir.path(), "large", "large", "on-demand", &large_body);
        write_skill(dir.path(), "always", "always", "always", "always body");
        write_skill(dir.path(), "pinned", "pinned", "on-demand", "pinned body");
        let registry = SkillRegistry::discover(&[dir.path().to_path_buf()]);

        let active = vec![
            "small".to_owned(),
            "skill:large".to_owned(),
            "skill:always".to_owned(),
            "skill:pinned".to_owned(),
        ];
        let pinned = vec!["skill:pinned".to_owned()];

        let (block, tags) =
            format_preserved_skills_block_with_budget(&active, &pinned, &registry, 320);
        let block = block.expect("preserved block");
        assert_eq!(tags, vec!["skill:large", "skill:small"]);
        assert!(block.contains("short body"));
        assert!(block.contains(super::TRUNCATION_MARKER));
        assert!(!block.contains("always body"));
        assert!(!block.contains("pinned body"));

        // Budget below MIN_PRESERVED_SKILL_CHARS emits load_skill pointers.
        let (pointer_block, pointer_tags) = format_preserved_skills_block_with_budget(
            &["skill:large".to_owned()],
            &[],
            &registry,
            MIN_PRESERVED_SKILL_CHARS - 10,
        );
        let pointer_block = pointer_block.expect("pointer block");
        assert_eq!(pointer_tags, vec!["skill:large"]);
        assert!(pointer_block.contains(r#"call load_skill("large")"#));

        // XML attribute characters in skill names are escaped.
        write_skill(dir.path(), "xml", r#"a"b&c"#, "on-demand", "xml body");
        let xml_registry = SkillRegistry::discover(&[dir.path().to_path_buf()]);
        let (escaped, _) =
            format_preserved_skills_block(&[r#"skill:a"b&c"#.to_owned()], &[], &xml_registry);
        assert!(
            escaped
                .expect("escaped")
                .contains(r#"name="a&quot;b&amp;c""#)
        );
    }
}
