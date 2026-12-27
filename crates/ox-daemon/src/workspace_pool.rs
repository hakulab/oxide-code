//! Workspace-scoped plugin pool with reference counting and idle cleanup.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use ox_core::trust::TrustDecision;
use ox_sys::sync::lock_unpoisoned;
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

/// Isolation key for workspace-scoped plugin groups.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspacePoolKey {
    /// Canonicalized workspace directory path.
    pub canonical_workdir: PathBuf,
    /// Workspace trust decision.
    pub trust: TrustDecision,
    /// Stable SHA-256 hex digest of the resolved sandbox policy.
    pub sandbox_hash: String,
    /// Stable SHA-256 hex digest of the effective workspace plugin configurations.
    pub plugin_config_hash: String,
    /// Stable SHA-256 hex digest of the effective workspace hook configurations.
    pub hook_config_hash: String,
}

impl WorkspacePoolKey {
    /// Builds a [`WorkspacePoolKey`] by hashing `sandbox`, `plugin_configs`, and `hook_configs`
    /// deterministically.
    pub fn new<S: Serialize, P: Serialize, H: Serialize>(
        canonical_workdir: PathBuf,
        trust: TrustDecision,
        sandbox: &S,
        plugin_configs: &P,
        hook_configs: &H,
    ) -> Result<Self> {
        Ok(Self {
            canonical_workdir,
            trust,
            sandbox_hash: hash_serializable(sandbox)?,
            plugin_config_hash: hash_serializable(plugin_configs)?,
            hook_config_hash: hash_serializable(hook_configs)?,
        })
    }
}

