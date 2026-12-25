//! Non-blocking Git status inspection and stale-while-revalidate cache for the `git` segment.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{Mutex, RwLock, watch};
use tokio::time::Instant;

use crate::commands::run_bounded_command;

/// Freshness window during which cached Git status is returned without background refresh.
const DEFAULT_GIT_FRESH_TTL: Duration = Duration::from_secs(2);

/// Maximum age during which stale Git status may be served while refreshing in the background.
const DEFAULT_GIT_MAX_STALE: Duration = Duration::from_secs(30);

/// Fast-wait budget for a cold or mtime-invalidated Git query in daemon / stdio modes.
pub(crate) const DEFAULT_GIT_COLD_WAIT: Duration = Duration::from_millis(150);

/// Fast-wait budget for a cold Git query in one-shot `--once` CLI mode.
pub(crate) const ONCE_GIT_COLD_WAIT: Duration = Duration::from_millis(500);

/// Hard kill timeout for the background `git status` subprocess.
const DEFAULT_GIT_CMD_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum stdout bytes retained from `git status --porcelain=v2 --branch`.
const MAX_GIT_STDOUT_BYTES: usize = 256 * 1024;

/// Maximum bytes read from a `.git` file when resolving `gitdir:`.
const MAX_DOT_GIT_FILE_BYTES: u64 = 4096;

/// Parsed Git repository status summary for the `git` statusline segment.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitInfo {
    /// Current branch name, `@<7-char-sha>` for detached HEAD, or `(initial)` for unborn HEAD.
    pub branch: String,
    /// Commits ahead of upstream.
    pub ahead: u32,
    /// Commits behind upstream.
    pub behind: u32,
    /// Count of staged changes.
    pub staged: u32,
    /// Count of unstaged working-tree modifications.
    pub modified: u32,
    /// Count of untracked files.
    pub untracked: u32,
    /// Count of unmerged conflict entries.
    pub conflicts: u32,
    /// Whether the checkout is a linked secondary worktree.
    pub is_worktree: bool,
    /// Directory name of the linked secondary worktree, when inside one.
    pub worktree_name: Option<String>,
}

