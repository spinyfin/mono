//! Bound on how many workers may be starting at once.
//!
//! A start runs from the slot claim until the runner reports the worker up:
//! workspace lease, checkout preparation, pane creation and the driver's own
//! start confirmation. Those confirmations have fixed deadlines, and launching
//! dozens of agent CLIs together makes each of them slow enough to miss one.
//! Queue drains take a permit before claiming a slot. Explicit launches keep
//! their admission and slot claims while waiting, and record the startup wait
//! reason until a permit becomes available.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_protocol::DispatchPool;
use tokio::time::Instant;

use super::ExecutionCoordinator;

/// Workers that may be starting at once.
pub const MAX_CONCURRENT_WORKER_STARTS: usize = 8;
/// Startup positions reserved for non-main pools.
pub const RESERVED_NON_MAIN_STARTS: usize = 2;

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
    next_token: u64,
    waiters: VecDeque<Waiter>,
}

struct Waiter {
    token: u64,
    pool: DispatchPool,
}

impl State {
    fn has_room(&self, max: usize, pool: DispatchPool) -> bool {
        self.held.len() < max
            && (pool != DispatchPool::Main
                || self
                    .held
                    .values()
                    .filter(|held| held.pool == DispatchPool::Main)
                    .count()
                    < max.saturating_sub(RESERVED_NON_MAIN_STARTS).max(1))
    }
}

struct Held {
    /// Distinguishes successive permits for the same execution, so a stale
    /// guard dropping late cannot free a newer start's permit.
    token: u64,
    since: Instant,
    pool: DispatchPool,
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

/// FIFO registration for an explicit launch. Dropping it cancels the wait.
pub(super) struct StartWaiter {
    inner: Arc<Inner>,
    token: u64,
    coordinator: Option<Arc<ExecutionCoordinator>>,
}

impl StartWaiter {
    pub(super) fn with_kick(mut self, coordinator: Arc<ExecutionCoordinator>) -> Self {
        self.coordinator = Some(coordinator);
        self
    }
}

impl Drop for StartWaiter {
    fn drop(&mut self) {
        self.inner.lock().waiters.retain(|waiter| waiter.token != self.token);
        if let Some(coordinator) = &self.coordinator {
            coordinator.kick();
        }
    }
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
    pub(super) fn try_begin(&self, execution_id: &str, pool: DispatchPool) -> Option<StartGuard> {
        self.try_begin_inner(execution_id, pool, None)
    }

    pub(super) fn register_explicit(&self, pool: DispatchPool) -> StartWaiter {
        let mut state = self.inner.lock();
        state.next_token += 1;
        let token = state.next_token;
        state.waiters.push_back(Waiter { token, pool });
        StartWaiter {
            inner: Arc::clone(&self.inner),
            token,
            coordinator: None,
        }
    }

    pub(super) fn try_begin_explicit(
        &self,
        execution_id: &str,
        pool: DispatchPool,
        waiter: &StartWaiter,
    ) -> Option<StartGuard> {
        self.try_begin_inner(execution_id, pool, Some(waiter.token))
    }