/// Computes a deterministic SHA-256 hex digest of a serializable configuration value.
pub fn hash_serializable<T: Serialize>(value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

struct PoolEntry<V> {
    value: Arc<V>,
    ref_count: usize,
    standing_hooks: Arc<AtomicUsize>,
    standing_hooks_generation: Arc<AtomicU64>,
    last_seen_generation: u64,
    idle_since: Option<Instant>,
}

/// Reference-counted pool of workspace-scoped runtime resources with single-flight initialization
/// and idle eviction.
pub struct WorkspacePool<V> {
    entries: Arc<Mutex<HashMap<WorkspacePoolKey, PoolEntry<V>>>>,
    init_locks: Mutex<HashMap<WorkspacePoolKey, Arc<AsyncMutex<()>>>>,
}

impl<V> Default for WorkspacePool<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> WorkspacePool<V> {
    /// Creates an empty [`WorkspacePool`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            init_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Acquires a reference-counted [`WorkspaceLease`] for `key`, initializing a new entry with
    /// `builder` if none exists yet.
    ///
    /// Concurrent callers for the same `key` serialize on a per-key init lock so workspace plugins
    /// are spawned at most once.
    pub async fn acquire<F, Fut>(
        &self,
        key: WorkspacePoolKey,
        builder: F,
    ) -> Result<WorkspaceLease<V>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V>>,
    {
        self.acquire_with_standing_hooks(key, |_| builder()).await
    }

    /// Acquires a reference-counted [`WorkspaceLease`] for `key`, passing the entry's
    /// standing-hooks liveness counter to `builder` when creating a new entry.
    ///
    /// Entries whose standing-hooks counter is greater than zero are retained by
    /// [`Self::drain_idle`] even after all active leases drop.
    pub async fn acquire_with_standing_hooks<F, Fut>(
        &self,
        key: WorkspacePoolKey,
        builder: F,
    ) -> Result<WorkspaceLease<V>>
    where
        F: FnOnce(Arc<AtomicUsize>) -> Fut,
        Fut: Future<Output = Result<V>>,
    {
        if let Some((value, standing_hooks, standing_hooks_generation)) = self.try_checkout(&key) {
            return Ok(WorkspaceLease {
                key,
                value,
                standing_hooks,
                standing_hooks_generation,
                entries: Arc::clone(&self.entries),
            });
        }

        let key_lock = {
            let mut locks = lock_unpoisoned(&self.init_locks);
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _guard = key_lock.lock().await;

        if let Some((value, standing_hooks, standing_hooks_generation)) = self.try_checkout(&key) {
            return Ok(WorkspaceLease {
                key,
                value,
                standing_hooks,
                standing_hooks_generation,
                entries: Arc::clone(&self.entries),
            });
        }

        let standing_hooks = Arc::new(AtomicUsize::new(0));
        let standing_hooks_generation = Arc::new(AtomicU64::new(0));
        let created = Arc::new(builder(Arc::clone(&standing_hooks)).await?);
        {
            let mut entries = lock_unpoisoned(&self.entries);
            entries.insert(
                key.clone(),
                PoolEntry {
                    value: Arc::clone(&created),
                    ref_count: 1,
                    standing_hooks: Arc::clone(&standing_hooks),
                    standing_hooks_generation: Arc::clone(&standing_hooks_generation),
                    last_seen_generation: 0,
                    idle_since: None,
                },
            );
        }

        Ok(WorkspaceLease {
            key,
            value: created,
            standing_hooks,
            standing_hooks_generation,
            entries: Arc::clone(&self.entries),
        })
    }

    fn try_checkout(
        &self,
        key: &WorkspacePoolKey,
    ) -> Option<(Arc<V>, Arc<AtomicUsize>, Arc<AtomicU64>)> {
        let mut entries = lock_unpoisoned(&self.entries);
        let entry = entries.get_mut(key)?;
        entry.ref_count = entry.ref_count.saturating_add(1);
        entry.last_seen_generation = entry.standing_hooks_generation.load(Ordering::Acquire);
        entry.idle_since = None;
        Some((
            Arc::clone(&entry.value),
            Arc::clone(&entry.standing_hooks),
            Arc::clone(&entry.standing_hooks_generation),
        ))
    }

    /// Records a standing-hook lifecycle transition for `key` so an idle entry receives a full
    /// `max_idle` grace period even if the hook started and finished between `drain_idle` ticks.
    pub fn notify_standing_hook_activity(&self, key: &WorkspacePoolKey) {
        let mut entries = lock_unpoisoned(&self.entries);
        if let Some(entry) = entries.get_mut(key) {
            let generation = entry
                .standing_hooks_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            entry.last_seen_generation = generation;
            if entry.standing_hooks.load(Ordering::Acquire) > 0 || entry.ref_count > 0 {
                entry.idle_since = None;
            } else {
                entry.idle_since = Some(Instant::now());
            }
        }
    }

    /// Returns the number of entries currently held in the pool (active + idle).
    pub fn len(&self) -> usize {
        lock_unpoisoned(&self.entries).len()
    }

    /// Returns `true` when the pool contains no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Evicts entries whose reference count and active standing-hooks count are both zero for at
    /// least `max_idle`, returning them so the caller can perform asynchronous shutdown outside
    /// the pool lock.
    pub fn drain_idle(&self, max_idle: Duration) -> Vec<Arc<V>> {
        let now = Instant::now();
        let mut entries = lock_unpoisoned(&self.entries);
        let mut expired_keys = Vec::new();
        for (key, entry) in entries.iter_mut() {
            let generation = entry.standing_hooks_generation.load(Ordering::Acquire);
            if entry.standing_hooks.load(Ordering::Acquire) > 0 {
                entry.last_seen_generation = generation;
                entry.idle_since = None;
                continue;
            }
            if generation != entry.last_seen_generation {
                entry.last_seen_generation = generation;
                entry.idle_since = (entry.ref_count == 0).then_some(now);
                continue;
            }
            if entry.ref_count == 0 {
                let since = *entry.idle_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= max_idle {
                    expired_keys.push(key.clone());
                }
            }
        }
        let mut drained = Vec::with_capacity(expired_keys.len());
        for key in expired_keys {
            if let Some(entry) = entries.remove(&key) {
                drained.push(entry.value);
            }
        }
        drop(entries);
        self.prune_unused_init_locks();
        drained
    }

    /// Removes and returns all entries from the pool for graceful daemon shutdown.
    pub fn drain_all(&self) -> Vec<Arc<V>> {
        let drained = {
            let mut entries = lock_unpoisoned(&self.entries);
            entries.drain().map(|(_, entry)| entry.value).collect()
        };
        self.prune_unused_init_locks();
        drained
    }

    fn prune_unused_init_locks(&self) {
        let mut init_locks = lock_unpoisoned(&self.init_locks);
        init_locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
}

/// Reference-counted lease keeping a workspace pool entry active until dropped.
pub struct WorkspaceLease<V> {
    key: WorkspacePoolKey,
    value: Arc<V>,
    standing_hooks: Arc<AtomicUsize>,
    standing_hooks_generation: Arc<AtomicU64>,
    entries: Arc<Mutex<HashMap<WorkspacePoolKey, PoolEntry<V>>>>,
}

impl<V> WorkspaceLease<V> {
    /// Returns a reference to the leased workspace resource.
    pub fn get(&self) -> &V {
        &self.value
    }

    /// Returns a cloned [`Arc`] to the leased workspace resource.
    pub fn arc(&self) -> Arc<V> {
        Arc::clone(&self.value)
    }

    /// Returns the standing-hooks liveness counter associated with this pooled workspace entry.
    pub fn standing_hooks(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.standing_hooks)
    }

    /// Returns the standing-hooks activity generation counter for this pooled workspace entry.
    ///
    /// Bumping this counter when a standing hook starts or finishes ensures [`WorkspacePool::drain_idle`]
    /// grants a full `max_idle` grace period even if the hook completes between drain ticks.
    pub fn standing_hooks_generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.standing_hooks_generation)
    }
}

