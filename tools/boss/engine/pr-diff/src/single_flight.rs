//! Cancellation-safe async coalescing shared by diff and contents reads.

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

pub(super) struct Flights<K, V> {
    entries: Mutex<HashMap<K, watch::Receiver<Outcome<V>>>>,
}

impl<K, V> Default for Flights<K, V> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

// The requesting future owns the async transport. Unlike the blocking
// boss_single_flight helper, cancelling a leader must wake its waiters.
struct Guard<'a, K: Eq + Hash, V: Clone> {
    flights: &'a Flights<K, V>,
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

impl<K: Clone + Eq + Hash, V: Clone> Flights<K, V> {
    pub(super) async fn run<F, Fut>(&self, key: K, mut fetch: F) -> V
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
}