/// Resolved repository paths discovered by walking ancestors for `.git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitRepoLocation {
    /// Working tree root containing `.git`.
    pub(crate) repo_root: PathBuf,
    /// Git metadata directory containing `HEAD` and `index`.
    pub(crate) git_dir: PathBuf,
    /// `true` when this checkout is a linked secondary worktree.
    pub(crate) is_worktree: bool,
    /// Main repository working tree root for a linked secondary worktree, when non-bare.
    pub(crate) main_repo_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GitMtimeStamp {
    head_mtime: Option<SystemTime>,
    index_mtime: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct CachedGitInfo {
    info: Option<GitInfo>,
    mtime: GitMtimeStamp,
    fetched_at: Instant,
}

type GitCacheKey = (PathBuf, bool);
type GitCacheEntries = HashMap<GitCacheKey, CachedGitInfo>;
type GitInFlightMap = HashMap<GitCacheKey, watch::Receiver<Option<Option<GitInfo>>>>;

/// Non-blocking stale-while-revalidate cache for Git repository status.
#[derive(Debug, Clone)]
pub(crate) struct GitCache {
    entries: Arc<RwLock<GitCacheEntries>>,
    in_flight: Arc<Mutex<GitInFlightMap>>,
    fresh_ttl: Duration,
    max_stale: Duration,
    cmd_timeout: Duration,
}

impl Default for GitCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GitCache {
    /// Creates a cache with default freshness, stale, and command timeout durations.
    pub(crate) fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            fresh_ttl: DEFAULT_GIT_FRESH_TTL,
            max_stale: DEFAULT_GIT_MAX_STALE,
            cmd_timeout: DEFAULT_GIT_CMD_TIMEOUT,
        }
    }

    /// Creates a cache with custom TTL, stale window, and command timeout durations.
    #[cfg(test)]
    pub(crate) fn with_durations(
        fresh_ttl: Duration,
        max_stale: Duration,
        cmd_timeout: Duration,
    ) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            fresh_ttl,
            max_stale,
            cmd_timeout,
        }
    }

    /// Resolves [`GitInfo`] for `cwd`, skipping non-repos with zero subprocesses and using
    /// stale-while-revalidate caching with `HEAD` / `index` mtime invalidation.
    #[cfg(test)]
    pub(crate) async fn resolve(
        &self,
        cwd: &Path,
        show_untracked: bool,
        cold_wait: Duration,
    ) -> Option<GitInfo> {
        let loc = find_git_repo(cwd)?;
        self.resolve_repo(&loc, show_untracked, cold_wait).await
    }

    /// Resolves [`GitInfo`] for an already-discovered repository location using
    /// stale-while-revalidate caching with `HEAD` / `index` mtime invalidation.
    pub(crate) async fn resolve_repo(
        &self,
        loc: &GitRepoLocation,
        show_untracked: bool,
        cold_wait: Duration,
    ) -> Option<GitInfo> {
        let current_mtime = probe_git_mtime(&loc.git_dir);
        let key = (loc.repo_root.clone(), show_untracked);
        let now = Instant::now();

        let cached = {
            let guard = self.entries.read().await;
            guard.get(&key).cloned()
        };

        let stale_fallback = if let Some(entry) = cached {
            let age = now.duration_since(entry.fetched_at);
            let mtime_matches = entry.mtime == current_mtime;

            if mtime_matches && age < self.fresh_ttl {
                return entry.info;
            }
            if mtime_matches && age < self.max_stale {
                _ = self.start_or_join_refresh(loc, show_untracked).await;
                return entry.info;
            }
            (age < self.max_stale).then_some(entry.info).flatten()
        } else {
            None
        };

        let mut rx = self.start_or_join_refresh(loc, show_untracked).await;
        match tokio::time::timeout(cold_wait, rx.wait_for(Option::is_some)).await {
            Ok(Ok(val)) => val.clone().flatten(),
            _ => stale_fallback,
        }
    }

    async fn start_or_join_refresh(
        &self,
        loc: &GitRepoLocation,
        show_untracked: bool,
    ) -> watch::Receiver<Option<Option<GitInfo>>> {
        let key = (loc.repo_root.clone(), show_untracked);
        let mut in_flight = self.in_flight.lock().await;
        if let Some(existing) = in_flight.get(&key) {
            return existing.clone();
        }

        let (tx, rx) = watch::channel(None);
        in_flight.insert(key.clone(), rx.clone());
        drop(in_flight);

        let entries = Arc::clone(&self.entries);
        let in_flight_map = Arc::clone(&self.in_flight);
        let max_stale = self.max_stale;
        let cmd_timeout = self.cmd_timeout;
        let loc = loc.clone();

        tokio::spawn(async move {
            let mtime = probe_git_mtime(&loc.git_dir);
            let info = query_git_status(&loc, show_untracked, cmd_timeout).await;
            let fetched_at = Instant::now();

            {
                let mut guard = entries.write().await;
                guard.retain(|_, cached| fetched_at.duration_since(cached.fetched_at) < max_stale);
                guard.insert(
                    key.clone(),
                    CachedGitInfo {
                        info: info.clone(),
                        mtime,
                        fetched_at,
                    },
                );
            }

            {
                let mut guard = in_flight_map.lock().await;
                guard.remove(&key);
            }

            _ = tx.send(Some(info));
        });

        rx
    }
}

/// Walks `cwd`'s ancestors to locate an enclosing `.git` directory or `gitdir:` file without
/// spawning any subprocess.
pub(crate) fn find_git_repo(cwd: &Path) -> Option<GitRepoLocation> {
    if cwd.as_os_str().is_empty() {
        return None;
    }

    for ancestor in cwd.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };

        if meta.is_dir() {
            return Some(GitRepoLocation {
                repo_root: ancestor.to_path_buf(),
                git_dir: dot_git,
                is_worktree: false,
                main_repo_root: None,
            });
        }

        if meta.is_file() && meta.len() <= MAX_DOT_GIT_FILE_BYTES {
            let Ok(content) = std::fs::read_to_string(&dot_git) else {
                continue;
            };
            let Some(raw_gitdir) = content
                .lines()
                .next()
                .and_then(|line| line.trim().strip_prefix("gitdir:"))
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            let git_dir_path = Path::new(raw_gitdir);
            let git_dir = if git_dir_path.is_absolute() {
                git_dir_path.to_path_buf()
            } else {
                ancestor.join(git_dir_path)
            };
            let commondir_path = git_dir.join("commondir");
            let is_worktree = commondir_path.is_file();
            let main_repo_root = if is_worktree {
                resolve_main_repo_root(&git_dir, &commondir_path)
            } else {
                None
            };

            return Some(GitRepoLocation {
                repo_root: ancestor.to_path_buf(),
                git_dir,
                is_worktree,
                main_repo_root,
            });
        }
    }

    None
}

