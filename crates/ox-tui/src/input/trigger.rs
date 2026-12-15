//! Unified configurable trigger router for slash commands, skills, and workspace files.

use std::collections::HashSet;
use std::path::Path;

use ox_core::skills::SkillRegistry;
use walkdir::WalkDir;

use crate::input::command::CommandRegistry;
use crate::input::is_subsequence;
use crate::style::config::TuiTriggerConfig;

/// Maximum number of relative file paths collected during bounded workspace discovery.
const MAX_FILE_WALK_ENTRIES: usize = 500;
/// Directory names skipped during workspace file completion walks.
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Origin category of a trigger completion candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    /// Built-in or extension slash command.
    Command,
    /// User-invocable skill from [`SkillRegistry`].
    Skill,
    /// Workspace file path discovered under the active working directory.
    File,
}

/// Positional scope where a trigger provider is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerScope {
    /// Active only when the token starts at the beginning of the input (ignoring leading spaces).
    LineStart,
    /// Active anywhere a token starts at the beginning of input or after whitespace.
    Inline,
}

/// Single completion candidate returned by [`TriggerRouter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerCandidate {
    /// Display label and deduplication key (without the trigger prefix).
    pub label: String,
    /// Full replacement text inserted into the composer (including the trigger prefix).
    pub insert_text: String,
    /// Short one-line description shown beside the candidate.
    pub description: String,
    /// Short source badge shown in the completion popup (for example `[cmd]`, `[skill]`, `[file]`).
    pub source_tag: &'static str,
}

/// Read-only context supplied to [`TriggerRouter::detect`].
#[derive(Debug, Clone, Copy)]
pub struct TriggerContext<'a> {
    /// Active slash command registry.
    pub commands: &'a CommandRegistry,
    /// Optional skill registry for inline and line-start skill completion.
    pub skills: Option<&'a SkillRegistry>,
    /// Optional active working directory for workspace file completion.
    pub cwd: Option<&'a Path>,
    /// Optional pre-collected workspace file list cached for the active file trigger.
    pub cached_files: Option<&'a [String]>,
}

/// Active completion popup state produced by [`TriggerRouter::detect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTrigger {
    /// Trigger prefix character that activated completion.
    pub prefix: char,
    /// Inclusive byte offset where the trigger token begins in the input buffer.
    pub start_byte: usize,
    /// Exclusive byte offset where the trigger token ends (cursor position).
    pub end_byte: usize,
    /// Filter query typed after `prefix`.
    pub query: String,
    /// Merged and deduplicated completion candidates.
    pub candidates: Vec<TriggerCandidate>,
    /// Index of the currently highlighted candidate.
    pub selected: usize,
}

impl ActiveTrigger {
    /// Moves the selection to the next candidate, wrapping around at the end.
    pub const fn select_next(&mut self) {
        if self.candidates.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.candidates.len();
    }

    /// Moves the selection to the previous candidate, wrapping around at the start.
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

    /// Returns the currently highlighted candidate, if any.
    #[must_use]
    pub fn selected_candidate(&self) -> Option<&TriggerCandidate> {
        self.candidates.get(self.selected)
    }
}

/// Routes composer trigger tokens to the built-in command, skill, and file providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerRouter {
    config: TuiTriggerConfig,
}

impl TriggerRouter {
    /// Builds a router with the built-in command, skill, and file triggers from `cfg`.
    #[must_use]
    pub const fn from_config(cfg: &TuiTriggerConfig) -> Self {
        Self { config: *cfg }
    }

    /// Detects an active trigger token ending at `cursor` in `text`.
    ///
    /// Scans backward from `cursor` to the start of the input or the previous whitespace character,
    /// collects every built-in trigger matching the token's leading character and scope, and merges
    /// their candidates while deduplicating exact `label` collisions in priority order (command,
    /// skill, file).
    #[must_use]
    pub fn detect(
        &self,
        text: &str,
        cursor: usize,
        ctx: &TriggerContext<'_>,
    ) -> Option<ActiveTrigger> {
        let (token_start, end_byte) = current_token_range(text, cursor);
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

/// Collects up to [`MAX_FILE_WALK_ENTRIES`] relative workspace file paths under `root`.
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

/// Returns the byte range `(start, end)` of the whitespace-delimited token ending at `cursor`.
pub(crate) fn current_token_range(text: &str, cursor: usize) -> (usize, usize) {
    let end = text.floor_char_boundary(cursor);
    let start = text[..end]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    (start, end)
}

/// Expands all unique `<trigger><name>` skill tokens in `text` via `skills`.
///
/// Unknown tokens (for example `$HOME` or `$PATH`) are left untouched. When one or more
/// `user_invocable` skills match, their `<skill name="...">` blocks are prepended to `text` in
/// order of first appearance.
#[must_use]
pub fn expand_inline_skills(text: &str, trigger: char, skills: &SkillRegistry) -> String {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut blocks = Vec::new();

    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix(trigger) else {
            continue;
        };
        let name =
            rest.trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_');
        if name.is_empty() || !seen.insert(name) {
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

        // At line start, `/rev` matches the skill `[skill]`, while `/` merges `[cmd]` + `[skill]`
        // and deduplicates `help` in favor of `[cmd]` (priority 0 < priority 1).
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

        // Mid-prompt `please /rev` shows only `[skill]` and never `[cmd]`.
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
