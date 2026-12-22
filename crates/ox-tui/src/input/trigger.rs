//! Unified configurable trigger router for slash commands, skills, and workspace files.

use std::collections::HashSet;
use std::path::Path;

use ox_core::skills::SkillRegistry;
use walkdir::WalkDir;

use crate::input::command::CommandRegistry;
use crate::input::is_subsequence;
use crate::style::config::TuiTriggerConfig;

const MAX_FILE_WALK_ENTRIES: usize = 5_000;
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    Command,
    Skill,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerScope {
    /// Active only at the start of input (ignoring leading whitespace).
    LineStart,
    /// Active at the start of input or after whitespace, CJK text, or prose/opening punctuation.
    Inline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerCandidate {
    /// Without the trigger prefix, and also used as the deduplication key.
    pub label: String,
    /// Includes the trigger prefix.
    pub insert_text: String,
    pub description: String,
    pub source_tag: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct TriggerContext<'a> {
    pub commands: &'a CommandRegistry,
    pub skills: Option<&'a SkillRegistry>,
    pub cwd: Option<&'a Path>,
    pub cached_files: Option<&'a [String]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTrigger {
    pub prefix: char,
    pub start_byte: usize,
    pub end_byte: usize,
    pub query: String,
    pub candidates: Vec<TriggerCandidate>,
    pub selected: usize,
}

impl ActiveTrigger {
    /// Wraps around.
    pub const fn select_next(&mut self) {
        if self.candidates.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.candidates.len();
    }

    /// Wraps around.
    pub const fn select_prev(&mut self) {
        if self.candidates.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            self.candidates.len() - 1
        } else {
            self.selected - 1
        };
    }

    #[must_use]
    pub fn selected_candidate(&self) -> Option<&TriggerCandidate> {
        self.candidates.get(self.selected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerRouter {
    config: TuiTriggerConfig,
}

impl TriggerRouter {
    #[must_use]
    pub const fn from_config(cfg: &TuiTriggerConfig) -> Self {
        Self { config: *cfg }
    }

    /// Detects an active trigger token ending at `cursor`, deduplicating exact `label` collisions
    /// in priority order (command, skill, file).
    #[must_use]
    pub fn detect(
        &self,
        text: &str,
        cursor: usize,
        ctx: &TriggerContext<'_>,
    ) -> Option<ActiveTrigger> {
        let (token_start, end_byte) = self.active_token_range(text, cursor)?;
        let token = &text[token_start..end_byte];
        let mut chars = token.chars();
        let prefix = chars.next()?;
        let query = chars.as_str();
        let at_line_start = text[..token_start].trim().is_empty();

        let sources = [
            (
                TriggerSource::Command,
                TriggerScope::LineStart,
                self.config.command,
            ),
            (
                TriggerSource::Skill,
                TriggerScope::Inline,
                self.config.skill,
            ),
            (TriggerSource::File, TriggerScope::Inline, self.config.file),
        ];

        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        let mut matched_any = false;
        for (source, scope, trigger_prefix) in sources {
            let scope_ok = match scope {
                TriggerScope::LineStart => at_line_start,
                TriggerScope::Inline => true,
            };
            if trigger_prefix != prefix || !scope_ok {
                continue;
            }
            matched_any = true;
            let source_candidates = match source {
                TriggerSource::Command => command_candidates(prefix, query, ctx),
                TriggerSource::Skill => skill_candidates(prefix, query, ctx),
                TriggerSource::File => file_candidates(prefix, query, ctx),
            };
            for candidate in source_candidates {
                if seen.insert(candidate.label.clone()) {
                    candidates.push(candidate);
                }
            }
        }

        if !matched_any || candidates.is_empty() {
            return None;
        }

        Some(ActiveTrigger {
            prefix,
            start_byte: token_start,
            end_byte,
            query: query.to_owned(),
            candidates,
            selected: 0,
        })
    }

    /// Returns the prefix character of the active trigger token ending at `cursor`, if any.
    #[must_use]
    pub fn active_prefix(&self, text: &str, cursor: usize) -> Option<char> {
        let (start, end) = self.active_token_range(text, cursor)?;
        text[start..end].chars().next()
    }

    /// Returns the byte range `(start, end)` of the active trigger token ending at `cursor`, if any.
    #[must_use]
    pub fn active_token_range(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let end = text.floor_char_boundary(cursor);
        let ws_start = text[..end]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        let slice = &text[ws_start..end];
        if slice.is_empty() {
            return None;
        }

        for (rel_idx, ch) in slice.char_indices().rev() {
            if ch != self.config.skill && ch != self.config.file {
                continue;
            }
            let prev_ok = slice[..rel_idx]
                .chars()
                .next_back()
                .is_none_or(|prev| prev != ch && is_inline_trigger_boundary(prev));
            let next_repeats = slice[rel_idx + ch.len_utf8()..].starts_with(ch);
            if prev_ok && !next_repeats {
                return Some((ws_start + rel_idx, end));
            }
        }

        if text[..ws_start].trim().is_empty() && slice.starts_with(self.config.command) {
            return Some((ws_start, end));
        }

        None
    }
}

fn command_candidates(
    prefix: char,
    query: &str,
    ctx: &TriggerContext<'_>,
) -> Vec<TriggerCandidate> {
    let needle = query.to_ascii_lowercase();
    let mut ranked: Vec<(u8, TriggerCandidate)> = ctx
        .commands
        .specs()
        .into_iter()
        .filter_map(|spec| {
            let aliases = ctx.commands.aliases_for(&spec.name);
            let rank = command_match_rank(&spec.name, &aliases, &needle)?;
            Some((
                rank,
                TriggerCandidate {
                    label: spec.name.clone(),
                    insert_text: format!("{prefix}{}", spec.name),
                    description: spec.description.clone(),
                    source_tag: "[cmd]",
                },
            ))
        })
        .collect();
    ranked
        .sort_by(|(a_rank, a), (b_rank, b)| a_rank.cmp(b_rank).then_with(|| a.label.cmp(&b.label)));
    ranked.into_iter().map(|(_, candidate)| candidate).collect()
}

fn command_match_rank(name: &str, aliases: &[&str], needle: &str) -> Option<u8> {
    if needle.is_empty() {
        return Some(0);
    }
    let lower = name.to_ascii_lowercase();
    if lower == needle
        || aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(needle))
    {
        return Some(0);
    }
    let suffix = lower.split_once(':').map(|(_, s)| s);
    if suffix == Some(needle) {
        return Some(1);
    }
    if lower.starts_with(needle) {
        return Some(2);
    }
    if suffix.is_some_and(|s| s.starts_with(needle)) {
        return Some(3);
    }
    if lower.contains(needle) {
        return Some(4);
    }
    is_subsequence(&lower, needle).then_some(5)
}

fn skill_candidates(prefix: char, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate> {
    let Some(skills) = ctx.skills else {
        return Vec::new();
    };
    let needle = query.to_ascii_lowercase();
    let mut matches: Vec<TriggerCandidate> = skills
        .user_invocable()
        .into_iter()
        .filter(|skill| skill.name.to_ascii_lowercase().contains(&needle))
        .map(|skill| TriggerCandidate {
            label: skill.name.clone(),
            insert_text: format!("{prefix}{}", skill.name),
            description: skill.description.clone(),
            source_tag: "[skill]",
        })
        .collect();
    sort_by_prefix_then_label(&mut matches, &needle);
    matches
}

fn file_candidates(prefix: char, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate> {
    let needle = query.to_ascii_lowercase();
    let owned_files;
    let files: &[String] = if let Some(cached) = ctx.cached_files {
        cached
    } else if let Some(root) = ctx.cwd {
        owned_files = collect_workspace_files(root);
        &owned_files
    } else {
        return Vec::new();
    };

    let mut matches: Vec<TriggerCandidate> = files
        .iter()
        .filter(|rel| rel.to_ascii_lowercase().contains(&needle))
        .map(|rel| TriggerCandidate {
            insert_text: format!("{prefix}{rel}"),
            label: rel.clone(),
            description: String::new(),
            source_tag: "[file]",
        })
        .collect();
    sort_by_prefix_then_label(&mut matches, &needle);
    matches
}

#[must_use]
pub(crate) fn collect_workspace_files(root: &Path) -> Vec<String> {
    WalkDir::new(root)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_skipped_dir(entry))
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_type().is_dir())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(root)
                .ok()
                .map(|rel| rel.to_string_lossy().into_owned())
        })
        .take(MAX_FILE_WALK_ENTRIES)
        .collect()
}

