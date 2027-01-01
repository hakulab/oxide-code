//! Unified configurable trigger router for slash commands, skills, and workspace files.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;

use ox_core::config::{CONCURRENCY_PRESETS, CONCURRENCY_UNLIMITED};
use ox_core::message::ContentBlock;
use ox_core::skills::SkillRegistry;
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_width::UnicodeWidthChar as _;
use walkdir::WalkDir;

use crate::input::command::CommandRegistry;
use crate::input::is_subsequence;
use crate::style::config::TuiTriggerConfig;

const MAX_FILE_WALK_ENTRIES: usize = 5_000;
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShellPrefix<'a> {
    pub(crate) body_offset: usize,
    pub(crate) body: &'a str,
    pub(crate) doubled: bool,
    pub(crate) inject: bool,
}

#[must_use]
pub(crate) fn parse_shell_prefix(
    input: &str,
    triggers: TuiTriggerConfig,
) -> Option<ShellPrefix<'_>> {
    let trimmed_start = input.trim_start();
    let after_first = trimmed_start.strip_prefix(triggers.shell)?;
    let leading_ws = input.len() - trimmed_start.len();
    let trigger_len = triggers.shell.len_utf8();
    let (doubled, body_offset) = if after_first.starts_with(triggers.shell) {
        (true, leading_ws + trigger_len * 2)
    } else {
        (false, leading_ws + trigger_len)
    };
    let inject = if doubled {
        !triggers.shell_inject_default
    } else {
        triggers.shell_inject_default
    };
    Some(ShellPrefix {
        body_offset,
        body: &input[body_offset..],
        doubled,
        inject,
    })
}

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
    /// Active at the start of input or after whitespace, wide characters, or boundary punctuation.
    Inline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveToken {
    prefix: char,
    start_byte: usize,
    end_byte: usize,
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
    pub scroll_offset: Cell<usize>,
}

impl ActiveTrigger {
    /// Wraps around.
    pub fn select_next(&mut self) {
        if self.candidates.is_empty() {
            self.selected = 0;
            self.scroll_offset.set(0);
            return;
        }
        self.selected = (self.selected + 1) % self.candidates.len();
    }

    /// Wraps around.
    pub fn select_prev(&mut self) {
        if self.candidates.is_empty() {
            self.selected = 0;
            self.scroll_offset.set(0);
            return;
        }
        self.selected = if self.selected == 0 {
            self.candidates.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Updates `scroll_offset` to keep `selected` visible within `max_visible` rows with
    /// `scrolloff` context rows and clear wrap-around boundaries, returning the visible range.
    #[must_use]
    pub(crate) fn resolve_visible_range(
        &self,
        max_visible: usize,
        scrolloff: usize,
    ) -> Range<usize> {
        let len = self.candidates.len();
        let window = len.min(max_visible);
        if window == 0 {
            self.scroll_offset.set(0);
            return 0..0;
        }
        let max_offset = len - window;
        let selected = self.selected.min(len - 1);
        let mut offset = self.scroll_offset.get().min(max_offset);
        if selected == 0 {
            offset = 0;
        } else if selected + 1 >= len {
            offset = max_offset;
        } else {
            let eff_off = scrolloff.min((window - 1) / 2);
            if selected < offset + eff_off {
                offset = selected.saturating_sub(eff_off);
            } else if selected + eff_off >= offset + window {
                offset = (selected + eff_off + 1)
                    .saturating_sub(window)
                    .min(max_offset);
            }
        }
        self.scroll_offset.set(offset);
        offset..(offset + window)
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
        let Some(token) = self.active_token(text, cursor) else {
            *cached_files = None;
            return self.detect_concurrency_arg(text, cursor);
        };
        let prefix = token.prefix;
        let query = &text[token.start_byte + prefix.len_utf8()..token.end_byte];
        let at_line_start = text[..token.start_byte].trim().is_empty();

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
            start_byte: token.start_byte,
            end_byte: token.end_byte,
            query: query.to_owned(),
            candidates,
            selected: 0,
            scroll_offset: Cell::new(0),
        })
    }

