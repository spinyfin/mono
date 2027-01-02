//! Bound on how many workers may be starting at once.
//!
//! A start runs from the slot claim until the runner reports the worker up:
//! workspace lease, checkout preparation, pane creation and the driver's own
//! start confirmation. Those confirmations have fixed deadlines, and launching
//! dozens of agent CLIs together makes each of them slow enough to miss one.
//! The pacer leaves the rest of the queue `ready` until a start finishes. It
//! gates before the slot claim, so a waiting row is not a claimed row that
//! looks stalled.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use super::ExecutionCoordinator;

/// Workers that may be starting at once.
pub const MAX_CONCURRENT_WORKER_STARTS: usize = 8;

/// Longest one start may hold its permit. A start that never reports back must
/// not stop every later one.
pub(super) const MAX_WORKER_START_HOLD: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
struct State {
    /// Execution id -> the permit it holds.
    held: HashMap<String, Held>,
    /// Set when `try_begin` misses at the bound. Cleared by the release that
    /// frees a permit, so the scheduler is only re-kicked when a row waited.
    denied: bool,
    /// When `try_begin` last missed at the bound.
    last_denied: Option<Instant>,
    next_token: u64,
}

struct Held {
    /// Distinguishes successive permits for the same execution, so a stale
    /// guard dropping late cannot free a newer start's permit.
    token: u64,
    since: Instant,
}

struct Inner {
    max: usize,
    max_hold: Duration,
    state: Mutex<State>,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn release(&self, execution_id: &str, token: Option<u64>) -> bool {
        let mut state = self.lock();
        if token.is_some_and(|token| state.held.get(execution_id).is_none_or(|held| held.token != token)) {
            return false;
        }
        if state.held.remove(execution_id).is_none() {
            return false;
        }
        std::mem::take(&mut state.denied)
    }
}

/// Counts the workers that are currently starting.
pub(crate) struct StartPacer {
    inner: Arc<Inner>,
}

/// Holds one start permit. Dropping it frees the permit; [`StartGuard::detach`]
/// leaves the permit to [`StartPacer::release`] instead.
pub(super) struct StartGuard {
    inner: Arc<Inner>,
    execution_id: String,
    token: u64,
    kick: Option<Arc<ExecutionCoordinator>>,
    armed: bool,
}

impl StartPacer {
    pub(super) fn new(max: usize, max_hold: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                max: max.max(1),
                max_hold,
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Take a permit for `execution_id`. `None` means the bound is sat (or the
    /// execution is already starting); the caller must not claim a slot.
    pub(super) fn try_begin(&self, execution_id: &str) -> Option<StartGuard> {
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.held.retain(|held_id, held| {
            let expired = now.duration_since(held.since) >= self.inner.max_hold;
            if expired {
                tracing::warn!(
                    execution_id = %held_id,
                    held_secs = now.duration_since(held.since).as_secs(),
                    "worker start never reported back; freeing its start permit"
                );
            }
            !expired
        });
        if state.held.contains_key(execution_id) {
            return None;
        }
        if state.held.len() >= self.inner.max {
            state.denied = true;
            state.last_denied = Some(now);
            return None;
        }
        state.next_token += 1;
        let token = state.next_token;
        state.held.insert(execution_id.to_owned(), Held { token, since: now });
        Some(StartGuard {
            inner: Arc::clone(&self.inner),
            execution_id: execution_id.to_owned(),
            token,
            kick: None,
            armed: true,
        })
    }

    /// The start of `execution_id` is over, however it ended (a no-op when it
    /// holds no permit). Returns `true` when a row was denied while it was
    /// held, in which case the caller must kick the scheduler.
    pub(super) fn release(&self, execution_id: &str) -> bool {
        self.inner.release(execution_id, None)
    }

    pub(super) fn max(&self) -> usize {
        self.inner.max
    }

    /// `ready` rows are queued on purpose: every permit is taken, or a row was
    /// turned away within `window`. The second covers the gap between one start
    /// finishing and the next drain claiming its permit.
    pub(super) fn is_pacing(&self, window: Duration) -> bool {
        let state = self.inner.lock();
        state.held.len() >= self.inner.max || state.last_denied.is_some_and(|at| at.elapsed() < window)
    }
}

impl StartGuard {
    /// Kick the scheduler when dropping this guard frees a permit a row was
    /// denied. Attached only once the permit backs a claimed slot, so a permit
    /// dropped by the drain cannot re-enter the drain.
    pub(super) fn with_kick(mut self, coordinator: Arc<ExecutionCoordinator>) -> Self {
        self.kick = Some(coordinator);
        self
    }

    /// Keep the permit held past this guard: the spawned run releases it.
    pub(super) fn detach(mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let denied = self.inner.release(&self.execution_id, Some(self.token));
        if denied && let Some(coordinator) = self.kick.take() {
            coordinator.kick();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn the_bound_holds_until_a_start_finishes() {
        let pacer = StartPacer::new(2, HOLD);
        let first = pacer.try_begin("a").expect("first start");
        let _second = pacer.try_begin("b").expect("second start");
        assert!(pacer.try_begin("c").is_none());

        drop(first);
        assert!(pacer.try_begin("c").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn pacing_covers_the_gap_after_a_start_finishes() {
        let pacer = StartPacer::new(1, HOLD);
        let window = Duration::from_secs(10);
        let first = pacer.try_begin("a").expect("first start");
        assert!(pacer.is_pacing(window), "every permit is taken");
        assert!(pacer.try_begin("b").is_none());

        drop(first);
        assert!(pacer.is_pacing(window), "`b` was turned away a moment ago");
        tokio::time::advance(window).await;
        assert!(!pacer.is_pacing(window));
    }

    #[tokio::test]
    async fn release_reports_whether_a_row_was_waiting() {
        let pacer = StartPacer::new(1, HOLD);
        pacer.try_begin("a").expect("first start").detach();
        assert!(!pacer.release("unknown"));
        assert!(pacer.try_begin("b").is_none());

        assert!(pacer.release("a"), "a row was denied while `a` was starting");
        assert!(!pacer.release("a"), "the permit is already free");
    }

    #[tokio::test]
    async fn a_detached_permit_stays_held_until_released() {
        let pacer = StartPacer::new(1, HOLD);
        pacer.try_begin("a").expect("first start").detach();
        assert!(pacer.try_begin("b").is_none());
        pacer.release("a");
        assert!(pacer.try_begin("b").is_some());
    }

    #[tokio::test]
    async fn a_stale_guard_does_not_free_a_newer_start() {
        let pacer = StartPacer::new(1, HOLD);
        let stale = pacer.try_begin("a").expect("first start");
        pacer.release("a");
        pacer.try_begin("a").expect("second start").detach();

        drop(stale);
        assert!(pacer.try_begin("b").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_that_never_reports_back_expires() {
        let pacer = StartPacer::new(1, HOLD);
        pacer.try_begin("a").expect("first start").detach();
        tokio::time::advance(HOLD - Duration::from_secs(1)).await;
        assert!(pacer.try_begin("b").is_none());

        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(pacer.try_begin("b").is_some());
    }
}