fn is_skipped_dir(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir()
        && entry
            .file_name()
            .to_str()
            .is_some_and(|name| SKIPPED_DIRS.contains(&name))
}

fn sort_by_prefix_then_label(candidates: &mut [TriggerCandidate], needle: &str) {
    let needle_bytes = needle.as_bytes();
    candidates.sort_by(|a, b| {
        let a_starts = a
            .label
            .as_bytes()
            .get(..needle_bytes.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle_bytes));
        let b_starts = b
            .label
            .as_bytes()
            .get(..needle_bytes.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle_bytes));
        b_starts.cmp(&a_starts).then_with(|| a.label.cmp(&b.label))
    });
}

/// Prepends `<skill>` blocks for unique `user_invocable` `<trigger><name>` tokens in order of
/// first appearance, leaving unknown tokens untouched.
#[must_use]
pub fn expand_inline_skills(text: &str, trigger: char, skills: &SkillRegistry) -> String {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut blocks = Vec::new();
    let mut prev: Option<char> = None;

    for (idx, ch) in text.char_indices() {
        let boundary_ok = prev.is_none_or(|p| p != trigger && is_inline_trigger_boundary(p));
        prev = Some(ch);
        if ch != trigger || !boundary_ok {
            continue;
        }

        let name_start = idx + ch.len_utf8();
        let rest = &text[name_start..];
        let raw_len = rest
            .char_indices()
            .find(|(_, c)| !is_skill_name_char(*c, trigger))
            .map_or(rest.len(), |(i, _)| i);
        let name = rest[..raw_len].trim_end_matches(':');
        if name.is_empty() {
            continue;
        }

        let after = &text[name_start + name.len()..];
        if !is_inline_skill_trailing_boundary(after) || !seen.insert(name) {
            continue;
        }
        let Some(meta) = skills.get(name) else {
            continue;
        };
        if !meta.user_invocable {
            continue;
        }
        let Ok(body) = skills.load_body(name) else {
            continue;
        };
        blocks.push(ox_core::skills::format_skill_block(name, body.trim()));
    }

    if blocks.is_empty() {
        return text.to_owned();
    }

    format!("{}\n\n{text}", blocks.join("\n\n"))
}

