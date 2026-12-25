//! Generic async single-flight deduplication backed by `tokio::sync::watch`.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;

use tokio::sync::{Mutex, watch};

/// Coalesces concurrent async refreshes keyed by `K` so only one background task runs per key.
#[derive(Debug)]
pub(crate) struct SingleFlight<K, V> {
    in_flight: Arc<Mutex<HashMap<K, watch::Receiver<Option<V>>>>>,
}

impl<K, V> Clone for SingleFlight<K, V> {
    fn clone(&self) -> Self {
        Self {
            in_flight: Arc::clone(&self.in_flight),
        }
    }
}

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> SingleFlight<K, V> {
    pub(crate) fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Returns a receiver for an already-running refresh for `key`, or spawns `task` to compute
    /// and broadcast the result to all waiters.
    pub(crate) async fn start_or_join<F>(&self, key: K, task: F) -> watch::Receiver<Option<V>>
    where
        F: Future<Output = V> + Send + 'static,
    {
        let mut guard = self.in_flight.lock().await;
        if let Some(existing) = guard.get(&key) {
            return existing.clone();
        }

        let (tx, rx) = watch::channel(None);
        guard.insert(key.clone(), rx.clone());
        drop(guard);

        let in_flight = Arc::clone(&self.in_flight);
        tokio::spawn(async move {
            let value = task.await;
            {
                let mut guard = in_flight.lock().await;
                _ = guard.remove(&key);
            }
            _ = tx.send(Some(value));
        });

        rx
    }

    /// Waits until all currently spawned refreshes have completed and cleared from the map.
    #[cfg(test)]
    pub(crate) async fn wait_idle(&self) {
        loop {
            let receivers: Vec<watch::Receiver<Option<V>>> = {
                let guard = self.in_flight.lock().await;
                guard.values().cloned().collect()
            };
            if receivers.is_empty() {
                break;
            }
            for mut rx in receivers {
                _ = rx.wait_for(Option::is_some).await;
            }
        }
    }
}
