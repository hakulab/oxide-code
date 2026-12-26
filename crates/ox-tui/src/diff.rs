//! Asynchronous Git diff inspection and unified diff parsing for the `/diff` side pane.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use tokio::process::Command;

const MAX_DIFF_BYTES: usize = 512 * 1024;
const MAX_UNTRACKED_FILES: usize = 20;
const MAX_UNTRACKED_FILE_BYTES: u64 = 64 * 1024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const BASE_BRANCH_CANDIDATES: &[&str] = &["main", "origin/main", "master", "origin/master"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiffScope {
    /// Staged, unstaged, and untracked working-tree changes.
    #[default]
    WorkingTree,
    /// Committed changes relative to the merge-base with `main` / `master`.
    BranchVsMain,
}

impl DiffScope {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::WorkingTree => Self::BranchVsMain,
            Self::BranchVsMain => Self::WorkingTree,
        }
    }

    #[must_use]
    pub fn short_label(self, base_branch: Option<&str>) -> String {
        match self {
            Self::WorkingTree => "Working".to_owned(),
            Self::BranchVsMain => format!("vs {}", base_branch.unwrap_or("main")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffFileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

impl DiffFileStatus {
    #[must_use]
    pub const fn indicator(self) -> char {
        match self {
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Untracked => '?',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub status: DiffFileStatus,
    pub additions: usize,
    pub deletions: usize,
    /// Unified diff hunks starting from the first `@@` header, or empty for binary / mode-only
    /// changes.
    pub patch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSnapshot {
    /// Active branch name, or detached commit label (e.g. `detached@abc1234`).
    pub branch: String,
    /// Set when `scope` is [`DiffScope::BranchVsMain`].
    pub base_branch: Option<String>,
    pub scope: DiffScope,
    pub files: Vec<DiffFile>,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub truncated: bool,
}

impl DiffSnapshot {
    #[must_use]
    pub fn from_files(
        branch: String,
        base_branch: Option<String>,
        scope: DiffScope,
        files: Vec<DiffFile>,
        truncated: bool,
    ) -> Self {
        let total_additions = files.iter().map(|f| f.additions).sum();
        let total_deletions = files.iter().map(|f| f.deletions).sum();
        Self {
            branch,
            base_branch,
            scope,
            files,
            total_additions,
            total_deletions,
            truncated,
        }
    }
}

/// Errors when `cwd` is not a Git repository, no base branch exists for
/// [`DiffScope::BranchVsMain`], or `git` fails or times out.
pub async fn load_diff_snapshot(cwd: &Path, scope: DiffScope) -> Result<DiffSnapshot, String> {
    let (branch, has_head) = resolve_branch_and_head(cwd).await?;

    match scope {
        DiffScope::WorkingTree => load_working_tree_snapshot(cwd, branch, has_head).await,
        DiffScope::BranchVsMain => load_branch_snapshot(cwd, branch, has_head).await,
    }
}

async fn load_working_tree_snapshot(
    cwd: &Path,
    branch: String,
    has_head: bool,
) -> Result<DiffSnapshot, String> {
    let diff_args: &[&str] = if has_head {
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "HEAD",
            "--no-color",
            "--no-ext-diff",
            "--unified=3",
        ]
    } else {
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            "--unified=3",
        ]
    };

    let raw = run_git_stdout(cwd, diff_args).await?;
    let (diff_text, truncated) = clamp_utf8_output(&raw, MAX_DIFF_BYTES);
    let mut files = parse_unified_diff(diff_text);

    if let Ok(untracked_raw) =
        run_git_stdout(cwd, &["ls-files", "--others", "--exclude-standard", "-z"]).await
    {
        for rel_path in untracked_raw
            .split('\0')
            .filter(|path| !path.is_empty())
            .take(MAX_UNTRACKED_FILES)
        {
            if files.iter().any(|existing| existing.path == rel_path) {
                continue;
            }
            files.push(synthesize_untracked_file(cwd, rel_path).await);
        }
    }

    Ok(DiffSnapshot::from_files(
        branch,
        None,
        DiffScope::WorkingTree,
        files,
        truncated,
    ))
}

async fn load_branch_snapshot(
    cwd: &Path,
    branch: String,
    has_head: bool,
) -> Result<DiffSnapshot, String> {
    let base = resolve_base_branch(cwd)
        .await
        .ok_or_else(|| "No main or master branch found".to_owned())?;

    if !has_head {
        return Ok(DiffSnapshot::from_files(
            branch,
            Some(base),
            DiffScope::BranchVsMain,
            Vec::new(),
            false,
        ));
    }

    let range = format!("{base}...HEAD");
    let raw = run_git_stdout(
        cwd,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            &range,
            "--no-color",
            "--no-ext-diff",
            "--unified=3",
        ],
    )
    .await?;
    let (diff_text, truncated) = clamp_utf8_output(&raw, MAX_DIFF_BYTES);
    let files = parse_unified_diff(diff_text);

    Ok(DiffSnapshot::from_files(
        branch,
        Some(base),
        DiffScope::BranchVsMain,
        files,
        truncated,
    ))
}

async fn resolve_branch_and_head(cwd: &Path) -> Result<(String, bool), String> {
    let inside = run_git_stdout(cwd, &["rev-parse", "--is-inside-work-tree"]).await?;
    if inside.trim() != "true" {
        return Err("Not a git repository".to_owned());
    }

    let has_head = run_git_status_ok(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).await;
    if !has_head {
        let unborn = run_git_stdout(cwd, &["symbolic-ref", "--short", "HEAD"])
            .await
            .map_or_else(|_| "HEAD".to_owned(), |s| s.trim().to_owned());
        return Ok((unborn, false));
    }

    let abbrev = run_git_stdout(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .map_or_else(|_| "HEAD".to_owned(), |s| s.trim().to_owned());

    if abbrev == "HEAD" {
        let short = run_git_stdout(cwd, &["rev-parse", "--short", "HEAD"])
            .await
            .map_or_else(|_| "HEAD".to_owned(), |s| s.trim().to_owned());
        return Ok((format!("detached@{short}"), true));
    }

    Ok((abbrev, true))
}

async fn resolve_base_branch(cwd: &Path) -> Option<String> {
    for candidate in BASE_BRANCH_CANDIDATES {
        if run_git_status_ok(cwd, &["rev-parse", "--verify", "--quiet", candidate]).await {
            return Some((*candidate).to_owned());
        }
    }
    None
}

async fn run_git_status_ok(cwd: &Path, args: &[&str]) -> bool {
    let fut = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();

    matches!(
        tokio::time::timeout(GIT_COMMAND_TIMEOUT, fut).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn run_git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child =
        ProcessGroupChild::spawn(&mut cmd).map_err(|err| format!("failed to run git: {err}"))?;

    let output = match child
        .wait_with_bounded_output(None, Some(GIT_COMMAND_TIMEOUT), None, MAX_DIFF_BYTES + 4)
        .await
        .map_err(|err| format!("failed to run git: {err}"))?
    {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut | ProcessOutput::Cancelled => {
            return Err("git diff timed out".to_owned());
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format_git_stderr(&stderr, output.status));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn format_git_stderr(stderr: &str, status: std::process::ExitStatus) -> String {
    let trimmed = stderr.trim();
    let clean = crate::sanitize_body_line(trimmed);
    if clean.to_ascii_lowercase().contains("not a git repository") {
        return "Not a git repository".to_owned();
    }
    trimmed
        .lines()
        .map(|line| crate::sanitize_body_line(line).into_owned())
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| format!("git exited with status {status}"))
}

fn empty_untracked(rel_path: &str) -> DiffFile {
    DiffFile {
        path: rel_path.to_owned(),
        status: DiffFileStatus::Untracked,
        additions: 0,
        deletions: 0,
        patch: String::new(),
    }
}

async fn synthesize_untracked_file(cwd: &Path, rel_path: &str) -> DiffFile {
    let full_path = cwd.join(rel_path);
    let Ok(meta) = tokio::fs::symlink_metadata(&full_path).await else {
        return empty_untracked(rel_path);
    };
    if !meta.is_file() || meta.len() > MAX_UNTRACKED_FILE_BYTES {
        return empty_untracked(rel_path);
    }
    let Ok(bytes) = tokio::fs::read(&full_path).await else {
        return empty_untracked(rel_path);
    };
    if bytes.contains(&0) {
        return empty_untracked(rel_path);
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return empty_untracked(rel_path);
    }

    let mut patch = format!("@@ -0,0 +1,{} @@\n", lines.len());
    for line in &lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }

    DiffFile {
        path: rel_path.to_owned(),
        status: DiffFileStatus::Untracked,
        additions: lines.len(),
        deletions: 0,
        patch,
    }
}

fn clamp_utf8_output(raw: &str, max_bytes: usize) -> (&str, bool) {
    if raw.len() <= max_bytes {
        return (raw, false);
    }
    let boundary = raw.floor_char_boundary(max_bytes);
    let cut = raw[..boundary].rfind('\n').unwrap_or(boundary);
    (&raw[..cut], true)
}

#[must_use]
pub fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();

    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            if !current_lines.is_empty()
                && let Some(file) = parse_file_section(&current_lines)
            {
                files.push(file);
            }
            current_lines.clear();
        }
        if !current_lines.is_empty() || line.starts_with("diff --git ") {
            current_lines.push(line);
        }
    }

    if !current_lines.is_empty()
        && let Some(file) = parse_file_section(&current_lines)
    {
        files.push(file);
    }

    files
}

fn parse_file_section(lines: &[&str]) -> Option<DiffFile> {
    let header = *lines.first()?;
    let mut path = parse_diff_git_header_path(header)?;
    let mut status = DiffFileStatus::Modified;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut patch_lines: Vec<&str> = Vec::new();
    let mut in_hunk = false;

    for &line in lines.iter().skip(1) {
        if !in_hunk {
            if line.starts_with("new file mode") {
                status = DiffFileStatus::Added;
                continue;
            }
            if line.starts_with("deleted file mode") {
                status = DiffFileStatus::Deleted;
                continue;
            }
            if line.starts_with("rename from ") {
                status = DiffFileStatus::Renamed;
                continue;
            }
            if let Some(rest) = line.strip_prefix("rename to ") {
                path = unquote_git_path(rest);
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                if rest == "/dev/null" {
                    status = DiffFileStatus::Deleted;
                } else {
                    path = strip_git_prefix(&unquote_git_path(rest));
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                if rest == "/dev/null" {
                    status = DiffFileStatus::Added;
                }
                continue;
            }
            if line.starts_with("@@ ") {
                in_hunk = true;
                patch_lines.push(line);
            }
            continue;
        }

        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
        patch_lines.push(line);
    }

    Some(DiffFile {
        path,
        status,
        additions,
        deletions,
        patch: patch_lines.join("\n"),
    })
}

fn parse_diff_git_header_path(header: &str) -> Option<String> {
    let rest = header.strip_prefix("diff --git ")?;
    if let Some(idx) = rest.rfind(" b/") {
        return Some(unquote_git_path(&rest[idx + 3..]));
    }
    let last = rest.split_whitespace().last()?;
    Some(strip_git_prefix(&unquote_git_path(last)))
}

fn strip_git_prefix(path: &str) -> String {
    path.strip_prefix("b/")
        .or_else(|| path.strip_prefix("a/"))
        .unwrap_or(path)
        .to_owned()
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::tempdir;

    use super::{
        DiffFileStatus, DiffScope, DiffSnapshot, clamp_utf8_output, format_git_stderr,
        load_diff_snapshot, parse_unified_diff, unquote_git_path,
    };
    use crate::test_support::run_git as git;

    #[test]
    fn parse_unified_diff_extracts_modified_added_deleted_and_renamed_files() {
        let raw = indoc! {r#"
            diff --git a/src/lib.rs b/src/lib.rs
            index 1111111..2222222 100644
            --- a/src/lib.rs
            +++ b/src/lib.rs
            @@ -1,3 +1,4 @@
             pub fn hello() {
            -    println!("old");
            +    println!("new");
            +    println!("extra");
             }
            diff --git a/src/new.rs b/src/new.rs
            new file mode 100644
            --- /dev/null
            +++ b/src/new.rs
            @@ -0,0 +1,2 @@
            +pub fn created() {}
            +// done
            diff --git a/src/removed.rs b/src/removed.rs
            deleted file mode 100644
            --- a/src/removed.rs
            +++ /dev/null
            @@ -1,2 +0,0 @@
            -pub fn gone() {}
            -
            diff --git a/src/old_name.rs b/src/new_name.rs
            similarity index 100%
            rename from src/old_name.rs
            rename to src/new_name.rs
        "#};

        let files = parse_unified_diff(raw);
        assert_eq!(files.len(), 4);

        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].status, DiffFileStatus::Modified);
        assert_eq!(files[0].additions, 2);
        assert_eq!(files[0].deletions, 1);
        assert!(files[0].patch.starts_with("@@ -1,3 +1,4 @@"));

        assert_eq!(files[1].path, "src/new.rs");
        assert_eq!(files[1].status, DiffFileStatus::Added);
        assert_eq!(files[1].additions, 2);
        assert_eq!(files[1].deletions, 0);

        assert_eq!(files[2].path, "src/removed.rs");
        assert_eq!(files[2].status, DiffFileStatus::Deleted);
        assert_eq!(files[2].additions, 0);
        assert_eq!(files[2].deletions, 2);

        assert_eq!(files[3].path, "src/new_name.rs");
        assert_eq!(files[3].status, DiffFileStatus::Renamed);
        assert_eq!(files[3].patch, "");

        let snapshot = DiffSnapshot::from_files(
            "feat/test".into(),
            None,
            DiffScope::WorkingTree,
            files,
            false,
        );
        assert_eq!(snapshot.total_additions, 4);
        assert_eq!(snapshot.total_deletions, 3);
    }

    #[test]
    fn parse_unified_diff_counts_hunk_lines_starting_with_triple_plus_or_minus() {
        let raw = indoc! {"
            diff --git a/doc.md b/doc.md
            --- a/doc.md
            +++ b/doc.md
            @@ -1,3 +1,3 @@
            ----
            --- old sql comment
            +++ added triple plus
             keep
        "};
        let files = parse_unified_diff(raw);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].additions, 1);
        assert_eq!(files[0].deletions, 2);
    }

    #[test]
    fn clamp_utf8_output_truncates_on_line_boundary() {
        let input = "line1\nline2\nline3\n";
        let (clamped, truncated) = clamp_utf8_output(input, 10);
        assert!(truncated);
        assert_eq!(clamped, "line1");

        let (full, not_truncated) = clamp_utf8_output(input, 100);
        assert!(!not_truncated);
        assert_eq!(full, input);
    }

    #[test]
    fn unquote_git_path_unescapes_quotes_and_backslashes() {
        assert_eq!(unquote_git_path("src/lib.rs"), "src/lib.rs");
        assert_eq!(
            unquote_git_path(r#""dir\\sub\"quote.rs""#),
            r#"dir\sub"quote.rs"#
        );
    }

    #[tokio::test]
    async fn load_diff_snapshot_reads_working_tree_untracked_and_branch_vs_main() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let err = load_diff_snapshot(root, DiffScope::WorkingTree)
            .await
            .expect_err("non-git dir must error");
        assert_eq!(err, "Not a git repository");

        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("README.md"), "hello\nworld\n").expect("write readme");
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "initial"]);

        git(root, &["checkout", "-b", "feat/demo"]);
        std::fs::write(root.join("README.md"), "hello\nfeature\n").expect("edit readme");
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "branch change"]);

        std::fs::write(root.join("README.md"), "hello\nfeature\nworking\n").expect("wt edit");
        std::fs::write(root.join("café.txt"), "new line\n").expect("untracked");

        let wt = load_diff_snapshot(root, DiffScope::WorkingTree)
            .await
            .expect("working tree diff");
        assert_eq!(wt.branch, "feat/demo");
        assert_eq!(wt.scope, DiffScope::WorkingTree);
        assert_eq!(wt.files.len(), 2);
        assert_eq!(wt.files[0].path, "README.md");
        assert_eq!(wt.files[0].additions, 1);
        assert_eq!(wt.files[1].path, "café.txt");
        assert_eq!(wt.files[1].status, DiffFileStatus::Untracked);
        assert_eq!(wt.files[1].additions, 1);
        assert_eq!(wt.total_additions, 2);

        let vs_main = load_diff_snapshot(root, DiffScope::BranchVsMain)
            .await
            .expect("branch vs main diff");
        assert_eq!(vs_main.branch, "feat/demo");
        assert_eq!(vs_main.base_branch.as_deref(), Some("main"));
        assert_eq!(vs_main.files.len(), 1);
        assert_eq!(vs_main.files[0].path, "README.md");
        assert_eq!(vs_main.files[0].additions, 1);
        assert_eq!(vs_main.files[0].deletions, 1);
    }

    #[tokio::test]
    async fn load_diff_snapshot_handles_empty_untracked_empty_branch_and_detached_head() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("README.md"), "hello\n").expect("write readme");
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "initial"]);

        let empty_branch = load_diff_snapshot(root, DiffScope::BranchVsMain)
            .await
            .expect("empty branch diff on main");
        assert_eq!(empty_branch.branch, "main");
        assert_eq!(empty_branch.base_branch.as_deref(), Some("main"));
        assert_eq!(empty_branch.files, []);

        std::fs::write(root.join("empty.txt"), "").expect("write empty untracked");
        std::fs::write(root.join("binary.bin"), [0u8, 1, 2]).expect("write binary untracked");
        git(root, &["checkout", "--detach", "HEAD"]);

        let detached = load_diff_snapshot(root, DiffScope::WorkingTree)
            .await
            .expect("detached head working tree diff");
        assert!(
            detached.branch.starts_with("detached@"),
            "expected detached@<sha>, got {}",
            detached.branch
        );
        assert_eq!(detached.files.len(), 2);
        for file in &detached.files {
            assert_eq!(file.status, DiffFileStatus::Untracked);
            assert_eq!(file.additions, 0);
            assert_eq!(file.deletions, 0);
            assert_eq!(file.patch, "");
        }
    }

    #[tokio::test]
    async fn load_diff_snapshot_preserves_spaced_untracked_names_and_skips_symlinks() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let outside = tempdir().expect("outside tempdir");
        let target_path = outside.path().join("secret.txt");
        std::fs::write(&target_path, "outside content\n").expect("write outside target");

        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join("README.md"), "hello\n").expect("write readme");
        git(root, &["add", "README.md"]);
        git(root, &["commit", "-m", "initial"]);

        let spaced_name = " spaced name .txt";
        std::fs::write(root.join(spaced_name), "line one\nline two\n")
            .expect("write spaced untracked file");
        std::os::unix::fs::symlink(&target_path, root.join("link.txt"))
            .expect("create untracked symlink");

        let wt = load_diff_snapshot(root, DiffScope::WorkingTree)
            .await
            .expect("working tree diff");

        let spaced = wt
            .files
            .iter()
            .find(|file| file.path == spaced_name)
            .expect("spaced filename must be preserved verbatim");
        assert_eq!(spaced.status, DiffFileStatus::Untracked);
        assert_eq!(spaced.additions, 2);
        assert!(spaced.patch.contains("+line one"));

        let link = wt
            .files
            .iter()
            .find(|file| file.path == "link.txt")
            .expect("untracked symlink entry must be listed");
        assert_eq!(link.status, DiffFileStatus::Untracked);
        assert_eq!(link.additions, 0);
        assert_eq!(link.deletions, 0);
        assert_eq!(link.patch, "");
    }

    #[test]
    fn format_git_stderr_handles_ansi_wrapped_repo_error_blank_first_line_and_ansi_only() {
        let status = std::process::Command::new("false")
            .status()
            .expect("run false for non-zero ExitStatus");

        assert_eq!(
            format_git_stderr(
                concat!(
                    "\x1b[31m",
                    "fatal: not a git repository (or parent)\x1b[0m\n"
                ),
                status
            ),
            "Not a git repository"
        );
        assert_eq!(
            format_git_stderr("\x1b[31m\x1b[0m\n\x1b[33m   \x1b[0m", status),
            format!("git exited with status {status}")
        );
        assert_eq!(
            format_git_stderr(
                concat!(
                    "\x1b[31m\x1b[0m\n",
                    "\x1b[31m",
                    "fatal: ambiguous argument 'HEAD'\x1b[0m\n",
                    "second line"
                ),
                status
            ),
            "fatal: ambiguous argument 'HEAD'"
        );
    }
}