fn is_inline_trigger_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || is_ascii_inline_boundary_punctuation(ch)
        || is_cjk_or_unicode_punctuation(ch)
}

fn is_ascii_inline_boundary_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '(' | '[' | '{' | '<' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '`'
    )
}

fn is_cjk_or_unicode_punctuation(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x2000..=0x206F     // General Punctuation
        | 0x2E00..=0x2E7F     // Supplemental Punctuation
        | 0x2E80..=0x2FDF     // CJK Radicals Supplement, Kangxi Radicals
        | 0x3000..=0x303F     // CJK Symbols and Punctuation
        | 0x3040..=0x309F     // Hiragana
        | 0x30A0..=0x30FF     // Katakana
        | 0x3100..=0x312F     // Bopomofo
        | 0x3130..=0x318F     // Hangul Compatibility Jamo
        | 0x31A0..=0x31BF     // Bopomofo Extended
        | 0x31F0..=0x31FF     // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF     // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs
        | 0xA960..=0xA97F     // Hangul Jamo Extended-A
        | 0xAC00..=0xD7AF     // Hangul Syllables
        | 0xD7B0..=0xD7FF     // Hangul Jamo Extended-B
        | 0xF900..=0xFAFF     // CJK Compatibility Ideographs
        | 0xFE10..=0xFE1F     // Vertical Forms
        | 0xFE30..=0xFE4F     // CJK Compatibility Forms
        | 0xFE50..=0xFE6F     // Small Form Variants
        | 0xFF00..=0xFFEF     // Halfwidth and Fullwidth Forms
        | 0x20000..=0x2EE5F   // CJK Unified Ideographs Extensions B-F, I
        | 0x2F800..=0x2FA1F   // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x323AF   // CJK Unified Ideographs Extensions G-H
    )
}

