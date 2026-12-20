//! Shared TTL-cached async executor for `{ command = [...] }` statusline segments.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ox_sys::process::ProcessGroupChild;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Default cache time-to-live for command segment outputs.
pub const DEFAULT_COMMAND_CACHE_TTL: Duration = Duration::from_secs(2);

/// Default per-command execution timeout.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_millis(500);

/// Maximum number of stdout bytes retained from a statusline command.
const MAX_COMMAND_STDOUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
struct CachedOutput {
    output: Option<String>,
    fetched_at: Instant,
}

type CacheKey = (String, Vec<String>);
type CacheEntries = HashMap<String, HashMap<Vec<String>, CachedOutput>>;
type InFlightMap = HashMap<CacheKey, watch::Receiver<Option<Option<String>>>>;

/// Concurrent TTL cache mapping `(cwd, argv)` pairs to command stdout.
#[derive(Debug, Clone)]
pub struct CommandCache {
    entries: Arc<RwLock<CacheEntries>>,
    in_flight: Arc<Mutex<InFlightMap>>,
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
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            ttl: DEFAULT_COMMAND_CACHE_TTL,
            timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    /// Creates a cache with custom TTL and execution timeout durations.
    #[cfg(test)]
    pub(crate) fn with_ttl_and_timeout(ttl: Duration, timeout: Duration) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            ttl,
            timeout,
        }
    }

    /// Resolves stdout for all `commands` in `cwd`, returning cached values within TTL, coalescing
    /// concurrent refreshes per `(cwd, argv)`, and evicting expired cache entries.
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
            let rx = self.start_or_join_refresh(cwd, &cmd).await;
            tasks.spawn(async move {
                let mut rx = rx;
                let output = rx
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|val| val.clone().flatten());
                (cmd, output)
            });
        }

        while let Some(joined) = tasks.join_next().await {
            if let Ok((cmd, Some(text))) = joined {
                results.insert(cmd, text);
            }
        }

        results
    }

    async fn start_or_join_refresh(
        &self,
        cwd: &str,
        cmd: &[String],
    ) -> watch::Receiver<Option<Option<String>>> {
        let key = (cwd.to_owned(), cmd.to_vec());
        let mut in_flight = self.in_flight.lock().await;
        if let Some(existing) = in_flight.get(&key) {
            return existing.clone();
        }

        let (tx, rx) = watch::channel(None);
        in_flight.insert(key.clone(), rx.clone());
        drop(in_flight);

        let entries = Arc::clone(&self.entries);
        let in_flight_map = Arc::clone(&self.in_flight);
        let ttl = self.ttl;
        let timeout = self.timeout;

        tokio::spawn(async move {
            let (work_dir, argv) = &key;
            let output = run_command(work_dir, argv, timeout).await;
            let fetched_at = Instant::now();

            {
                let mut guard = entries.write().await;
                evict_expired(&mut guard, fetched_at, ttl);
                guard.entry(work_dir.clone()).or_default().insert(
                    argv.clone(),
                    CachedOutput {
                        output: output.clone(),
                        fetched_at,
                    },
                );
            }

            {
                let mut guard = in_flight_map.lock().await;
                guard.remove(&key);
            }

            _ = tx.send(Some(output));
        });

        rx
    }
}

fn evict_expired(entries: &mut CacheEntries, now: Instant, ttl: Duration) {
    entries.retain(|_, cwd_entries| {
        cwd_entries.retain(|_, cached| now.duration_since(cached.fetched_at) < ttl);
        !cwd_entries.is_empty()
    });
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
    let stdout = child.take_stdout()?;

    let outcome = tokio::select! {
        biased;
        () = tokio::time::sleep(cmd_timeout) => None,
        result = async {
            let bytes = read_bounded_first_line(stdout, MAX_COMMAND_STDOUT_BYTES).await.ok()?;
            let status = child.wait().await.ok()?;
            Some((status, bytes))
        } => result,
    };

    let Some((status, bytes)) = outcome else {
        child.terminate().await;
        return None;
    };
    if !status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&bytes);
    let first_line = text.lines().next().unwrap_or_default();
    (!first_line.is_empty()).then(|| first_line.to_owned())
}

