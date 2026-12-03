//! Unified configurable trigger router for slash commands, skills, and workspace files.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use ox_core::skills::SkillRegistry;

use crate::input::command::CommandRegistry;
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

/// Single completion candidate returned by a [`TriggerProvider`].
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

/// Read-only context supplied to [`TriggerProvider::candidates`].
#[derive(Debug, Clone, Copy)]
pub struct TriggerContext<'a> {
    /// Active slash command registry.
    pub commands: &'a CommandRegistry,
    /// Optional skill registry for inline and line-start skill completion.
    pub skills: Option<&'a SkillRegistry>,
    /// Optional active working directory for workspace file completion.
    pub cwd: Option<&'a Path>,
}

/// Pluggable completion provider registered with [`TriggerRouter`].
pub trait TriggerProvider: Send + Sync {
    /// Source category of candidates produced by this provider.
    fn source(&self) -> TriggerSource;
    /// Positional scope where this provider activates.
    fn scope(&self) -> TriggerScope;
    /// Trigger prefix character (for example `'/'`, `'$'`, or `'@'`).
    fn prefix(&self) -> char;
    /// Deduplication priority (lower value wins on exact `label` collision).
    fn priority(&self) -> u8;
    /// Returns matching candidates for `query` (the text after `prefix`).
    fn candidates(&self, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate>;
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

/// Routes composer trigger tokens to all matching [`TriggerProvider`] implementations.
pub struct TriggerRouter {
    providers: Vec<Box<dyn TriggerProvider>>,
}

impl std::fmt::Debug for TriggerRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TriggerRouter")
            .field("provider_count", &self.providers.len())
            .finish()
    }
}

impl TriggerRouter {
    /// Builds a router with the built-in command, skill, and file providers from `cfg`.
    #[must_use]
    pub fn from_config(cfg: &TuiTriggerConfig) -> Self {
        let providers: Vec<Box<dyn TriggerProvider>> = vec![
            Box::new(CommandTriggerProvider {
                prefix: cfg.command,
            }),
            Box::new(SkillTriggerProvider { prefix: cfg.skill }),
            Box::new(FileTriggerProvider { prefix: cfg.file }),
        ];
        Self { providers }
    }