    /// Prepends `<skill>` blocks for unique `user_invocable` `<skill><name>` tokens across text
    /// blocks in order of first appearance, returning the loaded skill names and a snapshot of the
    /// raw blocks before expansion when at least one skill expanded. Prepends into `content[0]`
    /// when it is a text block, otherwise inserts a leading text block. Leaves unknown tokens and
    /// shell-prefixed inputs untouched.
    pub(crate) fn expand_inline_skills_in_blocks(
        &self,
        content: &mut Vec<ContentBlock>,
        skills: &SkillRegistry,
    ) -> (Vec<String>, Option<Vec<ContentBlock>>) {
        if let Some(ContentBlock::Text { text }) = content.first()
            && text.trim_start().starts_with(self.config.shell)
        {
            return (Vec::new(), None);
        }

        let (blocks, loaded_skills) = collect_inline_skill_blocks(
            content.iter().filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            }),
            self.config.skill,
            skills,
        );
        if blocks.is_empty() {
            return (Vec::new(), None);
        }

        let raw_content = content.clone();
        let joined = blocks.join("\n\n");
        if let Some(ContentBlock::Text { text }) = content.first_mut() {
            *text = format!("{joined}\n\n{text}");
        } else {
            content.insert(0, ContentBlock::Text { text: joined });
        }
        (loaded_skills, Some(raw_content))
    }

    #[cfg(test)]
    fn detect(&self, text: &str, cursor: usize, ctx: &TriggerContext<'_>) -> Option<ActiveTrigger> {
        self.detect_with_file_cache(text, cursor, ctx, &mut None)
    }

    fn active_token(&self, text: &str, cursor: usize) -> Option<ActiveToken> {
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
                return Some(ActiveToken {
                    prefix: ch,
                    start_byte: abs_idx,
                    end_byte: end,
                });
            }
        }

        None
    }

    fn detect_concurrency_arg(&self, text: &str, cursor: usize) -> Option<ActiveTrigger> {
        let end = text.floor_char_boundary(cursor);
        let before_cursor = &text[..end];
        if before_cursor.ends_with(char::is_whitespace) {
            return None;
        }
        let after_prefix = before_cursor
            .trim_start()
            .strip_prefix(self.config.command)?;
        let after_cmd = after_prefix.strip_prefix("concurrency")?;
        if !after_cmd.starts_with(char::is_whitespace) {
            return None;
        }
        let arg = after_cmd.trim_start();
        if arg.chars().any(char::is_whitespace) {
            return None;
        }
        let candidates = concurrency_arg_candidates(arg);
        if candidates.is_empty() {
            return None;
        }
        Some(ActiveTrigger {
            prefix: self.config.command,
            start_byte: end - arg.len(),
            end_byte: end,
            query: arg.to_owned(),
            candidates,
            selected: 0,
            scroll_offset: Cell::new(0),
        })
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

fn concurrency_arg_candidates(query: &str) -> Vec<TriggerCandidate> {
    let needle = query.to_ascii_lowercase();
    let mut candidates = Vec::new();
    if CONCURRENCY_UNLIMITED.starts_with(&needle) {
        candidates.push(TriggerCandidate {
            label: CONCURRENCY_UNLIMITED.to_owned(),
            insert_text: CONCURRENCY_UNLIMITED.to_owned(),
            description: "Run all parallel-safe tool calls concurrently".to_owned(),
            source_tag: "[arg]",
        });
    }
    for &limit in CONCURRENCY_PRESETS {
        let value = limit.to_string();
        if value.starts_with(&needle) {
            let description = if limit == 1 {
                "Run at most 1 parallel tool call at a time".to_owned()
            } else {
                format!("Run at most {limit} parallel tool calls")
            };
            candidates.push(TriggerCandidate {
                label: value.clone(),
                insert_text: value,
                description,
                source_tag: "[arg]",
            });
        }
    }
    candidates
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
    ranked.sort_by(|(a_rank, a), (b_rank, b)| {
        a_rank
            .cmp(b_rank)
            .then_with(|| cmp_label_case_insensitive(&a.label, &b.label))
    });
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
        b_starts
            .cmp(&a_starts)
            .then_with(|| cmp_label_case_insensitive(&a.label, &b.label))
    });
}

