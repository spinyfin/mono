//! Cancellation-safe async coalescing for concurrent in-flight requests.
//!
//! Unlike the blocking [`crate::SingleFlight`], the leading future owns the
//! async transport: dropping or cancelling the leader removes its entry and
//! wakes every waiter so they can retry instead of hanging. Completed values
//! are never cached.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;

use tokio::sync::watch;

#[derive(Clone)]
enum Outcome<V> {
    Pending,
    Completed(V),
    Cancelled,
}

/// Coalesces concurrent async operations sharing the same key.
pub struct AsyncFlights<K, V> {
    entries: Mutex<HashMap<K, watch::Receiver<Outcome<V>>>>,
}

impl<K, V> Default for AsyncFlights<K, V> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

struct Guard<'a, K: Eq + Hash, V: Clone> {
    flights: &'a AsyncFlights<K, V>,
    key: K,
    tx: watch::Sender<Outcome<V>>,
    completed: bool,
}

impl<K: Eq + Hash, V: Clone> Guard<'_, K, V> {
    fn complete(mut self, value: V) -> V {
        self.flights
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        let _ = self.tx.send(Outcome::Completed(value.clone()));
        self.completed = true;
        value
    }
}

impl<K: Eq + Hash, V: Clone> Drop for Guard<'_, K, V> {
    fn drop(&mut self) {
        if !self.completed {
            self.flights
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
            let _ = self.tx.send(Outcome::Cancelled);
        }
    }
}

impl<K: Clone + Eq + Hash, V: Clone> AsyncFlights<K, V> {
    /// Run `fetch` once for concurrent callers sharing `key`.
    ///
    /// Waiters receive the leader's result (including errors) when the leader
    /// completes. If the leader is dropped before completing, the entry is
    /// removed and waiters retry, electing a new leader.
    pub async fn run<F, Fut>(&self, key: K, mut fetch: F) -> V
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = V>,
    {
        loop {
            let (mut rx, leader) = {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                match entries.get(&key) {
                    Some(rx) => (rx.clone(), None),
                    None => {
                        let (tx, rx) = watch::channel(Outcome::Pending);
                        entries.insert(key.clone(), rx.clone());
                        (
                            rx,
                            Some(Guard {
                                flights: self,
                                key: key.clone(),
                                tx,
                                completed: false,
                            }),
                        )
                    }
                }
            };
            if let Some(guard) = leader {
                return guard.complete(fetch().await);
            }
            let outcome = rx
                .wait_for(|state| !matches!(state, Outcome::Pending))
                .await
                .map(|state| state.clone())
                .unwrap_or(Outcome::Cancelled);
            if let Outcome::Completed(value) = outcome {
                return value;
            }
        }
    }

    /// Number of currently active in-flight keys.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn coalesces_and_delivers_error_to_waiters() {
        let flights = Arc::new(AsyncFlights::<&'static str, Result<usize, &'static str>>::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let f1 = flights.clone();
        let c1 = calls.clone();
        let s1 = started.clone();
        let r1 = release.clone();
        let owner = tokio::spawn(async move {
            f1.run("k", || {
                let c = c1.clone();
                let s = s1.clone();
                let r = r1.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    s.notify_one();
                    r.notified().await;
                    Err("boom")
                }
            })
            .await
        });

        started.notified().await;

        let f2 = flights.clone();
        let c2 = calls.clone();
        let waiter = tokio::spawn(async move {
            f2.run("k", || {
                let c = c2.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(99)
                }
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        assert_eq!(owner.await.unwrap(), Err("boom"));
        assert_eq!(waiter.await.unwrap(), Err("boom"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(flights.len(), 0);
    }

    #[tokio::test]
    async fn dropped_owner_wakes_waiter_to_retry() {
        let flights = Arc::new(AsyncFlights::<&'static str, usize>::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let never = Arc::new(Notify::new());

        let f1 = flights.clone();
        let c1 = calls.clone();
        let s1 = started.clone();
        let n1 = never.clone();
        let owner = tokio::spawn(async move {
            f1.run("k", || {
                let c = c1.clone();
                let s = s1.clone();
                let n = n1.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    s.notify_one();
                    n.notified().await;
                    1
                }
            })
            .await
        });

        started.notified().await;

        let f2 = flights.clone();
        let c2 = calls.clone();
        let waiter = tokio::spawn(async move {
            f2.run("k", || {
                let c = c2.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    42
                }
            })
            .await
        });

        tokio::task::yield_now().await;
        owner.abort();
        let _ = owner.await;

        assert_eq!(waiter.await.unwrap(), 42);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(flights.len(), 0);
    }
}