    fn try_begin_inner(&self, execution_id: &str, pool: DispatchPool, waiter_token: Option<u64>) -> Option<StartGuard> {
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
        // Main waiters at their pool bound must not block reserved positions.
        let first_eligible = state
            .waiters
            .iter()
            .find(|waiter| state.has_room(self.inner.max, waiter.pool))
            .map(|waiter| waiter.token);
        if !state.has_room(self.inner.max, pool) || first_eligible.is_some_and(|token| Some(token) != waiter_token) {
            state.denied = true;
            return None;
        }
        if let Some(token) = waiter_token {
            state.waiters.retain(|waiter| waiter.token != token);
        }
        state.next_token += 1;
        let token = state.next_token;
        state.held.insert(
            execution_id.to_owned(),
            Held {
                token,
                since: now,
                pool,
            },
        );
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
    async fn explicit_waiters_take_the_next_permit_before_a_ready_backlog() {
        let pacer = StartPacer::new(2, HOLD);
        let first = pacer.try_begin("starting-a", DispatchPool::Review).unwrap();
        let _second = pacer.try_begin("starting-b", DispatchPool::Review).unwrap();
        let explicit = pacer.register_explicit(DispatchPool::Review);
        let later = pacer.register_explicit(DispatchPool::Review);
        assert!(
            pacer
                .try_begin_explicit("explicit", DispatchPool::Review, &explicit)
                .is_none()
        );
        drop(first);
        // A drain can run immediately on release, ahead of the launch's next poll.
        for id in ["ready-a", "ready-b", "ready-c"] {
            assert!(pacer.try_begin(id, DispatchPool::Review).is_none());
        }
        assert!(
            pacer
                .try_begin_explicit("later", DispatchPool::Review, &later)
                .is_none()
        );
        let _start = pacer
            .try_begin_explicit("explicit", DispatchPool::Review, &explicit)
            .unwrap();
    }

    #[tokio::test]
    async fn cancelling_an_explicit_waiter_unblocks_the_next_launch_and_drain() {
        let pacer = StartPacer::new(1, HOLD);
        let starting = pacer.try_begin("starting", DispatchPool::Review).unwrap();
        let cancelled = pacer.register_explicit(DispatchPool::Review);
        let next = pacer.register_explicit(DispatchPool::Review);
        drop(starting);
        assert!(pacer.try_begin_explicit("next", DispatchPool::Review, &next).is_none());
        drop(cancelled);
        let start = pacer.try_begin_explicit("next", DispatchPool::Review, &next).unwrap();
        drop(next);
        drop(start);
        let cancelled = pacer.register_explicit(DispatchPool::Review);
        assert!(pacer.try_begin("ready", DispatchPool::Review).is_none());
        drop(cancelled);
        assert!(pacer.try_begin("ready", DispatchPool::Review).is_some());
    }

    #[tokio::test]
    async fn an_ineligible_main_waiter_leaves_reserved_capacity_available() {
        let pacer = StartPacer::new(MAX_CONCURRENT_WORKER_STARTS, HOLD);
        let _main: Vec<_> = (0..MAX_CONCURRENT_WORKER_STARTS - RESERVED_NON_MAIN_STARTS)
            .map(|i| pacer.try_begin(&format!("main-{i}"), DispatchPool::Main).unwrap())
            .collect();
        let _waiter = pacer.register_explicit(DispatchPool::Main);
        assert!(pacer.try_begin("review", DispatchPool::Review).is_some());
    }

    #[tokio::test]
    async fn main_backlog_leaves_room_for_other_pools() {
        let pacer = StartPacer::new(MAX_CONCURRENT_WORKER_STARTS, HOLD);
        let mut main = Vec::new();
        for i in 0..MAX_CONCURRENT_WORKER_STARTS - RESERVED_NON_MAIN_STARTS {
            main.push(pacer.try_begin(&format!("main-{i}"), DispatchPool::Main).unwrap());
        }
        assert!(pacer.try_begin("main-waiting", DispatchPool::Main).is_none());
        let review = pacer.try_begin("review", DispatchPool::Review).unwrap();
        let _automation = pacer.try_begin("automation", DispatchPool::Automation).unwrap();
        assert!(pacer.try_begin("progression", DispatchPool::Progression).is_none());
        drop(review);
        assert!(pacer.try_begin("progression", DispatchPool::Progression).is_some());
        assert!(pacer.try_begin("main-waiting", DispatchPool::Main).is_none());
        main.pop();
        assert!(pacer.try_begin("main-waiting", DispatchPool::Main).is_some());
    }

    #[tokio::test]
    async fn the_bound_holds_until_a_start_finishes() {
        let pacer = StartPacer::new(2, HOLD);
        let first = pacer.try_begin("a", DispatchPool::Review).expect("first start");
        let _second = pacer.try_begin("b", DispatchPool::Review).expect("second start");
        assert!(pacer.try_begin("c", DispatchPool::Review).is_none());

        drop(first);
        assert!(pacer.try_begin("c", DispatchPool::Review).is_some());
    }

    #[tokio::test]
    async fn release_reports_whether_a_row_was_waiting() {
        let pacer = StartPacer::new(1, HOLD);
        pacer
            .try_begin("a", DispatchPool::Review)
            .expect("first start")
            .detach();
        assert!(!pacer.release("unknown"));
        assert!(pacer.try_begin("b", DispatchPool::Review).is_none());

        assert!(pacer.release("a"), "a row was denied while `a` was starting");
        assert!(!pacer.release("a"), "the permit is already free");
    }

    #[tokio::test]
    async fn a_detached_permit_stays_held_until_released() {
        let pacer = StartPacer::new(1, HOLD);
        pacer
            .try_begin("a", DispatchPool::Review)
            .expect("first start")
            .detach();
        assert!(pacer.try_begin("b", DispatchPool::Review).is_none());
        pacer.release("a");
        assert!(pacer.try_begin("b", DispatchPool::Review).is_some());
    }

    #[tokio::test]
    async fn a_stale_guard_does_not_free_a_newer_start() {
        let pacer = StartPacer::new(1, HOLD);
        let stale = pacer.try_begin("a", DispatchPool::Review).expect("first start");
        pacer.release("a");
        pacer
            .try_begin("a", DispatchPool::Review)
            .expect("second start")
            .detach();

        drop(stale);
        assert!(pacer.try_begin("b", DispatchPool::Review).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_that_never_reports_back_expires() {
        let pacer = StartPacer::new(1, HOLD);
        pacer
            .try_begin("a", DispatchPool::Review)
            .expect("first start")
            .detach();
        tokio::time::advance(HOLD - Duration::from_secs(1)).await;
        assert!(pacer.try_begin("b", DispatchPool::Review).is_none());

        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(pacer.try_begin("b", DispatchPool::Review).is_some());
    }
}