fn resolve_main_repo_root(git_dir: &Path, commondir_path: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(commondir_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_DOT_GIT_FILE_BYTES {
        return None;
    }
    let content = std::fs::read_to_string(commondir_path).ok()?;
    let raw = content.lines().next()?.trim();
    if raw.is_empty() {
        return None;
    }
    let common_path = Path::new(raw);
    let joined = if common_path.is_absolute() {
        common_path.to_path_buf()
    } else {
        git_dir.join(common_path)
    };
    let common_dir = normalize_lexical_path(&joined);
    if common_dir.file_name() == Some(OsStr::new(".git")) {
        common_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
    } else {
        None
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    _ = parts.pop();
                }
                Some(Component::RootDir) => {}
                _ => parts.push(comp),
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => parts.push(comp),
        }
    }
    let mut out = PathBuf::new();
    for comp in parts {
        out.push(comp.as_os_str());
    }
    out
}

fn probe_git_mtime(git_dir: &Path) -> GitMtimeStamp {
    let head_mtime = std::fs::metadata(git_dir.join("HEAD"))
        .and_then(|m| m.modified())
        .ok();
    let index_mtime = std::fs::metadata(git_dir.join("index"))
        .and_then(|m| m.modified())
        .ok();
    GitMtimeStamp {
        head_mtime,
        index_mtime,
    }
}