fn is_skill_name_char(ch: char, trigger: char) -> bool {
    ch != trigger && (ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':'))
}

fn is_inline_skill_trailing_boundary(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        Some(ch) if ch.is_whitespace() || is_cjk_or_unicode_punctuation(ch) => true,
        None | Some(')' | ']' | '}' | '>' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '`') => true,
        Some('.') => !chars
            .next()
            .is_some_and(|next| next.is_ascii_alphanumeric() || next == '_'),
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
    use tempfile::TempDir;

    use super::{TriggerContext, TriggerRouter, expand_inline_skills};
    use crate::input::command::CommandRegistry;
    use crate::style::config::TuiTriggerConfig;
    use crate::test_support::{mock_plugin, plugin_cmd};

    #[test]
    fn shared_prefix_merges_commands_and_skills_at_line_start_and_skills_only_inline() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());
        let commands = CommandRegistry::with_builtins();
        let cfg = TuiTriggerConfig {
            command: '/',
            shell: '!',
            file: '@',
            skill: '/',
            shell_inject_default: true,
        };
        let router = TriggerRouter::from_config(&cfg);
        let ctx = TriggerContext {
            commands: &commands,
            skills: Some(&skills),
            cwd: Some(temp.path()),
            cached_files: None,
        };

        let at_start = router.detect("/", 1, &ctx).expect("trigger at line start");
        let help_entry = at_start
            .candidates
            .iter()
            .find(|c| c.label == "help")
            .expect("help candidate");
        assert_eq!(help_entry.source_tag, "[cmd]");
        assert_eq!(
            at_start
                .candidates
                .iter()
                .filter(|c| c.label == "help")
                .count(),
            1
        );
        let review_entry = at_start
            .candidates
            .iter()
            .find(|c| c.label == "review")
            .expect("review skill candidate");
        assert_eq!(review_entry.source_tag, "[skill]");
        assert_eq!(review_entry.insert_text, "/review");

        let text = "please /rev";
        let inline = router
            .detect(text, text.len(), &ctx)
            .expect("inline skill trigger");
        assert_eq!(inline.start_byte, 7);
        assert_eq!(inline.query, "rev");
        assert_eq!(inline.candidates.len(), 1);
        assert_eq!(inline.candidates[0].label, "review");
        assert_eq!(inline.candidates[0].source_tag, "[skill]");
    }

    #[test]
    fn file_trigger_walks_workspace_and_skips_ignored_dirs() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        std::fs::create_dir_all(temp.path().join("target")).unwrap();
        std::fs::create_dir_all(temp.path().join("node_modules")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(temp.path().join(".git/HEAD"), "ref").unwrap();
        std::fs::write(temp.path().join("target/out"), "bin").unwrap();
        std::fs::write(temp.path().join("node_modules/pkg.js"), "").unwrap();

        let commands = CommandRegistry::with_builtins();
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: None,
            cwd: Some(temp.path()),
            cached_files: None,
        };

        let active = router
            .detect("check @main", "check @main".len(), &ctx)
            .expect("file trigger");
        assert_eq!(active.candidates.len(), 1);
        assert_eq!(active.candidates[0].label, "src/main.rs");
        assert_eq!(active.candidates[0].insert_text, "@src/main.rs");
        assert_eq!(active.candidates[0].source_tag, "[file]");
    }

    #[test]
    fn walk_workspace_files_terminates_on_symlink_cycle() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::os::unix::fs::symlink(temp.path(), temp.path().join("src/loop")).unwrap();

        let files = super::collect_workspace_files(temp.path());

        assert!(files.iter().any(|path| path == "src/main.rs"));
    }

    #[test]
    fn collect_workspace_files_descends_into_symlink_root_without_empty_entry() {
        let temp = TempDir::new().expect("tempdir");
        let real_root = temp.path().join("workspace");
        std::fs::create_dir_all(real_root.join("src")).unwrap();
        std::fs::write(real_root.join("src/main.rs"), "fn main() {}").unwrap();
        let symlink_root = temp.path().join("link-workspace");
        std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();

        let files = super::collect_workspace_files(&symlink_root);

        assert_eq!(files, vec!["src/main.rs"]);
    }

    #[test]
    fn expand_inline_skills_expands_unique_known_tokens_and_preserves_unknowns() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());

        let untouched = expand_inline_skills("echo $HOME and $PATH", '$', &skills);
        assert_eq!(untouched, "echo $HOME and $PATH");

        let expanded = expand_inline_skills("please $review this and $review $HOME", '$', &skills);
        assert_eq!(expanded.matches(r#"<skill name="review">"#).count(), 1);
        assert!(expanded.contains("Inspect all modified files carefully."));
        assert!(expanded.ends_with("please $review this and $review $HOME"));
    }

    #[test]
    fn detect_suppresses_mid_word_slash_at_and_skill_triggers() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");
        let skills = sample_skills(temp.path());
        let commands = CommandRegistry::with_builtins();
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: Some(&skills),
            cwd: Some(temp.path()),
            cached_files: None,
        };

        let suppressed = [
            ("url with slash", "https://example.com/help"),
            ("relative path with slash", "path/to/file"),
            ("email with at", "user@example.com"),
            ("mid-word file trigger", "foo@main"),
            ("mid-word skill trigger", "price$review"),
            ("mid-line command trigger", "please /help"),
        ];

        for (name, input) in suppressed {
            assert_eq!(
                router.detect(input, input.len(), &ctx),
                None,
                "{name}: `{input}` must not activate a trigger"
            );
        }
    }

    #[test]
    fn detect_allows_inline_triggers_after_cjk_and_punctuation() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::create_dir_all(temp.path().join("文档")).expect("create cjk dir");
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");
        std::fs::write(temp.path().join("文档/说明.md"), "# 说明").expect("write cjk doc");
        let skills = sample_skills(temp.path());
        let commands = CommandRegistry::with_builtins();
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: Some(&skills),
            cwd: Some(temp.path()),
            cached_files: None,
        };

        let skill_cases = [
            ("cjk prefix", "用$rev", "用".len()),
            ("fullwidth comma", "，$rev", "，".len()),
            ("opening paren", "($rev", 1),
            ("hiragana prefix", "あ$rev", "あ".len()),
            ("katakana prefix", "ア$rev", "ア".len()),
            ("hangul prefix", "한$rev", "한".len()),
            ("bopomofo prefix", "ㄅ$rev", "ㄅ".len()),
            ("unicode quote", "「$rev", "「".len()),
            (
                "file then comma then skill",
                "@src/main.rs,$rev",
                "@src/main.rs,".len(),
            ),
        ];

        for (name, input, expected_start) in skill_cases {
            let active = router
                .detect(input, input.len(), &ctx)
                .unwrap_or_else(|| panic!("{name}: `{input}` should activate skill trigger"));
            assert_eq!(active.prefix, '$', "{name}");
            assert_eq!(active.start_byte, expected_start, "{name}");
            assert_eq!(active.end_byte, input.len(), "{name}");
            assert_eq!(active.query, "rev", "{name}");
            assert_eq!(active.candidates[0].label, "review", "{name}");
            assert_eq!(
                router.active_prefix(input, input.len()),
                Some('$'),
                "{name}"
            );
        }

        let file_cases = [
            (
                "cjk before ascii path",
                "看@src/main",
                "看".len(),
                "src/main.rs",
            ),
            (
                "cjk before cjk path",
                "看@文档/说明.md",
                "看".len(),
                "文档/说明.md",
            ),
            (
                "skill then cjk then file",
                "用$review看@main",
                "用$review看".len(),
                "src/main.rs",
            ),
        ];

        for (name, input, expected_start, expected_label) in file_cases {
            let active = router
                .detect(input, input.len(), &ctx)
                .unwrap_or_else(|| panic!("{name}: `{input}` should activate file trigger"));
            assert_eq!(active.prefix, '@', "{name}");
            assert_eq!(active.start_byte, expected_start, "{name}");
            assert_eq!(active.end_byte, input.len(), "{name}");
            assert_eq!(active.candidates[0].label, expected_label, "{name}");
            assert_eq!(
                router.active_prefix(input, input.len()),
                Some('@'),
                "{name}"
            );
        }

        let mixed = "用$review看@main";
        let mid_cursor = "用$review".len();
        let mid_active = router
            .detect(mixed, mid_cursor, &ctx)
            .expect("mid-string cursor after skill");
        assert_eq!(mid_active.prefix, '$');
        assert_eq!(mid_active.start_byte, "用".len());
        assert_eq!(mid_active.end_byte, mid_cursor);
        assert_eq!(mid_active.candidates[0].label, "review");

        assert_eq!(router.active_token_range("用$rev", 1), None);
        assert_eq!(router.detect("用$rev", 1, &ctx), None);
        let cjk_path = "看@文档/说明.md";
        let mid_cjk_cursor = "看@文".len() + 1;
        let floored = router
            .detect(cjk_path, mid_cjk_cursor, &ctx)
            .expect("floored mid-char cursor");
        assert_eq!(floored.end_byte, "看@文".len());
        assert_eq!(floored.query, "文");
    }

    #[test]
    fn detect_suppresses_cjk_command_and_identifier_operator_repeat_triggers() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).expect("create src");
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");
        let skills = sample_skills(temp.path());
        let commands = CommandRegistry::with_builtins();
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: Some(&skills),
            cwd: Some(temp.path()),
            cached_files: None,
        };

        let suppressed = [
            ("cjk before slash command", "用/help"),
            ("ascii email", "foo@bar.com"),
            ("non-cjk accented email", "café@bar.com"),
            ("ascii identifier before skill", "a$review"),
            ("repeated skill prefix", "$$review"),
            ("cjk repeated skill prefix", "用$$review"),
            ("repeated file prefix", "@@main"),
            ("assignment before skill", "FOO=$review"),
            ("slash before file", "path/@main"),
            ("dot-slash before file", "./@main"),
            ("closing paren before skill", ")$review"),
            ("closing bracket before skill", "]$review"),
            ("closing brace before skill", "}$review"),
            ("closing angle before skill", ">$review"),
        ];

        for (name, input) in suppressed {
            assert_eq!(
                router.detect(input, input.len(), &ctx),
                None,
                "{name}: `{input}` must not activate a trigger"
            );
            assert_eq!(
                router.active_prefix(input, input.len()),
                None,
                "{name}: `{input}` must not report an active prefix"
            );
        }
    }

    #[test]
    fn expand_inline_skills_handles_cjk_punctuation_dedup_and_suppression() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());

        let cjk = expand_inline_skills("用$review检查一下", '$', &skills);
        assert_eq!(cjk.matches(r#"<skill name="review">"#).count(), 1);
        assert!(cjk.ends_with("用$review检查一下"));

        let multi = expand_inline_skills("用$review，再用$help！再来$review。", '$', &skills);
        let review_pos = multi
            .find(r#"<skill name="review">"#)
            .expect("review block");
        let help_pos = multi.find(r#"<skill name="help">"#).expect("help block");
        assert!(
            review_pos < help_pos,
            "blocks must preserve first appearance order"
        );
        assert_eq!(multi.matches(r#"<skill name="review">"#).count(), 1);
        assert_eq!(multi.matches(r#"<skill name="help">"#).count(), 1);

        for input in [
            "($review)",
            "[$review]",
            "Please run $review.",
            "Please run $review: check this",
        ] {
            let expanded = expand_inline_skills(input, '$', &skills);
            assert_eq!(
                expanded.matches(r#"<skill name="review">"#).count(),
                1,
                "`{input}` should expand"
            );
        }

        for input in [
            "$review.rs",
            "$review/foo",
            "a$review",
            "$$review",
            "FOO=$review",
            "café$review",
        ] {
            assert_eq!(
                expand_inline_skills(input, '$', &skills),
                input,
                "`{input}` must stay untouched"
            );
        }
    }

    #[tokio::test]
    async fn slash_completion_matches_plugin_commands_by_full_name_suffix_and_fuzzy_query() {
        let metrics = mock_plugin(
            "ox-metrics",
            vec![
                plugin_cmd("stats", "Usage statistics"),
                plugin_cmd("deploy", "Metrics deploy"),
            ],
        )
        .await;
        let ops = mock_plugin("ox-ops", vec![plugin_cmd("deploy", "Ops deploy")]).await;
        let mut commands = CommandRegistry::with_builtins();
        _ = commands.register_plugin_commands(&[metrics, ops]);
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: None,
            cwd: None,
            cached_files: None,
        };

        let stats_trigger = router
            .detect("/stat", "/stat".len(), &ctx)
            .expect("stats trigger");
        let stats_labels: Vec<(&str, &str, &str)> = stats_trigger
            .candidates
            .iter()
            .map(|c| (c.label.as_str(), c.insert_text.as_str(), c.source_tag))
            .collect();
        assert_eq!(
            stats_labels,
            vec![("ox-metrics:stats", "/ox-metrics:stats", "[cmd]")]
        );

        let deploy_trigger = router
            .detect("/deploy", "/deploy".len(), &ctx)
            .expect("deploy trigger");
        let deploy_labels: Vec<&str> = deploy_trigger
            .candidates
            .iter()
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(deploy_labels, vec!["ox-metrics:deploy", "ox-ops:deploy"]);

        let fuzzy_trigger = router
            .detect("/sts", "/sts".len(), &ctx)
            .expect("fuzzy trigger");
        assert!(
            fuzzy_trigger
                .candidates
                .iter()
                .any(|c| c.label == "ox-metrics:stats")
        );
    }

    #[tokio::test]
    async fn slash_completion_ranks_exact_alias_and_exact_suffix_above_prefix_matches() {
        let alpha = mock_plugin(
            "alpha",
            vec![
                plugin_cmd("stats-all", "All stats"),
                plugin_cmd("exit", "Plugin exit"),
            ],
        )
        .await;
        let beta = mock_plugin("beta", vec![plugin_cmd("stats", "Exact stats")]).await;
        let mut commands = CommandRegistry::with_builtins();
        _ = commands.register_plugin_commands(&[alpha, beta]);
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let ctx = TriggerContext {
            commands: &commands,
            skills: None,
            cwd: None,
            cached_files: None,
        };

        let exit_trigger = router
            .detect("/exit", "/exit".len(), &ctx)
            .expect("exit trigger");
        assert_eq!(exit_trigger.candidates[0].label, "quit");
        assert_eq!(exit_trigger.candidates[1].label, "alpha:exit");

        let stats_trigger = router
            .detect("/stats", "/stats".len(), &ctx)
            .expect("stats trigger");
        assert_eq!(stats_trigger.candidates[0].label, "beta:stats");
        assert_eq!(stats_trigger.candidates[1].label, "alpha:stats-all");
    }

    fn write_skill(root: &std::path::Path, dir: &str, content: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join(SKILL_FILENAME), content).expect("write SKILL.md");
    }

    fn sample_skills(root: &std::path::Path) -> SkillRegistry {
        write_skill(
            root,
            "review",
            indoc! {"
                ---
                name: review
                description: Review changes for correctness
                ---

                Inspect all modified files carefully.
            "},
        );
        write_skill(
            root,
            "help",
            indoc! {"
                ---
                name: help
                description: Skill colliding with /help
                ---

                Skill help body.
            "},
        );
        SkillRegistry::discover(&[root.to_path_buf()])
    }
}