fn cmp_label_case_insensitive(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

/// Collects `<skill>` blocks and loaded skill names for unique `user_invocable` `<trigger><name>`
/// tokens across `texts` in order of first appearance, ignoring unknown tokens.
#[must_use]
fn collect_inline_skill_blocks<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    trigger: char,
    skills: &SkillRegistry,
) -> (Vec<String>, Vec<String>) {
    let mut seen: HashSet<&'a str> = HashSet::new();
    let mut blocks = Vec::new();
    let mut loaded_skills = Vec::new();

    for text in texts {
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
            let Ok(body) = skills.load_body(name) else {
                continue;
            };
            loaded_skills.push(name.to_owned());
            blocks.push(ox_core::skills::format_skill_block(name, body.trim()));
        }
    }

    (blocks, loaded_skills)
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use indoc::{formatdoc, indoc};
    use ox_core::skills::SkillRegistry;
    use tempfile::TempDir;

    use super::{
        ActiveTrigger, TriggerCandidate, TriggerContext, TriggerRouter, collect_inline_skill_blocks,
    };
    use crate::input::command::CommandRegistry;
    use crate::style::config::TuiTriggerConfig;
    use crate::test_support::{mock_plugin, plugin_cmd, write_test_skill};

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
            assert_eq!(router.active_token(repeated, repeated.len()), None);
        }
    }

    #[test]
    fn collect_inline_skill_blocks_deduplicates_across_segments_and_filters_non_invocable() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());

        let (unknown, unknown_names) =
            collect_inline_skill_blocks(["echo $HOME and $PATH"], '$', &skills);
        assert_eq!(unknown, Vec::<String>::new());
        assert_eq!(unknown_names, Vec::<String>::new());

        let (blocks, loaded_skills) = collect_inline_skill_blocks(
            [
                "please $review, and $internal-only!",
                "also 用$review检查 then $help: and $UNKNOWN",
            ],
            '$',
            &skills,
        );
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].starts_with(r#"<skill name="review">"#));
        assert!(blocks[0].contains("Inspect all modified files carefully."));
        assert!(blocks[1].starts_with(r#"<skill name="help">"#));
        assert!(blocks[1].contains("Skill help body."));
        assert_eq!(loaded_skills, vec!["review", "help"]);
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

    #[tokio::test]
    async fn slash_completions_interleave_mixed_case_labels() {
        let mut ws = TestWorkspace::new();
        let plugin = mock_plugin(
            "mcp",
            vec![
                plugin_cmd("Bifrost:search", "Search Bifrost"),
                plugin_cmd("Exa:web", "Web search"),
            ],
        )
        .await;
        _ = ws.commands.register_plugin_commands(&[plugin]);
        let trigger = ws.router.detect("/", 1, &ws.ctx()).expect("slash trigger");
        let expected = ["Bifrost:search", "compact", "Exa:web"];
        let labels: Vec<_> = trigger
            .candidates
            .iter()
            .map(|c| c.label.as_str())
            .filter(|label| expected.contains(label))
            .collect();
        assert_eq!(labels, expected);
    }

    #[test]
    fn file_completions_break_case_insensitive_ties_by_original_label() {
        let files = ["zeta", "beta", "alpha", "Beta"].map(String::from);
        let candidates = super::file_candidates('@', "", Some(&files));
        let labels: Vec<_> = candidates.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["alpha", "Beta", "beta", "zeta"]);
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
        let ws = TestWorkspace::new();
        let ctx = ws.ctx();

        let leading_ws = ws
            .router
            .detect("  /help", "  /help".len(), &ctx)
            .expect("leading whitespace command");
        assert_eq!(leading_ws.prefix, '/');
        assert_eq!(leading_ws.start_byte, 2);
        assert_eq!(leading_ws.candidates[0].label, "help");

        let skill_cases = [
            ("cjk prefix", "用$rev", "用".len()),
            ("hiragana prefix", "あ$rev", "あ".len()),
            ("katakana prefix", "ア$rev", "ア".len()),
            ("hangul prefix", "한$rev", "한".len()),
            ("fullwidth comma", "，$rev", "，".len()),
            ("unicode quote", "「$rev", "「".len()),
            ("guillemet", "«$rev", "«".len()),
            ("em dash", "—$rev", "—".len()),
            ("opening paren", "($rev", 1),
            (
                "file then comma then skill",
                "@src/main.rs,$rev",
                "@src/main.rs,".len(),
            ),
        ];

        for (name, input, expected_start) in skill_cases {
            let active = ws
                .router
                .detect(input, input.len(), &ctx)
                .unwrap_or_else(|| panic!("{name}: `{input}` should activate skill trigger"));
            assert_eq!(active.prefix, '$', "{name}");
            assert_eq!(active.start_byte, expected_start, "{name}");
            assert_eq!(active.end_byte, input.len(), "{name}");
            assert_eq!(active.query, "rev", "{name}");
            assert_eq!(active.candidates[0].label, "review", "{name}");
        }

        let bare_skill = ws
            .router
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
        assert_eq!(ws.router.detect("$internal", "$internal".len(), &ctx), None);

        let bare_file = ws
            .router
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
        let ws = TestWorkspace::new();
        std::fs::create_dir_all(ws.temp.path().join("文档")).expect("create cjk dir");
        std::fs::write(ws.temp.path().join("文档/说明.md"), "# 说明").expect("write cjk doc");
        let ctx = ws.ctx();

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
            let active = ws
                .router
                .detect(input, input.len(), &ctx)
                .unwrap_or_else(|| panic!("{name}: `{input}` should activate file trigger"));
            assert_eq!(active.prefix, '@', "{name}");
            assert_eq!(active.start_byte, expected_start, "{name}");
            assert_eq!(active.end_byte, input.len(), "{name}");
            assert_eq!(active.candidates[0].label, expected_label, "{name}");
        }

        let mixed = "用$review看@main";
        let mid_cursor = "用$review".len();
        let mid_active = ws
            .router
            .detect(mixed, mid_cursor, &ctx)
            .expect("mid-string cursor after skill");
        assert_eq!(mid_active.prefix, '$');
        assert_eq!(mid_active.start_byte, "用".len());
        assert_eq!(mid_active.end_byte, mid_cursor);
        assert_eq!(mid_active.candidates[0].label, "review");

        assert_eq!(ws.router.active_token("用$rev", 1), None);
        assert_eq!(ws.router.detect("用$rev", 1, &ctx), None);
        let cjk_path = "看@文档/说明.md";
        let mid_cjk_cursor = "看@文".len() + 1;
        let floored = ws
            .router
            .detect(cjk_path, mid_cjk_cursor, &ctx)
            .expect("floored mid-char cursor");
        assert_eq!(floored.end_byte, "看@文".len());
        assert_eq!(floored.query, "文");
    }

    #[test]
    fn detect_suppresses_invalid_and_ambiguous_triggers() {
        let ws = TestWorkspace::new();
        let ctx = ws.ctx();

        let suppressed = [
            ("url with slash", "https://example.com/help"),
            ("relative path with slash", "path/to/file"),
            ("ascii email", "foo@bar.com"),
            ("non-cjk accented email", "café@example.com"),
            ("mid-word file trigger", "foo@main"),
            ("mid-word skill trigger", "price$review"),
            ("mid-line command trigger", "please /help"),
            ("cjk before slash command", "用/help"),
            ("repeated command prefix", "//help"),
            ("repeated skill prefix", "$$review"),
            ("cjk repeated skill prefix", "用$$review"),
            ("repeated file prefix", "@@main"),
            ("assignment before skill", "FOO=$review"),
            ("slash before file", "path/@main"),
            ("closing paren before skill", ")$review"),
            ("shell prefix before skill", "!$review"),
            ("indented shell command before file", "  !cat @main"),
            ("double quote before skill", r#"echo "$review""#),
            ("single quote before skill", "echo '$review'"),
            ("backtick before skill", "`$review`"),
            ("url query before skill", "https://example.com?$review"),
            ("fullwidth at before file", "＠main"),
            ("zero-width space before skill", "\u{200B}$review"),
            ("word joiner before skill", "\u{2060}$review"),
        ];

        for (name, input) in suppressed {
            assert_eq!(
                ws.router.detect(input, input.len(), &ctx),
                None,
                "{name}: `{input}` must not activate a trigger"
            );
            assert_eq!(
                ws.router.active_token(input, input.len()),
                None,
                "{name}: `{input}` must not report an active token"
            );
        }

        for (name, input, cursor) in [
            ("cursor between repeated skill triggers", "$$review", 1),
            ("cursor between repeated command triggers", "//help", 1),
            ("cursor between repeated file triggers", "@@main", 1),
        ] {
            assert_eq!(ws.router.detect(input, cursor, &ctx), None, "{name}");
            assert_eq!(ws.router.active_token(input, cursor), None, "{name}");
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
            colon_router.active_token("::review", "::review".len()),
            None
        );
    }

    #[test]
    fn expand_inline_skills_expands_unique_known_tokens_and_preserves_unknowns() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());

        let (untouched, untouched_skills) =
            expand_text_blocks(&router, "echo $HOME and $PATH", &skills);
        assert_eq!(untouched, "echo $HOME and $PATH");
        assert_eq!(untouched_skills, Vec::<String>::new());

        let (expanded, loaded_skills) =
            expand_text_blocks(&router, "please $review this and $review $HOME", &skills);
        assert_eq!(expanded.matches(r#"<skill name="review">"#).count(), 1);
        assert!(expanded.contains("Inspect all modified files carefully."));
        assert!(expanded.ends_with("please $review this and $review $HOME"));
        assert_eq!(loaded_skills, vec!["review"]);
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
            write_test_skill(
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

        let (cjk, cjk_skills) = expand_text_blocks(&router, "用$review检查一下", &skills);
        assert_eq!(cjk.matches(r#"<skill name="review">"#).count(), 1);
        assert!(cjk.ends_with("用$review检查一下"));
        assert_eq!(cjk_skills, vec!["review"]);

        let (multi, multi_skills) =
            expand_text_blocks(&router, "用$review，再用$help！再来$review。", &skills);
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
        assert_eq!(multi_skills, vec!["review", "help"]);

        for (input, expected_name) in [
            ("($review)", "review"),
            ("（$review）", "review"),
            ("«$review»", "review"),
            ("—$review—", "review"),
            ("用$review（只看安全）", "review"),
            ("用$review「严格模式」", "review"),
            ("用$review【重点】", "review"),
            ("Please run $review.", "review"),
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
            let (expanded, loaded_skills) = expand_text_blocks(&router, input, &skills);
            let marker = format!(r#"<skill name="{expected_name}">"#);
            assert_eq!(
                expanded.matches(&marker).count(),
                1,
                "`{input}` should expand `{expected_name}` once"
            );
            assert_eq!(loaded_skills, vec![expected_name]);
        }

        let colon_cfg = TuiTriggerConfig {
            skill: ':',
            ..TuiTriggerConfig::default()
        };
        let colon_router = TriggerRouter::from_config(&colon_cfg);
        for input in [":review", "用:review"] {
            let (expanded, loaded_skills) = expand_text_blocks(&colon_router, input, &skills);
            assert_eq!(
                expanded.matches(r#"<skill name="review">"#).count(),
                1,
                "`{input}` should expand with custom colon trigger"
            );
            assert_eq!(loaded_skills, vec!["review"]);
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
            expand_text_blocks(&colon_router, "::review", &skills),
            ("::review".to_owned(), Vec::new())
        );

        for input in [
            "$review(bar)",
            "$review.(bar)",
            "$review:(bar)",
            "$review./foo",
            "$review:/foo",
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
            r#"echo "$review""#,
            "echo '$review'",
            "`$review`",
            "https://example.com?$review",
            "\u{200B}$review",
            "\u{2060}$review",
            "$internal-only",
        ] {
            assert_eq!(
                expand_text_blocks(&router, input, &skills),
                (input.to_owned(), Vec::new()),
                "`{input}` must stay untouched"
            );
        }
    }

    fn expand_text_blocks(
        router: &TriggerRouter,
        text: &str,
        skills: &SkillRegistry,
    ) -> (String, Vec<String>) {
        let mut content = vec![super::ContentBlock::Text {
            text: text.to_owned(),
        }];
        let (loaded, raw) = router.expand_inline_skills_in_blocks(&mut content, skills);
        assert_eq!(raw.is_some(), !loaded.is_empty());
        let [super::ContentBlock::Text { text }] = content.as_slice() else {
            panic!("expected single text block, got {content:?}");
        };
        (text.clone(), loaded)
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
    fn active_trigger_stateful_scroll_and_wrap_around() {
        let candidates: Vec<TriggerCandidate> = (0..12)
            .map(|idx| TriggerCandidate {
                label: format!("cmd-{idx}"),
                insert_text: format!("/cmd-{idx}"),
                description: format!("Desc {idx}"),
                source_tag: "[cmd]",
            })
            .collect();
        let mut trigger = ActiveTrigger {
            prefix: '/',
            start_byte: 0,
            end_byte: 1,
            query: String::new(),
            candidates,
            selected: 0,
            scroll_offset: Cell::new(0),
        };

        assert_eq!(trigger.resolve_visible_range(8, 1), 0..8);

        for _ in 0..6 {
            trigger.select_next();
            _ = trigger.resolve_visible_range(8, 1);
        }
        assert_eq!(trigger.selected, 6);
        assert_eq!(trigger.scroll_offset.get(), 0);
        assert_eq!(trigger.resolve_visible_range(8, 1), 0..8);

        trigger.select_next();
        assert_eq!(trigger.resolve_visible_range(8, 1), 1..9);
        assert_eq!(trigger.selected, 7);
        assert_eq!(trigger.scroll_offset.get(), 1);

        for _ in 0..4 {
            trigger.select_next();
            _ = trigger.resolve_visible_range(8, 1);
        }
        assert_eq!(trigger.selected, 11);
        assert_eq!(trigger.scroll_offset.get(), 4);
        assert_eq!(trigger.resolve_visible_range(8, 1), 4..12);

        trigger.select_next();
        assert_eq!(trigger.resolve_visible_range(8, 1), 0..8);
        assert_eq!(trigger.selected, 0);
        assert_eq!(trigger.scroll_offset.get(), 0);

        trigger.select_prev();
        assert_eq!(trigger.resolve_visible_range(8, 1), 4..12);
        assert_eq!(trigger.selected, 11);
        assert_eq!(trigger.scroll_offset.get(), 4);

        for _ in 0..7 {
            trigger.select_prev();
            _ = trigger.resolve_visible_range(8, 1);
        }
        assert_eq!(trigger.selected, 4);
        assert_eq!(trigger.scroll_offset.get(), 3);
        assert_eq!(trigger.resolve_visible_range(8, 1), 3..11);

        // Out-of-range selected and scroll_offset clamp safely without overflow.
        trigger.selected = usize::MAX;
        trigger.scroll_offset.set(usize::MAX);
        assert_eq!(trigger.resolve_visible_range(8, 1), 4..12);
        assert_eq!(trigger.scroll_offset.get(), 4);
    }

    struct TestWorkspace {
        temp: TempDir,
        commands: CommandRegistry,
        skills: SkillRegistry,
        router: TriggerRouter,
    }

    impl TestWorkspace {
        fn new() -> Self {
            let temp = TempDir::new().expect("tempdir");
            std::fs::create_dir_all(temp.path().join("src")).expect("create src");
            std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");
            let skills = sample_skills(temp.path());
            let commands = CommandRegistry::with_builtins();
            let router = TriggerRouter::from_config(&TuiTriggerConfig::default());
            Self {
                temp,
                commands,
                skills,
                router,
            }
        }

        fn ctx(&self) -> TriggerContext<'_> {
            TriggerContext {
                commands: &self.commands,
                skills: Some(&self.skills),
                cwd: Some(self.temp.path()),
            }
        }
    }

    #[test]
    fn parse_shell_prefix_handles_single_doubled_whitespace_polarity_and_unicode_trigger() {
        let cfg = TuiTriggerConfig::default();
        assert_eq!(super::parse_shell_prefix("hello", cfg), None);
        assert_eq!(super::parse_shell_prefix("   ", cfg), None);

        assert_eq!(
            super::parse_shell_prefix("!", cfg),
            Some(super::ShellPrefix {
                body_offset: 1,
                body: "",
                doubled: false,
                inject: true,
            })
        );
        assert_eq!(
            super::parse_shell_prefix("!!", cfg),
            Some(super::ShellPrefix {
                body_offset: 2,
                body: "",
                doubled: true,
                inject: false,
            })
        );
        assert_eq!(
            super::parse_shell_prefix("  ! git status", cfg),
            Some(super::ShellPrefix {
                body_offset: 3,
                body: " git status",
                doubled: false,
                inject: true,
            })
        );
        assert_eq!(
            super::parse_shell_prefix("  !!ls -la", cfg),
            Some(super::ShellPrefix {
                body_offset: 4,
                body: "ls -la",
                doubled: true,
                inject: false,
            })
        );

        let inverted = TuiTriggerConfig {
            shell: '！',
            shell_inject_default: false,
            ..cfg
        };
        let char_len = '！'.len_utf8();
        assert_eq!(
            super::parse_shell_prefix("！pwd", inverted),
            Some(super::ShellPrefix {
                body_offset: char_len,
                body: "pwd",
                doubled: false,
                inject: false,
            })
        );
        assert_eq!(
            super::parse_shell_prefix("！！pwd", inverted),
            Some(super::ShellPrefix {
                body_offset: char_len * 2,
                body: "pwd",
                doubled: true,
                inject: true,
            })
        );
    }

    #[test]
    fn concurrency_arg_trigger_matches_presets_without_hijacking_empty_arg() {
        let commands = CommandRegistry::with_builtins();
        let ctx = TriggerContext {
            commands: &commands,
            skills: None,
            cwd: None,
        };
        let router = TriggerRouter::from_config(&TuiTriggerConfig::default());

        assert!(
            router
                .detect("/concurrency ", "/concurrency ".len(), &ctx)
                .is_none()
        );
        assert!(
            router
                .detect("/concurrency 4 ", "/concurrency 4 ".len(), &ctx)
                .is_none()
        );
        assert!(
            router
                .detect("/concurrency 4 extra", "/concurrency 4 extra".len(), &ctx)
                .is_none()
        );
        assert!(
            router
                .detect("/concurrency xyz", "/concurrency xyz".len(), &ctx)
                .is_none()
        );

        let u = router
            .detect("/concurrency u", "/concurrency u".len(), &ctx)
            .expect("unlimited candidate");
        assert_eq!(u.start_byte, "/concurrency ".len());
        assert_eq!(u.end_byte, "/concurrency u".len());
        assert_eq!(u.query, "u");
        assert_eq!(u.candidates.len(), 1);
        assert_eq!(u.candidates[0].label, "unlimited");
        assert_eq!(u.candidates[0].insert_text, "unlimited");
        assert_eq!(u.candidates[0].source_tag, "[arg]");

        let one = router
            .detect("/concurrency 1", "/concurrency 1".len(), &ctx)
            .expect("1 and 16 candidates");
        let labels: Vec<&str> = one.candidates.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["1", "16"]);

        let custom = TriggerRouter::from_config(&TuiTriggerConfig {
            command: ':',
            ..TuiTriggerConfig::default()
        });
        let four = custom
            .detect(":concurrency 4", ":concurrency 4".len(), &ctx)
            .expect("custom command prefix candidate");
        assert_eq!(four.candidates.len(), 1);
        assert_eq!(four.candidates[0].label, "4");
    }

    fn sample_skills(root: &std::path::Path) -> SkillRegistry {
        write_test_skill(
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
        write_test_skill(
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
        write_test_skill(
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
}