    /// Detects an active trigger token ending at `cursor` in `text`.
    ///
    /// Scans backward from `cursor` to the start of the input or the previous whitespace
    /// character, collects every provider matching the token's leading character and scope, and
    /// merges their candidates while deduplicating exact `label` collisions by provider priority.
    #[must_use]
    pub fn detect(
        &self,
        text: &str,
        cursor: usize,
        ctx: &TriggerContext<'_>,
    ) -> Option<ActiveTrigger> {
        let end_byte = clamp_char_boundary(text, cursor);
        let before = &text[..end_byte];
        let token_start = before
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        let token = &text[token_start..end_byte];
        let mut chars = token.chars();
        let prefix = chars.next()?;
        let query = chars.as_str();
        let at_line_start = text[..token_start].trim().is_empty();

        let mut matching: Vec<&dyn TriggerProvider> = self
            .providers
            .iter()
            .map(Box::as_ref)
            .filter(|provider| {
                provider.prefix() == prefix
                    && match provider.scope() {
                        TriggerScope::LineStart => at_line_start,
                        TriggerScope::Inline => true,
                    }
            })
            .collect();

        if matching.is_empty() {
            return None;
        }
        matching.sort_by_key(|provider| provider.priority());

        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for provider in matching {
            for candidate in provider.candidates(query, ctx) {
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
}

struct CommandTriggerProvider {
    prefix: char,
}

impl TriggerProvider for CommandTriggerProvider {
    fn source(&self) -> TriggerSource {
        TriggerSource::Command
    }

    fn scope(&self) -> TriggerScope {
        TriggerScope::LineStart
    }

    fn prefix(&self) -> char {
        self.prefix
    }

    fn priority(&self) -> u8 {
        0
    }

    fn candidates(&self, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate> {
        let needle = query.to_ascii_lowercase();
        let mut matches: Vec<TriggerCandidate> = ctx
            .commands
            .specs()
            .into_iter()
            .filter(|spec| spec.name.to_ascii_lowercase().contains(&needle))
            .map(|spec| TriggerCandidate {
                label: spec.name.clone(),
                insert_text: format!("{}{}", self.prefix, spec.name),
                description: spec.description.clone(),
                source_tag: "[cmd]",
            })
            .collect();
        sort_by_prefix_then_label(&mut matches, &needle);
        matches
    }
}

struct SkillTriggerProvider {
    prefix: char,
}

impl TriggerProvider for SkillTriggerProvider {
    fn source(&self) -> TriggerSource {
        TriggerSource::Skill
    }

    fn scope(&self) -> TriggerScope {
        TriggerScope::Inline
    }

    fn prefix(&self) -> char {
        self.prefix
    }

    fn priority(&self) -> u8 {
        1
    }

    fn candidates(&self, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate> {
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
                insert_text: format!("{}{}", self.prefix, skill.name),
                description: skill.description.clone(),
                source_tag: "[skill]",
            })
            .collect();
        sort_by_prefix_then_label(&mut matches, &needle);
        matches
    }
}

struct FileTriggerProvider {
    prefix: char,
}

impl TriggerProvider for FileTriggerProvider {
    fn source(&self) -> TriggerSource {
        TriggerSource::File
    }

    fn scope(&self) -> TriggerScope {
        TriggerScope::Inline
    }

    fn prefix(&self) -> char {
        self.prefix
    }

    fn priority(&self) -> u8 {
        2
    }

    fn candidates(&self, query: &str, ctx: &TriggerContext<'_>) -> Vec<TriggerCandidate> {
        let Some(root) = ctx.cwd else {
            return Vec::new();
        };
        let needle = query.to_ascii_lowercase();
        let mut files = Vec::new();
        walk_workspace_files(root, root, &mut files);

        let mut matches: Vec<TriggerCandidate> = files
            .into_iter()
            .filter(|rel| rel.to_ascii_lowercase().contains(&needle))
            .map(|rel| TriggerCandidate {
                insert_text: format!("{}{rel}", self.prefix),
                label: rel,
                description: String::new(),
                source_tag: "[file]",
            })
            .collect();
        sort_by_prefix_then_label(&mut matches, &needle);
        matches
    }
}

fn walk_workspace_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    if out.len() >= MAX_FILE_WALK_ENTRIES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::path);

    for entry in entries {
        if out.len() >= MAX_FILE_WALK_ENTRIES {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            if SKIPPED_DIRS.contains(&name) {
                continue;
            }
            walk_workspace_files(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn sort_by_prefix_then_label(candidates: &mut [TriggerCandidate], needle: &str) {
    candidates.sort_by(|a, b| {
        let a_starts = a.label.to_ascii_lowercase().starts_with(needle);
        let b_starts = b.label.to_ascii_lowercase().starts_with(needle);
        b_starts.cmp(&a_starts).then_with(|| a.label.cmp(&b.label))
    });
}

fn clamp_char_boundary(text: &str, cursor: usize) -> usize {
    let mut idx = cursor.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Expands all unique `<trigger><name>` skill tokens in `text` via `skills`.
///
/// Unknown tokens (for example `$HOME` or `$PATH`) are left untouched. When one or more
/// `user_invocable` skills match, their `<skill name="...">` blocks are prepended to `text` in
/// order of first appearance.
#[must_use]
pub fn expand_inline_skills(text: &str, trigger: char, skills: &SkillRegistry) -> String {
    let mut seen = HashSet::new();
    let mut blocks = Vec::new();

    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix(trigger) else {
            continue;
        };
        let name =
            rest.trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_');
        if name.is_empty() || !seen.insert(name.to_owned()) {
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
        let body = body.trim();
        blocks.push(
            indoc::formatdoc! {"
                <skill name=\"{name}\">
                {body}
                </skill>
            "}
            .trim_end()
            .to_owned(),
        );
    }

    if blocks.is_empty() {
        return text.to_owned();
    }

    format!("{}\n\n{text}", blocks.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use ox_core::skills::{SKILL_FILENAME, SkillRegistry};

    use crate::input::command::CommandRegistry;
    use crate::style::config::TuiTriggerConfig;

    use super::{TriggerContext, TriggerRouter, expand_inline_skills};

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
        };

        let active = router
            .detect("check @main", "check @main".len(), &ctx)
            .expect("file trigger");
        assert_eq!(active.candidates.len(), 1);
        assert_eq!(active.candidates[0].label, "src/main.rs");
        assert_eq!(active.candidates[0].insert_text, "@src/main.rs");
        assert_eq!(active.candidates[0].source_tag, "[file]");
    }

    #[cfg(unix)]
    #[test]
    fn walk_workspace_files_terminates_on_symlink_cycle() {
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::os::unix::fs::symlink(temp.path(), temp.path().join("src/loop")).unwrap();

        let mut files = Vec::new();
        super::walk_workspace_files(temp.path(), temp.path(), &mut files);

        assert!(files.iter().any(|path| path == "src/main.rs"));
    }

    #[test]
    fn expand_inline_skills_expands_unique_known_tokens_and_preserves_unknowns() {
        let temp = TempDir::new().expect("tempdir");
        let skills = sample_skills(temp.path());

        let untouched = expand_inline_skills("echo $HOME and $PATH", '$', &skills);
        assert_eq!(untouched, "echo $HOME and $PATH");

        let expanded = expand_inline_skills("please $review this and $review $HOME", '$', &skills);
        assert_eq!(expanded.matches("<skill name=\"review\">").count(), 1);
        assert!(expanded.contains("Inspect all modified files carefully."));
        assert!(expanded.ends_with("please $review this and $review $HOME"));
    }
}
