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
enum TriggerSource {
    Command,
    Skill,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerScope {
    /// Active only at the start of input (ignoring leading whitespace).
    LineStart,
    /// Active at the start of input or after whitespace, CJK text, or prose or opening punctuation.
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
pub(crate) struct TriggerContext<'a> {
    pub(crate) commands: &'a CommandRegistry,
    pub(crate) skills: Option<&'a SkillRegistry>,
    pub(crate) cwd: Option<&'a Path>,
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
pub(crate) struct TriggerRouter {
    config: TuiTriggerConfig,
}

impl TriggerRouter {
    #[must_use]
    pub(crate) const fn from_config(cfg: &TuiTriggerConfig) -> Self {
        Self { config: *cfg }
    }

    /// Detects an active trigger token ending at `cursor`, deduplicating exact `label` collisions
    /// in priority order (command, skill, file). Populates `cached_files` from `ctx.cwd` when
    /// `None` while the cursor stays on a file trigger token, and clears it otherwise.
    #[must_use]
    pub(crate) fn detect_with_file_cache(
        &self,
        text: &str,
        cursor: usize,
        ctx: &TriggerContext<'_>,
        cached_files: &mut Option<Vec<String>>,
    ) -> Option<ActiveTrigger> {
        let Some((token_start, end_byte)) = self.active_token_range(text, cursor) else {
            *cached_files = None;
            return None;
        };
        let token = &text[token_start..end_byte];
        let mut chars = token.chars();
        let Some(prefix) = chars.next() else {
            *cached_files = None;
            return None;
        };
        let query = chars.as_str();
        let at_line_start = text[..token_start].trim().is_empty();

        if prefix == self.config.file {
            if cached_files.is_none()
                && let Some(root) = ctx.cwd
            {
                *cached_files = Some(collect_workspace_files(root));
            }
        } else {
            *cached_files = None;
        }

        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for (source, scope, trigger_prefix) in self.sources() {
            let scope_ok = match scope {
                TriggerScope::LineStart => at_line_start,
                TriggerScope::Inline => true,
            };
            if trigger_prefix != prefix || !scope_ok {
                continue;
            }
            let source_candidates = match source {
                TriggerSource::Command => command_candidates(prefix, query, ctx),
                TriggerSource::Skill => skill_candidates(prefix, query, ctx),
                TriggerSource::File => file_candidates(prefix, query, cached_files.as_deref()),
            };
            for candidate in source_candidates {
                if seen.insert(candidate.label.clone()) {
                    candidates.push(candidate);
                }
            }
        }

        if candidates.is_empty() {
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

    /// Prepends `<skill>` blocks for unique `user_invocable` `<skill><name>` tokens in order of
    /// first appearance, leaving unknown tokens and shell-prefixed inputs untouched.
    #[must_use]
    pub(crate) fn expand_inline_skills(&self, text: &str, skills: &SkillRegistry) -> String {
        if text.trim_start().starts_with(self.config.shell) {
            return text.to_owned();
        }

        let trigger = self.config.skill;
        let mut seen: HashSet<&str> = HashSet::new();
        let mut blocks = Vec::new();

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

        let joined = blocks.join("\n\n");
        format!("{joined}\n\n{text}")
    }

    #[cfg(test)]
    fn detect(&self, text: &str, cursor: usize, ctx: &TriggerContext<'_>) -> Option<ActiveTrigger> {
        self.detect_with_file_cache(text, cursor, ctx, &mut None)
    }

    /// Byte range `(start, end)` of the active trigger token ending at `cursor`, if any.
    fn active_token_range(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let end = text.floor_char_boundary(cursor);
        if text[..end].trim_start().starts_with(self.config.shell) {
            return None;
        }
        let ws_start = text[..end]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        let slice = &text[ws_start..end];
        if slice.is_empty() {
            return None;
        }

        let sources = self.sources();
        for (rel_idx, ch) in slice.char_indices().rev() {
            let abs_idx = ws_start + rel_idx;
            let matches_source = sources.iter().any(|&(_, scope, prefix)| {
                prefix == ch
                    && match scope {
                        TriggerScope::LineStart => {
                            text[..abs_idx].trim().is_empty()
                                && !text[abs_idx + ch.len_utf8()..].starts_with(ch)
                        }
                        TriggerScope::Inline => is_inline_trigger_start(text, abs_idx, ch),
                    }
            });
            if matches_source {
                return Some((abs_idx, end));
            }
        }

        None
    }

    const fn sources(&self) -> [(TriggerSource, TriggerScope, char); 3] {
        [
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
        ]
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

fn file_candidates(
    prefix: char,
    query: &str,
    cached_files: Option<&[String]>,
) -> Vec<TriggerCandidate> {
    let Some(files) = cached_files else {
        return Vec::new();
    };
    let needle = query.to_ascii_lowercase();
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

fn collect_workspace_files(root: &Path) -> Vec<String> {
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
        || matches!(ch, '(' | '[' | '{' | '<')
        || is_ascii_inline_prose_punctuation(ch)
        || is_cjk_script(ch)
        || is_unicode_inline_prose_punctuation(ch)
        || is_unicode_opening_punctuation(ch)
}

fn is_skill_name_char(ch: char, trigger: char) -> bool {
    ch != trigger && (ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
}

fn is_inline_skill_trailing_boundary(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some(ch)
            if ch.is_whitespace()
                || matches!(ch, ')' | ']' | '}' | '>' | '!' | '?' | '"' | '\'' | '`')
                || is_ascii_inline_prose_punctuation(ch)
                || is_cjk_script(ch)
                || is_unicode_inline_prose_punctuation(ch)
                || is_unicode_closing_punctuation(ch) =>
        {
            true
        }
        Some('.') => !chars
            .next()
            .is_some_and(|next| next.is_ascii_alphanumeric() || next == '_'),
        Some(_) => false,
    }
}

fn is_ascii_inline_prose_punctuation(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':')
}

fn is_cjk_script(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x2E80..=0x2FDF     // CJK Radicals Supplement, Kangxi Radicals
        | 0x3005..=0x3007     // CJK iteration and zero marks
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
        | 0xFF65..=0xFFDC     // Halfwidth Katakana and Hangul
        | 0x20000..=0x2EE5F   // CJK Unified Ideographs Extensions B-F, I
        | 0x2F800..=0x2FA1F   // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x323AF   // CJK Unified Ideographs Extensions G-H
    )
}

fn is_unicode_inline_prose_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '、' | '。'
            | '，'
            | '．'
            | '：'
            | '；'
            | '！'
            | '？'
            | '｡'
            | '､'
            | '·'
            | '–'
            | '—'
            | '―'
            | '…'
            | '‧'
            | '•'
            | '〜'
            | '〰'
    ) || matches!(
        ch as u32,
        0xFE50..=0xFE52 | 0xFE54..=0xFE57 | 0xFE10..=0xFE16 | 0xFE19
    )
}

fn is_unicode_opening_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '（' | '［'
            | '｛'
            | '｟'
            | '｢'
            | '〈'
            | '《'
            | '「'
            | '『'
            | '【'
            | '〔'
            | '〖'
            | '〘'
            | '〚'
            | '〝'
            | '‘'
            | '“'
            | '‚'
            | '„'
            | '‹'
            | '«'
            | '﹙'
            | '﹛'
            | '﹝'
            | '︗'
    )
}

fn is_unicode_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '）' | '］'
            | '｝'
            | '｠'
            | '｣'
            | '〉'
            | '》'
            | '」'
            | '』'
            | '】'
            | '〕'
            | '〗'
            | '〙'
            | '〛'
            | '〞'
            | '〟'
            | '’'
            | '”'
            | '›'
            | '»'
            | '﹚'
            | '﹜'
            | '﹞'
            | '︘'
    )
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};
    use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
    use tempfile::TempDir;

    use super::{TriggerContext, TriggerRouter};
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

        let leading_ws = router
            .detect("  /help", "  /help".len(), &ctx)
            .expect("leading whitespace command");
        assert_eq!(leading_ws.start_byte, 2);
        assert_eq!(leading_ws.candidates[0].label, "help");
        assert_eq!(leading_ws.candidates[0].source_tag, "[cmd]");

        let text = "please /rev";
        let inline = router
            .detect(text, text.len(), &ctx)
            .expect("inline skill trigger");
        assert_eq!(inline.start_byte, 7);
        assert_eq!(inline.query, "rev");
        assert_eq!(inline.candidates.len(), 1);
        assert_eq!(inline.candidates[0].label, "review");
        assert_eq!(inline.candidates[0].source_tag, "[skill]");

        let cjk_inline = router
            .detect("用/help", "用/help".len(), &ctx)
            .expect("cjk inline shared slash skill");
        assert_eq!(cjk_inline.start_byte, "用".len());
        assert_eq!(cjk_inline.candidates.len(), 1);
        assert_eq!(cjk_inline.candidates[0].label, "help");
        assert_eq!(cjk_inline.candidates[0].source_tag, "[skill]");

        for repeated in ["//", "//help"] {
            assert_eq!(
                router.detect(repeated, repeated.len(), &ctx),
                None,
                "`{repeated}` must stay suppressed with shared slash prefix"
            );
            assert_eq!(router.active_token_range(repeated, repeated.len()), None);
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
        };

        let leading_ws = router
            .detect("  /help", "  /help".len(), &ctx)
            .expect("leading whitespace command");
        assert_eq!(leading_ws.prefix, '/');
        assert_eq!(leading_ws.start_byte, 2);
        assert_eq!(leading_ws.candidates[0].label, "help");

        let skill_cases = [
            ("cjk prefix", "用$rev", "用".len()),
            ("fullwidth comma", "，$rev", "，".len()),
            ("opening paren", "($rev", 1),
            ("hiragana prefix", "あ$rev", "あ".len()),
            ("katakana prefix", "ア$rev", "ア".len()),
            ("halfwidth katakana prefix", "ｱ$rev", "ｱ".len()),
            ("hangul prefix", "한$rev", "한".len()),
            ("halfwidth hangul prefix", "ﾡ$rev", "ﾡ".len()),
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
        }

        let bare_skill = router
            .detect("用$", "用$".len(), &ctx)
            .expect("bare inline skill trigger");
        assert_eq!(bare_skill.prefix, '$');
        assert_eq!(bare_skill.start_byte, "用".len());
        assert_eq!(bare_skill.query, "");
        assert!(
            !bare_skill
                .candidates
                .iter()
                .any(|c| c.label == "internal-only"),
            "non-user-invocable skill must be omitted from detect"
        );
        assert_eq!(router.detect("$internal", "$internal".len(), &ctx), None);

        let bare_file = router
            .detect("看@", "看@".len(), &ctx)
            .expect("bare inline file trigger");
        assert_eq!(bare_file.prefix, '@');
        assert_eq!(bare_file.start_byte, "看".len());
        assert_eq!(bare_file.query, "");
        assert!(
            bare_file
                .candidates
                .iter()
                .any(|c| c.label == "src/main.rs")
        );

        let colon_cfg = TuiTriggerConfig {
            skill: ':',
            ..TuiTriggerConfig::default()
        };
        let colon_router = TriggerRouter::from_config(&colon_cfg);
        for (name, input, expected_start) in [
            ("custom colon skill at start", ":review", 0),
            ("custom colon skill after cjk", "用:review", "用".len()),
        ] {
            let active = colon_router
                .detect(input, input.len(), &ctx)
                .unwrap_or_else(|| panic!("{name}: `{input}` should activate colon skill"));
            assert_eq!(active.prefix, ':', "{name}");
            assert_eq!(active.start_byte, expected_start, "{name}");
            assert_eq!(active.candidates[0].label, "review", "{name}");
        }
    }

    #[test]
    fn detect_resolves_cjk_file_triggers_and_mid_token_cursors() {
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
        };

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
    fn detect_suppresses_invalid_and_ambiguous_triggers() {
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
        };

        let suppressed = [
            ("url with slash", "https://example.com/help"),
            ("relative path with slash", "path/to/file"),
            ("email with at", "user@example.com"),
            ("ascii email", "foo@bar.com"),
            ("non-cjk accented email", "café@bar.com"),
            ("mid-word file trigger", "foo@main"),
            ("mid-word skill trigger", "price$review"),
            ("mid-line command trigger", "please /help"),
            ("cjk before slash command", "用/help"),
            ("ascii identifier before skill", "a$review"),
            ("repeated command prefix", "//"),
            ("repeated command prefix with query", "//help"),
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
            ("shell prefix before skill", "!$review"),
            ("shell prefix before env var", "!$EDITOR"),
            ("shell prefix before partial skill", "!$r"),
            ("double shell prefix before env var", "!!$HOME"),
            ("indented shell command before file", "  !cat @main"),
            ("double quote before skill", r#"echo "$review""#),
            ("open double quote before skill", r#"echo "$review"#),
            ("single quote before skill", "echo '$review'"),
            ("open single quote before skill", "echo '$review"),
            ("backtick before skill", "`$review`"),
            ("open backtick before skill", "`$review"),
            ("url query before skill", "https://example.com?$review"),
            ("fullwidth latin before skill", "ａ$review"),
            ("fullwidth digit before skill", "１$review"),
            ("fullwidth equals before skill", "＝$review"),
            ("fullwidth slash before skill", "／$review"),
            ("fullwidth dollar before skill", "＄$review"),
            ("fullwidth at before file", "＠main"),
            ("unicode closing paren before skill", "）$review"),
            ("unicode closing corner bracket before skill", "」$review"),
            ("zero-width space before skill", "\u{200B}$review"),
            ("word joiner before skill", "\u{2060}$review"),
        ];

        for (name, input) in suppressed {
            assert_eq!(
                router.detect(input, input.len(), &ctx),
                None,
                "{name}: `{input}` must not activate a trigger"
            );
            assert_eq!(
                router.active_token_range(input, input.len()),
                None,
                "{name}: `{input}` must not report an active token range"
            );
        }

        for (name, input, cursor) in [
            ("cursor between repeated skill triggers", "$$review", 1),
            ("cursor between repeated command triggers", "//help", 1),
            ("cursor between repeated file triggers", "@@main", 1),
        ] {
            assert_eq!(router.detect(input, cursor, &ctx), None, "{name}");
            assert_eq!(router.active_token_range(input, cursor), None, "{name}");
        }

        let colon_cfg = TuiTriggerConfig {
            skill: ':',
            ..TuiTriggerConfig::default()
        };
        let colon_router = TriggerRouter::from_config(&colon_cfg);
        assert_eq!(
            colon_router.detect("::review", "::review".len(), &ctx),
            None
        );
        assert_eq!(
            colon_router.active_token_range("::review", "::review".len()),
            None
        );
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
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());

        let untouched = router.expand_inline_skills("echo $HOME and $PATH", &skills);
        assert_eq!(untouched, "echo $HOME and $PATH");

        let expanded =
            router.expand_inline_skills("please $review this and $review $HOME", &skills);
        assert_eq!(expanded.matches(r#"<skill name="review">"#).count(), 1);
        assert!(expanded.contains("Inspect all modified files carefully."));
        assert!(expanded.ends_with("please $review this and $review $HOME"));
    }

    #[test]
    fn expand_inline_skills_handles_cjk_punctuation_skill_name_shapes_and_dedup() {
        let temp = TempDir::new().expect("tempdir");
        _ = sample_skills(temp.path());
        for (dir, name) in [
            ("code-review", "code-review"),
            ("my_skill", "my_skill"),
            ("ops-review", "ops:review"),
            ("ox-review", "ox.review"),
        ] {
            write_skill(
                temp.path(),
                dir,
                &formatdoc! {"
                    ---
                    name: {name}
                    description: Skill {name}
                    ---

                    Body for {name}.
                "},
            );
        }
        let skills = SkillRegistry::discover(&[temp.path().to_path_buf()]);
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());

        let cjk = router.expand_inline_skills("用$review检查一下", &skills);
        assert_eq!(cjk.matches(r#"<skill name="review">"#).count(), 1);
        assert!(cjk.ends_with("用$review检查一下"));

        let multi = router.expand_inline_skills("用$review，再用$help！再来$review。", &skills);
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

        for (input, expected_name) in [
            ("($review)", "review"),
            ("[$review]", "review"),
            ("（$review）", "review"),
            ("「$review」", "review"),
            ("Please run $review.", "review"),
            ("Please run $review. Next step", "review"),
            ("$review.", "review"),
            ("$review...", "review"),
            ("$review.检查", "review"),
            ("Please run $review: check this", "review"),
            ("$review.rs 用$review", "review"),
            ("run $code-review now", "code-review"),
            ("run $my_skill now", "my_skill"),
            ("run $ops:review now", "ops:review"),
            ("run $ox.review now", "ox.review"),
            ("run $ox.review.", "ox.review"),
        ] {
            let expanded = router.expand_inline_skills(input, &skills);
            let marker = format!(r#"<skill name="{expected_name}">"#);
            assert_eq!(
                expanded.matches(&marker).count(),
                1,
                "`{input}` should expand `{expected_name}` once"
            );
        }

        let colon_cfg = TuiTriggerConfig {
            skill: ':',
            ..TuiTriggerConfig::default()
        };
        let colon_router = TriggerRouter::from_config(&colon_cfg);
        for input in [":review", "用:review"] {
            let expanded = colon_router.expand_inline_skills(input, &skills);
            assert_eq!(
                expanded.matches(r#"<skill name="review">"#).count(),
                1,
                "`{input}` should expand with custom colon trigger"
            );
        }
    }

    #[test]
    fn expand_inline_skills_suppresses_ambiguous_and_non_invocable_tokens() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
        let colon_cfg = TuiTriggerConfig {
            skill: ':',
            ..TuiTriggerConfig::default()
        };
        let colon_router = TriggerRouter::from_config(&colon_cfg);

        assert_eq!(
            colon_router.expand_inline_skills("::review", &skills),
            "::review"
        );

        for input in [
            "$review.rs",
            "$review._helper",
            "$review/foo",
            "a$review",
            "$$review",
            "FOO=$review",
            "café$review",
            "!$review",
            "!echo $review",
            "  !echo $review",
            "!$EDITOR",
            "!!$HOME",
            r#"echo "$review""#,
            "echo '$review'",
            "`$review`",
            "https://example.com?$review",
            "ａ$review",
            "１$review",
            "＝$review",
            "／$review",
            "＄$review",
            "）$review",
            "」$review",
            "\u{200B}$review",
            "\u{2060}$review",
            "$internal-only",
        ] {
            assert_eq!(
                router.expand_inline_skills(input, &skills),
                input,
                "`{input}` must stay untouched"
            );
        }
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
        write_skill(
            root,
            "internal-only",
            indoc! {"
                ---
                name: internal-only
                description: Hidden from direct user invocation
                user-invocable: false
                ---

                Internal skill body.
            "},
        );
        SkillRegistry::discover(&[root.to_path_buf()])
    }

    fn write_skill(root: &std::path::Path, dir: &str, content: &str) {
        let skill_dir = root.join(dir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join(SKILL_FILENAME), content).expect("write SKILL.md");
    }
}
