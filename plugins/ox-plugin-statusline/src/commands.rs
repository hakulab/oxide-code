//! Shared TTL-cached async executor for `{ command = [...] }` statusline segments.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio::time::timeout;

/// Default cache time-to-live for command segment outputs.
pub const DEFAULT_COMMAND_CACHE_TTL: Duration = Duration::from_secs(2);

/// Default per-command execution timeout.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
struct CachedOutput {
    output: Option<String>,
    fetched_at: Instant,
}

type CacheKey = (String, Vec<String>);
type CacheEntries = HashMap<CacheKey, CachedOutput>;

/// Concurrent TTL cache mapping `(cwd, argv)` pairs to command stdout.
#[derive(Debug, Clone)]
pub struct CommandCache {
    entries: Arc<RwLock<CacheEntries>>,
    ttl: Duration,
    timeout: Duration,
}

impl Default for CommandCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandCache {
    /// Creates a cache using [`DEFAULT_COMMAND_CACHE_TTL`] and [`DEFAULT_COMMAND_TIMEOUT`].
    pub fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            ttl: DEFAULT_COMMAND_CACHE_TTL,
            timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    /// Creates a cache with custom TTL and execution timeout durations.
    pub fn with_ttl_and_timeout(ttl: Duration, timeout: Duration) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            ttl,
            timeout,
        }
    }

    /// Resolves stdout for all `commands` in `cwd`, returning cached values within TTL and
    /// executing stale or missing commands concurrently.
    pub async fn resolve_commands(
        &self,
        cwd: &str,
        commands: &[Vec<String>],
    ) -> BTreeMap<Vec<String>, String> {
        let unique: Vec<Vec<String>> = commands
            .iter()
            .filter(|cmd| !cmd.is_empty())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        if unique.is_empty() {
            return BTreeMap::new();
        }

        let now = Instant::now();
        let mut results = BTreeMap::new();
        let mut pending = Vec::new();

        {
            let guard = self.entries.read().await;
            for cmd in unique {
                let key = (cwd.to_owned(), cmd.clone());
                if let Some(cached) = guard.get(&key)
                    && now.duration_since(cached.fetched_at) < self.ttl
                {
                    if let Some(text) = &cached.output {
                        results.insert(cmd, text.clone());
                    }
                    continue;
                }
                pending.push(cmd);
            }
        }

        if pending.is_empty() {
            return results;
        }

        let mut tasks = JoinSet::new();
        for cmd in pending {
            let cwd_owned = cwd.to_owned();
            let cmd_timeout = self.timeout;
            tasks.spawn(async move {
                let output = run_command(&cwd_owned, &cmd, cmd_timeout).await;
                (cmd, output)
            });
        }

        let mut fresh = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok((cmd, output)) = joined {
                fresh.push((cmd, output));
            }
        }

        let fetched_at = Instant::now();
        let mut guard = self.entries.write().await;
        for (cmd, output) in fresh {
            if let Some(text) = &output {
                results.insert(cmd.clone(), text.clone());
            }
            guard.insert((cwd.to_owned(), cmd), CachedOutput { output, fetched_at });
        }

        results
    }
}

async fn run_command(cwd: &str, cmd: &[String], cmd_timeout: Duration) -> Option<String> {
    let (program, args) = cmd.split_first()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if !cwd.is_empty() {
        command.current_dir(cwd);
    }

    let child = command.spawn().ok()?;
    let output = timeout(cmd_timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim_end_matches(['\r', '\n']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::tempdir;

    use super::CommandCache;

    #[tokio::test]
    async fn cache_reuses_output_within_ttl_and_refreshes_after_expiry() {
        let dir = tempdir().expect("tempdir");
        let counter_file = dir.path().join("count.txt");
        let script = format!(
            "n=$(cat '{p}' 2>/dev/null || echo 0); n=$((n + 1)); echo \"$n\" > '{p}'; echo \"run-$n\"",
            p = counter_file.display()
        );
        let cmd = vec!["sh".to_owned(), "-c".to_owned(), script];
        let cache = CommandCache::with_ttl_and_timeout(
            Duration::from_millis(120),
            Duration::from_millis(500),
        );
        let cwd = dir.path().to_string_lossy().into_owned();

        let first = cache
            .resolve_commands(&cwd, std::slice::from_ref(&cmd))
            .await;
        assert_eq!(first.get(&cmd).map(String::as_str), Some("run-1"));

        let second = cache
            .resolve_commands(&cwd, std::slice::from_ref(&cmd))
            .await;
        assert_eq!(second.get(&cmd).map(String::as_str), Some("run-1"));

        tokio::time::sleep(Duration::from_millis(150)).await;

        let third = cache
            .resolve_commands(&cwd, std::slice::from_ref(&cmd))
            .await;
        assert_eq!(third.get(&cmd).map(String::as_str), Some("run-2"));
    }

    #[tokio::test]
    async fn cache_omits_timed_out_and_failing_commands() {
        let dir = tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();
        let cache =
            CommandCache::with_ttl_and_timeout(Duration::from_secs(2), Duration::from_millis(200));

        let slow = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "sleep 2; echo late".to_owned(),
        ];
        let fail = vec!["sh".to_owned(), "-c".to_owned(), "exit 1".to_owned()];
        let ok = vec!["sh".to_owned(), "-c".to_owned(), "echo good".to_owned()];

        let out = cache
            .resolve_commands(&cwd, &[slow.clone(), fail.clone(), ok.clone()])
            .await;
        assert!(!out.contains_key(&slow));
        assert!(!out.contains_key(&fail));
        assert_eq!(out.get(&ok).map(String::as_str), Some("good"));
    }
}
