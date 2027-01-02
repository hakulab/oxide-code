//! Inline `$skill` trigger scanning and block expansion for `UserPromptSubmit`.

use std::collections::HashSet;

use ox_protocol::prompt::{is_inline_trigger_start, is_wide_or_unicode_punctuation};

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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::collect_inline_skill_blocks;
    use crate::registry::{SKILL_FILENAME, SkillRegistry};

    fn write_skill(root: &std::path::Path, name: &str, body: &str, invocable: bool) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create skill dir");
        std::fs::write(
            dir.join(SKILL_FILENAME),
            format!(
                "---\nname: {name}\ndescription: Desc {name}\nuser-invocable: {invocable}\n---\n\n{body}\n"
            ),
        )
        .expect("write SKILL.md");
    }

    #[test]
    fn expands_cjk_punctuation_deduplicates_and_skips_active_or_hidden_skills() {
        let dir = TempDir::new().expect("tempdir");
        write_skill(dir.path(), "review", "Check edge cases.", true);
        write_skill(dir.path(), "lint", "Run clippy.", true);
        write_skill(dir.path(), "hidden", "Internal only.", false);
        let registry = SkillRegistry::discover(&[dir.path().to_path_buf()]);

        let (blocks, tags) = collect_inline_skill_blocks(
            "用$review（重点）再用$review和$lint！跳过$hidden和$$review以及$HOME",
            '$',
            &registry,
            &[],
        );
        assert_eq!(tags, vec!["skill:review", "skill:lint"]);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].contains("Check edge cases."));
        assert!(blocks[1].contains("Run clippy."));

        // Already-active skill (canonical or legacy bare tag) is skipped.
        let (blocks, tags) = collect_inline_skill_blocks(
            "please $review and $lint",
            '$',
            &registry,
            &["review".to_owned(), "skill:lint".to_owned()],
        );
        assert_eq!(blocks, Vec::<String>::new());
        assert_eq!(tags, Vec::<String>::new());

        // Ambiguous trailing syntax stays untouched.
        for ignored in ["$review(arg)", "$review.rs", "a$review", "$$review"] {
            let (blocks, tags) = collect_inline_skill_blocks(ignored, '$', &registry, &[]);
            assert_eq!(
                blocks,
                Vec::<String>::new(),
                "`{ignored}` should not expand"
            );
            assert_eq!(
                tags,
                Vec::<String>::new(),
                "`{ignored}` should emit no tags"
            );
        }
    }
}