impl<V> Drop for WorkspaceLease<V> {
    fn drop(&mut self) {
        let mut entries = lock_unpoisoned(&self.entries);
        if let Some(entry) = entries.get_mut(&self.key)
            && Arc::ptr_eq(&entry.value, &self.value)
        {
            entry.ref_count = entry.ref_count.saturating_sub(1);
            entry.last_seen_generation = entry.standing_hooks_generation.load(Ordering::Acquire);
            if entry.ref_count == 0 && entry.standing_hooks.load(Ordering::Acquire) == 0 {
                entry.idle_since = Some(Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::anyhow;
    use ox_core::trust::TrustDecision;
    use tokio::sync::Notify;

    use super::{WorkspacePool, WorkspacePoolKey};

    #[tokio::test]
    async fn workspace_pool_reuses_matching_keys_and_isolates_distinct_keys() {
        let pool: WorkspacePool<usize> = WorkspacePool::new();
        let builds = AtomicUsize::new(0);

        let key_a = WorkspacePoolKey::new(
            PathBuf::from("/workspace/a"),
            TrustDecision::Allowed,
            &"sandbox-v1",
            &"plugins-v1",
            &"hooks-v1",
        )
        .expect("key_a");
        let key_untrusted = WorkspacePoolKey::new(
            PathBuf::from("/workspace/a"),
            TrustDecision::Untrusted,
            &"sandbox-v1",
            &"plugins-v1",
            &"hooks-v1",
        )
        .expect("key_untrusted");
        let key_sandbox_v2 = WorkspacePoolKey::new(
            PathBuf::from("/workspace/a"),
            TrustDecision::Allowed,
            &"sandbox-v2",
            &"plugins-v1",
            &"hooks-v1",
        )
        .expect("key_sandbox_v2");
        let key_hooks_v2 = WorkspacePoolKey::new(
            PathBuf::from("/workspace/a"),
            TrustDecision::Allowed,
            &"sandbox-v1",
            &"plugins-v1",
            &"hooks-v2",
        )
        .expect("key_hooks_v2");
        assert_ne!(key_a, key_hooks_v2);

        let lease1 = pool
            .acquire(key_a.clone(), || async {
                Ok(builds.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .await
            .expect("lease1");
        let lease2 = pool
            .acquire(key_a.clone(), || async {
                Ok(builds.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .await
            .expect("lease2");
        assert_eq!(*lease1.get(), 1);
        assert_eq!(*lease2.get(), 1);
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        let lease_untrusted = pool
            .acquire(key_untrusted, || async {
                Ok(builds.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .await
            .expect("lease_untrusted");
        let lease_sandbox = pool
            .acquire(key_sandbox_v2, || async {
                Ok(builds.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .await
            .expect("lease_sandbox");
        assert_eq!(*lease_untrusted.get(), 2);
        assert_eq!(*lease_sandbox.get(), 3);
        assert_eq!(pool.len(), 3);

        assert_eq!(pool.drain_idle(Duration::ZERO).len(), 0);
        drop(lease1);
        assert_eq!(pool.drain_idle(Duration::ZERO).len(), 0);
        drop(lease2);
        let evicted = pool.drain_idle(Duration::ZERO);
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 1);
        assert_eq!(pool.len(), 2);
    }

    #[tokio::test]
    async fn workspace_pool_serializes_concurrent_init_and_retries_after_failure() {
        let pool = Arc::new(WorkspacePool::<usize>::new());
        let key = WorkspacePoolKey::new(
            PathBuf::from("/workspace/concurrent"),
            TrustDecision::Allowed,
            &"s",
            &"p",
            &"h",
        )
        .expect("key");

        // Concurrent callers for the same key run the builder at most once.
        let builds = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let t1 = tokio::spawn({
            let pool = Arc::clone(&pool);
            let key = key.clone();
            let builds = Arc::clone(&builds);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            async move {
                pool.acquire(key, move || async move {
                    let id = builds.fetch_add(1, Ordering::AcqRel) + 1;
                    entered.notify_one();
                    release.notified().await;
                    Ok(id)
                })
                .await
            }
        });

        entered.notified().await;

        let t2 = tokio::spawn({
            let pool = Arc::clone(&pool);
            let key = key.clone();
            let builds = Arc::clone(&builds);
            async move {
                pool.acquire(key, move || async move {
                    Ok(builds.fetch_add(1, Ordering::AcqRel) + 1)
                })
                .await
            }
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let l1 = t1.await.expect("join t1").expect("lease 1");
        let l2 = t2.await.expect("join t2").expect("lease 2");
        assert_eq!(*l1.get(), 1);
        assert_eq!(*l2.get(), 1);
        assert_eq!(builds.load(Ordering::Acquire), 1);

        // Failed initialization must not poison the key, so retrying acquire succeeds.
        let retry_key = WorkspacePoolKey::new(
            PathBuf::from("/workspace/retry"),
            TrustDecision::Untrusted,
            &"s",
            &"p",
            &"h",
        )
        .expect("retry_key");
        let err = pool
            .acquire(retry_key.clone(), || async {
                Err(anyhow!("transient init error"))
            })
            .await
            .err()
            .expect("first acquire fails");
        assert!(err.to_string().contains("transient init error"));

        let recovered = pool
            .acquire(retry_key, || async { Ok(99) })
            .await
            .expect("retry succeeds");
        assert_eq!(*recovered.get(), 99);
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_pool_drain_all_ignores_stale_lease_drop_and_respects_nonzero_max_idle() {
        let pool: WorkspacePool<usize> = WorkspacePool::new();
        let key = WorkspacePoolKey::new(
            PathBuf::from("/workspace/idle"),
            TrustDecision::Allowed,
            &"s",
            &"p",
            &"h",
        )
        .expect("key");

        // 1. Stale lease dropped after drain_all() must not decrement a newer replacement entry.
        let stale_lease = pool
            .acquire(key.clone(), || async { Ok(1) })
            .await
            .expect("l1");
        let drained = pool.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(*drained[0], 1);
        assert!(pool.is_empty());

        let fresh_lease = pool
            .acquire(key.clone(), || async { Ok(2) })
            .await
            .expect("l2");
        drop(stale_lease);
        assert_eq!(
            pool.drain_idle(Duration::ZERO).len(),
            0,
            "dropping stale lease must not mark fresh replacement entry idle"
        );

        // 2. Non-zero max_idle retains idle entries until the TTL elapses.
        drop(fresh_lease);
        assert_eq!(pool.drain_idle(Duration::from_secs(60)).len(), 0);
        assert_eq!(pool.len(), 1);

        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(pool.drain_idle(Duration::from_secs(60)).len(), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        let evicted = pool.drain_idle(Duration::from_secs(60));
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 2);
        assert!(pool.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_pool_drain_idle_retains_entries_with_active_standing_hooks() {
        let pool: WorkspacePool<usize> = WorkspacePool::new();
        let key = WorkspacePoolKey::new(
            PathBuf::from("/workspace/standing"),
            TrustDecision::Allowed,
            &"s",
            &"p",
            &"h",
        )
        .expect("key");

        let lease = pool
            .acquire_with_standing_hooks(key, |counter| async move {
                counter.store(1, Ordering::Release);
                Ok(42)
            })
            .await
            .expect("acquire");
        let standing_counter = lease.standing_hooks();
        assert_eq!(standing_counter.load(Ordering::Acquire), 1);

        drop(lease);
        tokio::time::advance(Duration::from_secs(120)).await;
        assert_eq!(
            pool.drain_idle(Duration::from_secs(60)).len(),
            0,
            "workspace with active standing hooks must not be evicted"
        );
        assert_eq!(pool.len(), 1);

        standing_counter.store(0, Ordering::Release);
        assert_eq!(
            pool.drain_idle(Duration::from_secs(60)).len(),
            0,
            "workspace should receive a full idle grace period after standing hooks drop to zero"
        );

        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(pool.drain_idle(Duration::from_secs(60)).len(), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        let evicted = pool.drain_idle(Duration::from_secs(60));
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 42);
        assert!(pool.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_pool_standing_hook_between_drain_ticks_resets_idle_grace() {
        let pool: WorkspacePool<usize> = WorkspacePool::new();
        let key = WorkspacePoolKey::new(
            PathBuf::from("/workspace/between-ticks"),
            TrustDecision::Allowed,
            &"s",
            &"p",
            &"h",
        )
        .expect("key");

        let lease = pool
            .acquire_with_standing_hooks(key.clone(), |_| async { Ok(7) })
            .await
            .expect("acquire");
        let standing = lease.standing_hooks();
        let generation = lease.standing_hooks_generation();
        drop(lease);

        // Advance near max_idle, then run a standing hook that starts and ends before drain_idle.
        tokio::time::advance(Duration::from_secs(50)).await;
        standing.fetch_add(1, Ordering::AcqRel);
        generation.fetch_add(1, Ordering::AcqRel);
        tokio::time::advance(Duration::from_secs(15)).await;
        standing.fetch_sub(1, Ordering::AcqRel);
        generation.fetch_add(1, Ordering::AcqRel);

        // Total time since lease drop is 65s >= 60s, but the standing-hook transition must grant
        // a full new 60s grace period rather than evicting immediately.
        assert_eq!(pool.drain_idle(Duration::from_secs(60)).len(), 0);
        assert_eq!(pool.len(), 1);

        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(pool.drain_idle(Duration::from_secs(60)).len(), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        let evicted = pool.drain_idle(Duration::from_secs(60));
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 7);
        assert!(pool.is_empty());
    }
}