async fn query_git_status(
    loc: &GitRepoLocation,
    show_untracked: bool,
    timeout: Duration,
) -> Option<GitInfo> {
    let repo_root = loc.repo_root.as_os_str();
    let mut argv: Vec<&std::ffi::OsStr> = vec![
        "git".as_ref(),
        "-C".as_ref(),
        repo_root,
        "--no-optional-locks".as_ref(),
        "status".as_ref(),
        "--porcelain=v2".as_ref(),
        "--branch".as_ref(),
    ];
    if !show_untracked {
        argv.push("--untracked-files=no".as_ref());
    }

    let stdout = run_bounded_command(None, &argv, timeout, MAX_GIT_STDOUT_BYTES).await?;
    let text = String::from_utf8_lossy(&stdout);
    let worktree_name = loc
        .is_worktree
        .then(|| {
            loc.repo_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .flatten();
    parse_porcelain_v2(&text, loc.is_worktree, worktree_name)
}

/// Parses `git status --porcelain=v2 --branch` stdout into a [`GitInfo`] summary.
pub(crate) fn parse_porcelain_v2(
    stdout: &str,
    is_worktree: bool,
    worktree_name: Option<String>,
) -> Option<GitInfo> {
    let mut branch_oid: Option<&str> = None;
    let mut branch_head: Option<&str> = None;
    let mut ahead = 0_u32;
    let mut behind = 0_u32;
    let mut staged = 0_u32;
    let mut modified = 0_u32;
    let mut untracked = 0_u32;
    let mut conflicts = 0_u32;

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("# branch.oid ") {
            branch_oid = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch_head = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            let mut parts = rest.split_whitespace();
            if let Some(a) = parts.next().and_then(|s| s.strip_prefix('+')) {
                ahead = a.parse().unwrap_or(0);
            }
            if let Some(b) = parts.next().and_then(|s| s.strip_prefix('-')) {
                behind = b.parse().unwrap_or(0);
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            let bytes = line.as_bytes();
            if bytes.len() >= 4 {
                if bytes[2] != b'.' {
                    staged = staged.saturating_add(1);
                }
                if bytes[3] != b'.' {
                    modified = modified.saturating_add(1);
                }
            }
        } else if line.starts_with("u ") {
            conflicts = conflicts.saturating_add(1);
        } else if line.starts_with("? ") {
            untracked = untracked.saturating_add(1);
        }
    }

    let branch = if branch_oid == Some("(initial)") {
        "(initial)".to_owned()
    } else if branch_head == Some("(detached)") {
        match branch_oid {
            Some(oid) if !oid.is_empty() => {
                let short: String = oid.chars().take(7).collect();
                format!("@{short}")
            }
            _ => "(detached)".to_owned(),
        }
    } else {
        match branch_head {
            Some(head) if !head.is_empty() => head.to_owned(),
            _ => return None,
        }
    };

    Some(GitInfo {
        branch,
        ahead,
        behind,
        staged,
        modified,
        untracked,
        conflicts,
        is_worktree,
        worktree_name: if is_worktree { worktree_name } else { None },
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    use indoc::indoc;
    use tempfile::tempdir;

    use super::{GitCache, GitInfo, find_git_repo, parse_porcelain_v2};

    #[test]
    fn parse_porcelain_v2_extracts_branch_ahead_behind_and_working_tree_counts() {
        let output = indoc! {"
            # branch.oid 1234567890abcdef1234567890abcdef12345678
            # branch.head feat/statusline
            # branch.upstream origin/feat/statusline
            # branch.ab +3 -1
            1 M. N... 100644 100644 100644 aaaa bbbb src/lib.rs
            1 .M N... 100644 100644 100644 aaaa bbbb src/main.rs
            1 MM N... 100644 100644 100644 aaaa bbbb src/render.rs
            2 R. N... 100644 100644 100644 aaaa bbbb R100 src/new.rs\tsrc/old.rs
            u UU N... 100644 100644 100644 100644 aaaa bbbb cccc src/conflict.rs
            ? untracked.txt
            ! ignored.log
        "};

        let info =
            parse_porcelain_v2(output, true, Some("wt-feat".to_owned())).expect("parsed git info");
        assert_eq!(
            info,
            GitInfo {
                branch: "feat/statusline".to_owned(),
                ahead: 3,
                behind: 1,
                staged: 3,
                modified: 2,
                untracked: 1,
                conflicts: 1,
                is_worktree: true,
                worktree_name: Some("wt-feat".to_owned()),
            }
        );

        let non_wt =
            parse_porcelain_v2(output, false, Some("ignored".to_owned())).expect("parsed non-wt");
        assert_eq!(non_wt.worktree_name, None);
    }

    #[test]
    fn parse_porcelain_v2_handles_detached_unborn_and_empty_outputs() {
        let detached = indoc! {"
            # branch.oid abcdef1234567890
            # branch.head (detached)
        "};
        let detached_info = parse_porcelain_v2(detached, false, None).expect("detached info");
        assert_eq!(detached_info.branch, "@abcdef1");

        let unborn = indoc! {"
            # branch.oid (initial)
            # branch.head main
        "};
        let unborn_info = parse_porcelain_v2(unborn, false, None).expect("unborn info");
        assert_eq!(unborn_info.branch, "(initial)");

        assert_eq!(parse_porcelain_v2("", false, None), None);
    }

    #[test]
    fn find_git_repo_detects_normal_repo_linked_worktree_submodule_and_non_repo() {
        let root = tempdir().expect("tempdir");

        let plain_dir = root.path().join("plain");
        std::fs::create_dir_all(&plain_dir).expect("create plain dir");
        assert_eq!(find_git_repo(&plain_dir), None);
        assert_eq!(find_git_repo(Path::new("")), None);

        let repo = root.path().join("repo");
        let nested = repo.join("crates/ox-tui");
        std::fs::create_dir_all(repo.join(".git")).expect("create .git dir");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        let loc = find_git_repo(&nested).expect("find normal repo");
        assert_eq!(loc.repo_root, repo);
        assert_eq!(loc.git_dir, repo.join(".git"));
        assert!(!loc.is_worktree);
        assert_eq!(loc.main_repo_root, None);

        let wt_git_dir = repo.join(".git/worktrees/feat");
        std::fs::create_dir_all(&wt_git_dir).expect("create worktree gitdir");
        std::fs::write(wt_git_dir.join("commondir"), "../..\n").expect("write commondir");
        let worktree = root.path().join("wt-feat");
        std::fs::create_dir_all(&worktree).expect("create worktree dir");
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../repo/.git/worktrees/feat\n",
        )
        .expect("write worktree .git file");

        let wt_loc = find_git_repo(&worktree).expect("find linked worktree");
        assert_eq!(wt_loc.repo_root, worktree);
        assert_eq!(wt_loc.git_dir, worktree.join("../repo/.git/worktrees/feat"));
        assert!(wt_loc.is_worktree);
        assert_eq!(wt_loc.main_repo_root.as_deref(), Some(repo.as_path()));

        let abs_worktree = root.path().join("wt-abs");
        std::fs::create_dir_all(&abs_worktree).expect("create abs worktree dir");
        let gitdir = wt_git_dir.display();
        std::fs::write(abs_worktree.join(".git"), format!("gitdir: {gitdir}\n"))
            .expect("write absolute worktree .git file");
        let abs_loc = find_git_repo(&abs_worktree).expect("find absolute gitdir worktree");
        assert_eq!(abs_loc.repo_root, abs_worktree);
        assert_eq!(abs_loc.git_dir, wt_git_dir);
        assert!(abs_loc.is_worktree);
        assert_eq!(abs_loc.main_repo_root.as_deref(), Some(repo.as_path()));

        let bare_repo = root.path().join("bare.git");
        let bare_wt_git_dir = bare_repo.join("worktrees/feat");
        std::fs::create_dir_all(&bare_wt_git_dir).expect("create bare worktree gitdir");
        std::fs::write(bare_wt_git_dir.join("commondir"), "../..\n").expect("write bare commondir");
        let bare_worktree = root.path().join("wt-bare");
        std::fs::create_dir_all(&bare_worktree).expect("create bare worktree dir");
        let bare_gitdir = bare_wt_git_dir.display();
        std::fs::write(
            bare_worktree.join(".git"),
            format!("gitdir: {bare_gitdir}\n"),
        )
        .expect("write bare worktree .git file");
        let bare_loc = find_git_repo(&bare_worktree).expect("find bare-repo worktree");
        assert_eq!(bare_loc.repo_root, bare_worktree);
        assert!(bare_loc.is_worktree);
        assert_eq!(bare_loc.main_repo_root, None);

        let sub_git_dir = repo.join(".git/modules/sub");
        std::fs::create_dir_all(&sub_git_dir).expect("create submodule gitdir");
        let submodule = root.path().join("sub");
        std::fs::create_dir_all(&submodule).expect("create submodule dir");
        std::fs::write(submodule.join(".git"), "gitdir: ../repo/.git/modules/sub\n")
            .expect("write submodule .git file");

        let sub_loc = find_git_repo(&submodule).expect("find submodule");
        assert!(!sub_loc.is_worktree);
        assert_eq!(sub_loc.main_repo_root, None);

        let malformed_child = repo.join("bad-child");
        std::fs::create_dir_all(&malformed_child).expect("create malformed child");
        std::fs::write(malformed_child.join(".git"), "not a gitdir pointer\n")
            .expect("write malformed .git file");
        let fallback_loc = find_git_repo(&malformed_child).expect("fall back to ancestor repo");
        assert_eq!(fallback_loc.repo_root, repo);
        assert_eq!(fallback_loc.git_dir, repo.join(".git"));
    }

    #[tokio::test]
    async fn git_cache_reads_real_repo_and_invalidates_immediately_on_head_and_index_change() {
        let dir = tempdir().expect("tempdir");
        let repo = dir.path();

        run_git(repo, &["init", "-b", "main"]);
        run_git(repo, &["config", "user.email", "test@example.com"]);
        run_git(repo, &["config", "user.name", "Test User"]);

        // Long TTL ensures refreshes below are driven by HEAD / index mtime invalidation.
        let cache = GitCache::with_durations(
            Duration::from_secs(60),
            Duration::from_secs(120),
            Duration::from_secs(5),
        );
        let wait = Duration::from_secs(2);

        let initial = cache
            .resolve(repo, true, wait)
            .await
            .expect("unborn repo info");
        assert_eq!(initial.branch, "(initial)");

        std::fs::write(repo.join("README.md"), "hello\n").expect("write README");
        run_git(repo, &["add", "README.md"]);
        run_git(repo, &["commit", "-m", "initial"]);
        bump_mtime(&repo.join(".git/HEAD"), 2);
        bump_mtime(&repo.join(".git/index"), 2);

        let clean = cache
            .resolve(repo, true, wait)
            .await
            .expect("clean main info");
        assert_eq!(clean.branch, "main");
        assert_eq!(clean.staged, 0);
        assert_eq!(clean.modified, 0);
        assert_eq!(clean.untracked, 0);

        std::fs::write(repo.join("staged.txt"), "data\n").expect("write staged file");
        run_git(repo, &["add", "staged.txt"]);
        bump_mtime(&repo.join(".git/index"), 4);

        let staged = cache
            .resolve(repo, true, wait)
            .await
            .expect("index-invalidated info");
        assert_eq!(staged.staged, 1);

        std::fs::write(repo.join("scratch.txt"), "temp\n").expect("write untracked");
        let no_untracked = cache
            .resolve(repo, false, wait)
            .await
            .expect("no-untracked info");
        assert_eq!(no_untracked.untracked, 0);
        assert_eq!(no_untracked.staged, 1);

        run_git(repo, &["checkout", "-b", "feat/demo"]);
        bump_mtime(&repo.join(".git/HEAD"), 6);
        let switched = cache
            .resolve(repo, true, wait)
            .await
            .expect("switched branch info");
        assert_eq!(switched.branch, "feat/demo");
        assert_eq!(switched.untracked, 1);
    }

    #[tokio::test]
    async fn git_cache_reuses_fresh_ttl_serves_stale_while_revalidating_and_coalesces() {
        let dir = tempdir().expect("tempdir");
        let non_repo = dir.path().join("plain");
        std::fs::create_dir_all(&non_repo).expect("create plain dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");

        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "Test User"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write a.txt");
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-m", "initial"]);

        let cache = GitCache::with_durations(
            Duration::from_secs(10),
            Duration::from_secs(30),
            Duration::from_secs(5),
        );
        let wait = Duration::from_secs(2);

        assert_eq!(cache.resolve(&non_repo, true, wait).await, None);

        let (first, second) = tokio::join!(
            cache.resolve(&repo, true, wait),
            cache.resolve(&repo, true, wait),
        );
        assert_eq!(first.as_ref().map(|g| g.branch.as_str()), Some("main"));
        assert_eq!(second, first);

        std::fs::write(repo.join("a.txt"), "two\n").expect("modify a.txt");

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        let fresh_hit = cache.resolve(&repo, true, wait).await.expect("fresh hit");
        assert_eq!(fresh_hit.modified, 0);

        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        let stale_hit = cache.resolve(&repo, true, wait).await.expect("stale hit");
        assert_eq!(stale_hit.modified, 0);

        let mut refreshed = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let info = cache.resolve(&repo, true, wait).await;
            if info.as_ref().is_some_and(|g| g.modified == 1) {
                refreshed = info;
                break;
            }
        }
        assert_eq!(refreshed.map(|g| g.modified), Some(1));

        let cold_timeout_cache = GitCache::with_durations(
            Duration::from_secs(10),
            Duration::from_secs(30),
            Duration::from_secs(5),
        );
        let timed_out = cold_timeout_cache
            .resolve(&repo, true, Duration::ZERO)
            .await;
        assert_eq!(timed_out, None);
    }

    fn bump_mtime(path: &Path, offset_secs: u64) {
        let target = SystemTime::now() + Duration::from_secs(offset_secs);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open git metadata file for mtime update");
        file.set_modified(target).expect("set_modified");
    }

    pub(crate) fn run_git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(args)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed with {status}");
    }
}
