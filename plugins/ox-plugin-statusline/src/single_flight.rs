//! Generic async single-flight deduplication backed by `tokio::sync::watch`.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use ox_sys::sync::lock_unpoisoned;
use tokio::sync::watch;

type InFlightMap<K, V> = HashMap<K, FlightWaiter<V>>;

#[derive(Debug, Clone)]
enum FlightState<V> {
    Pending,
    Ready(V),
}

/// Handle for awaiting the outcome of an in-flight deduplicated refresh.
#[derive(Debug, Clone)]
pub(crate) struct FlightWaiter<V> {
    rx: watch::Receiver<FlightState<V>>,
}

impl<V: Clone> FlightWaiter<V> {
    /// Waits for the in-flight task to finish and returns its value, or `None` if it ended before
    /// publishing a result.
    pub(crate) async fn wait(&mut self) -> Option<V> {
        self.rx
            .wait_for(|state| matches!(state, FlightState::Ready(_)))
            .await
            .ok()
            .and_then(|state| match &*state {
                FlightState::Pending => None,
                FlightState::Ready(value) => Some(value.clone()),
            })
    }
}

/// Coalesces concurrent async refreshes keyed by `K` so only one background task runs per key.
#[derive(Debug)]
pub(crate) struct SingleFlight<K, V> {
    in_flight: Arc<Mutex<InFlightMap<K, V>>>,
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
    /// Returns a waiter for an already-running refresh for `key`, or invokes `make_task` to spawn
    /// one background task and broadcast the result to all waiters.
    pub(crate) fn start_or_join<F>(&self, key: K, make_task: impl FnOnce(K) -> F) -> FlightWaiter<V>
    where
        F: Future<Output = V> + Send + 'static,
    {
        let mut guard = lock_unpoisoned(&self.in_flight);
        if let Some(existing) = guard.get(&key) {
            return existing.clone();
        }

        let (tx, rx) = watch::channel(FlightState::Pending);
        let waiter = FlightWaiter { rx };
        guard.insert(key.clone(), waiter.clone());
        drop(guard);

        let task = make_task(key.clone());
        let in_flight = Arc::clone(&self.in_flight);
        tokio::spawn(async move {
            let cleanup = InFlightCleanup {
                in_flight,
                key: Some(key),
            };
            let value = task.await;
            drop(cleanup);
            _ = tx.send(FlightState::Ready(value));
        });

        waiter
    }

    /// Waits until all currently spawned refreshes have completed and cleared from the map.
    #[cfg(test)]
    pub(crate) async fn wait_idle(&self) {
        loop {
            let waiters: Vec<FlightWaiter<V>> = {
                let guard = lock_unpoisoned(&self.in_flight);
                guard.values().cloned().collect()
            };
            if waiters.is_empty() {
                break;
            }
            for mut waiter in waiters {
                _ = waiter.wait().await;
            }
        }
    }
}

struct InFlightCleanup<K: Eq + Hash, V> {
    in_flight: Arc<Mutex<InFlightMap<K, V>>>,
    key: Option<K>,
}

impl<K: Eq + Hash, V> Drop for InFlightCleanup<K, V> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut guard = lock_unpoisoned(&self.in_flight);
            _ = guard.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::SingleFlight;

    #[tokio::test]
    async fn start_or_join_coalesces_concurrent_waiters_and_allows_subsequent_refresh() {
        let flight = SingleFlight::<&'static str, usize>::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let runs_first = Arc::clone(&runs);
        let started_first = Arc::clone(&started);
        let release_first = Arc::clone(&release);
        let mut first = flight.start_or_join("key", move |_| async move {
            let n = runs_first.fetch_add(1, Ordering::SeqCst) + 1;
            started_first.notify_one();
            release_first.notified().await;
            n
        });

        started.notified().await;

        let runs_second = Arc::clone(&runs);
        let mut second = flight.start_or_join("key", move |_| async move {
            runs_second.fetch_add(1, Ordering::SeqCst) + 1
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        release.notify_one();
        let (first_val, second_val) = tokio::join!(first.wait(), second.wait());

        assert_eq!(first_val, Some(1));
        assert_eq!(second_val, Some(1));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let runs_third = Arc::clone(&runs);
        let mut third = flight.start_or_join("key", move |_| async move {
            runs_third.fetch_add(1, Ordering::SeqCst) + 1
        });
        assert_eq!(third.wait().await, Some(2));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn start_or_join_cleans_up_in_flight_entry_when_task_panics() {
        let flight = SingleFlight::<&'static str, &'static str>::new();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let started_task = Arc::clone(&started);
        let release_task = Arc::clone(&release);
        let mut first = flight.start_or_join("key", move |_| async move {
            started_task.notify_one();
            release_task.notified().await;
            panic!("simulated refresh panic");
        });

        started.notified().await;
        let mut second = flight.start_or_join("key", |_| async { "should-not-run" });

        release.notify_one();
        let (first_val, second_val) = tokio::join!(first.wait(), second.wait());

        assert_eq!(first_val, None);
        assert_eq!(second_val, None);

        tokio::time::timeout(Duration::from_secs(2), flight.wait_idle())
            .await
            .expect("panic cleanup should clear in-flight entry");

        let mut retry = flight.start_or_join("key", |_| async { "recovered" });
        assert_eq!(retry.wait().await, Some("recovered"));
    }
}