async fn read_bounded_first_line<R: AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut limited = reader.take(max_bytes as u64);
    let mut line = Vec::new();
    let mut buffered = BufReader::new(&mut limited);
    _ = buffered.read_until(b'\n', &mut line).await?;
    drop(buffered);

    let mut remaining = limited.into_inner();
    _ = tokio::io::copy(&mut remaining, &mut tokio::io::sink()).await?;
    Ok(line)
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
        let cmd = counter_command(&counter_file, "run");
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
    async fn cache_coalesces_in_flight_refreshes() {
        let dir = tempdir().expect("tempdir");
        let counter_file = dir.path().join("command's count.txt");
        let mut cmd = counter_command(&counter_file, "coalesced");
        cmd.extend(["--sleep".to_owned(), "0.05".to_owned()]);
        let cache =
            CommandCache::with_ttl_and_timeout(Duration::from_millis(200), Duration::from_secs(5));
        let cwd = dir.path().to_string_lossy().into_owned();

        let cmds = [cmd.as_slice()];
        let (first, second) = tokio::join!(
            cache.resolve_commands(&cwd, &cmds),
            cache.resolve_commands(&cwd, &cmds),
        );
        assert_eq!(first.get(&cmd).map(String::as_str), Some("coalesced-1"));
        assert_eq!(second.get(&cmd).map(String::as_str), Some("coalesced-1"));
    }

    #[tokio::test]
    async fn cache_omits_timed_out_and_failing_commands() {
        let dir = tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();
        let cache = CommandCache::with_ttl_and_timeout(
            Duration::from_secs(2),
            Duration::from_millis(1_000),
        );

        let mut slow = counter_command(&dir.path().join("count.txt"), "late");
        slow.extend(["--sleep".to_owned(), "5".to_owned()]);
        let failure = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fail.sh");
        let fail = vec!["sh".to_owned(), failure.to_string_lossy().into_owned()];
        let ok = vec!["echo".to_owned(), "good".to_owned()];

        let out = cache
            .resolve_commands(&cwd, &[slow.as_slice(), fail.as_slice(), ok.as_slice()])
            .await;
        assert!(!out.contains_key(&slow));
        assert!(!out.contains_key(&fail));
        assert_eq!(out.get(&ok).map(String::as_str), Some("good"));
    }

    #[tokio::test]
    async fn cache_bounds_retained_stdout_and_drains_large_output_cleanly() {
        let dir = tempdir().expect("tempdir");
        let cwd = dir.path().to_string_lossy().into_owned();
        let cache =
            CommandCache::with_ttl_and_timeout(Duration::from_secs(2), Duration::from_secs(5));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/large_output.sh");

        let multiline = vec![
            "sh".to_owned(),
            fixture.to_string_lossy().into_owned(),
            "multiline".to_owned(),
        ];
        let out = cache.resolve_commands(&cwd, &[multiline.as_slice()]).await;
        assert_eq!(out.get(&multiline).map(String::as_str), Some("first-line"));

        let single_long_line = vec![
            "sh".to_owned(),
            fixture.to_string_lossy().into_owned(),
            "single-line".to_owned(),
        ];
        let out = cache
            .resolve_commands(&cwd, &[single_long_line.as_slice()])
            .await;
        let retained = out
            .get(&single_long_line)
            .expect("single long line command should succeed");
        assert_eq!(retained.len(), super::MAX_COMMAND_STDOUT_BYTES);
        assert!(retained.starts_with("START-"));
        assert!(!retained.contains("-TAIL"));
    }

    fn counter_command(counter_file: &Path, prefix: &str) -> Vec<String> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/counter.sh");
        vec![
            "sh".to_owned(),
            fixture.to_string_lossy().into_owned(),
            counter_file.to_string_lossy().into_owned(),
            prefix.to_owned(),
        ]
    }
}
