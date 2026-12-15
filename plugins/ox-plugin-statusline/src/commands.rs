//! Shared TTL-cached async executor for `{ command = [...] }` statusline segments.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Default cache time-to-live for command segment outputs.
pub const DEFAULT_COMMAND_CACHE_TTL: Duration = Duration::from_secs(2);

/// Default per-command execution timeout.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
struct CachedOutput {
    output: Option<String>,
    fetched_at: Instant,
}

type CacheEntries = HashMap<String, HashMap<Vec<String>, CachedOutput>>;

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
    #[cfg(test)]
    pub(crate) fn with_ttl_and_timeout(ttl: Duration, timeout: Duration) -> Self {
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
        commands: &[&[String]],
    ) -> BTreeMap<Vec<String>, String> {
        let unique: BTreeSet<&[String]> = commands
            .iter()
            .copied()
            .filter(|cmd| !cmd.is_empty())
            .collect();

        if unique.is_empty() {
            return BTreeMap::new();
        }

        let now = Instant::now();
        let mut results = BTreeMap::new();
        let mut pending = Vec::new();

        {
            let guard = self.entries.read().await;
            let cwd_entries = guard.get(cwd);
            for cmd in unique {
                if let Some(cached) = cwd_entries.and_then(|entries| entries.get(cmd))
                    && now.duration_since(cached.fetched_at) < self.ttl
                {
                    if let Some(text) = &cached.output {
                        results.insert(cmd.to_vec(), text.clone());
                    }
                    continue;
                }
                pending.push(cmd.to_vec());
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
        let cwd_entries = guard.entry(cwd.to_owned()).or_default();
        for (cmd, output) in fresh {
            if let Some(text) = &output {
                results.insert(cmd.clone(), text.clone());
            }
            cwd_entries.insert(cmd, CachedOutput { output, fetched_at });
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
        .stderr(Stdio::null());
    if !cwd.is_empty() {
        command.current_dir(cwd);
    }

    let mut child = ProcessGroupChild::spawn(&mut command).ok()?;
    let ProcessOutput::Completed(output) = child
        .wait_with_output(None, Some(cmd_timeout), None)
        .await
        .ok()?
    else {
        return None;
    };
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim_end_matches(['\r', '\n']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::CommandCache;

    #[tokio::test]
    async fn cache_reuses_output_within_ttl_and_refreshes_after_expiry() {
        let dir = tempdir().expect("tempdir");
        let counter_file = dir.path().join("count.txt");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counter.sh");
        let cmd = vec![
            "sh".to_owned(),
            fixture.to_string_lossy().into_owned(),
            counter_file.to_string_lossy().into_owned(),
            "run".to_owned(),
        ];
        let cache =
            CommandCache::with_ttl_and_timeout(Duration::from_millis(250), Duration::from_secs(5));
        let cwd = dir.path().to_string_lossy().into_owned();

        let first = cache.resolve_commands(&cwd, &[cmd.as_slice()]).await;
        assert_eq!(first.get(&cmd).map(String::as_str), Some("run-1"));

        let second = cache.resolve_commands(&cwd, &[cmd.as_slice()]).await;
        assert_eq!(second.get(&cmd).map(String::as_str), Some("run-1"));

        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(300)).await;
        tokio::time::resume();

        let third = cache.resolve_commands(&cwd, &[cmd.as_slice()]).await;
        assert_eq!(third.get(&cmd).map(String::as_str), Some("run-2"));
    }

    #[tokio::test]
    async fn cache_omits_timed_out_and_failing_commands() {
        let dir = tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();
        let cache = CommandCache::with_ttl_and_timeout(
            Duration::from_secs(2),
            Duration::from_millis(1_000),
        );

        let slow = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "sleep 5; echo late".to_owned(),
        ];
        let fail = vec!["sh".to_owned(), "-c".to_owned(), "exit 1".to_owned()];
        let ok = vec!["sh".to_owned(), "-c".to_owned(), "echo good".to_owned()];

        let out = cache
            .resolve_commands(&cwd, &[slow.as_slice(), fail.as_slice(), ok.as_slice()])
            .await;
        assert!(!out.contains_key(&slow));
        assert!(!out.contains_key(&fail));
        assert_eq!(out.get(&ok).map(String::as_str), Some("good"));
    }
}
