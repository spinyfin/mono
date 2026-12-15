//! A contended synchronous DB mutex must not pin an async runtime worker.
//!
//! On a multithread runtime a contended `acquire` wraps the blocking
//! `Mutex::lock` in `block_in_place`, which hands the worker's core (and its
//! queued tasks, timers and IO) to another thread while this one sleeps.
//! Trade-offs, accepted deliberately:
//!
//! - Each contended caller can cost one extra thread from tokio's blocking
//!   pool (bounded by its `max_blocking_threads` cap, shared with
//!   `spawn_blocking` reads). A pile-up behind a slow holder therefore grows
//!   threads rather than starving the runtime; the slow holder is what the
//!   timing log below exists to name.
//! - `block_in_place` only frees the worker for *other* tasks. Futures
//!   multiplexed inside the same task (`select!`/`join!`) cannot progress
//!   while it waits, so long-running background DB callers belong on
//!   `spawn_blocking` rather than directly in an async task.
//! - The wait itself is unbounded: giving up would turn a slow query into a
//!   spurious failure of a caller that has no retry path. A wait or hold of
//!   at least 100 ms is logged with the caller's location instead.
//!
//! Synchronous callers and current-thread runtimes lock normally. Re-entering
//! a connection held by the same thread is an error, since it cannot progress.
use super::{Connection, Mutex, PooledConnection, Result};
use std::cell::RefCell;
use std::panic::Location;
use std::sync::TryLockError;

thread_local! {
    // MutexGuard is !Send: ownership stays on this thread through Drop. Key
    // the mutex, not WorkDb, so clones share an identity and independent DBs
    // can still be used together. No process-wide lock on the fast path.
    static HELD: RefCell<Vec<(usize, &'static Location<'static>)>> = const { RefCell::new(Vec::new()) };
    static PREMISE_WITHDRAWAL_ENABLED: RefCell<Vec<(usize, bool)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn premise_withdrawal_enabled_on_thread() -> bool {
    PREMISE_WITHDRAWAL_ENABLED.with_borrow(|stack| stack.last().map_or(true, |(_, enabled)| *enabled))
}

struct PremiseWithdrawalScope(usize);

impl PremiseWithdrawalScope {
    fn enter(connection: &Mutex<Connection>, enabled: bool) -> Self {
        let id = mutex_id(connection);
        PREMISE_WITHDRAWAL_ENABLED.with_borrow_mut(|stack| stack.push((id, enabled)));
        Self(id)
    }
}

impl Drop for PremiseWithdrawalScope {
    fn drop(&mut self) {
        PREMISE_WITHDRAWAL_ENABLED.with_borrow_mut(|stack| {
            if let Some(pos) = stack.iter().rposition(|(id, _)| *id == self.0) {
                stack.remove(pos);
            }
        });
    }
}

pub(super) fn mutex_id(connection: &Mutex<Connection>) -> usize {
    std::ptr::from_ref(connection) as usize
}

pub(super) fn held_by_this_thread(id: usize) -> Option<&'static Location<'static>> {
    HELD.with_borrow(|held| held.iter().find(|(key, _)| *key == id).map(|(_, site)| *site))
}

struct ConnectionOwner(usize);

impl ConnectionOwner {
    fn register(connection: &Mutex<Connection>, caller: &'static Location<'static>) -> Self {
        let id = mutex_id(connection);
        HELD.with_borrow_mut(|held| held.push((id, caller)));
        Self(id)
    }
}

impl Drop for ConnectionOwner {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|held| held.retain(|(id, _)| *id != self.0));
    }
}

// Lock acquisition cannot return SQLite errors. Keep this outside the result
// boundary so track_caller forwards the original call site without a closure.
impl super::WorkDb {
    /// Borrow the shared connection. Every call site gets what looks like
    /// its own `Connection` (via `Deref`/`DerefMut`) but is really a mutex
    /// guard over the one connection this `WorkDb` (and every clone of it)
    /// shares — see the docs on `WorkDb::conn`. A function that already
    /// holds a `connect()` guard must drop it (e.g. scope it in a block)
    /// before calling anything that connects again. Re-entry fails with both
    /// call sites rather than waiting on a lock this thread cannot release.
    #[track_caller]
    pub fn connect(&self) -> Result<PooledConnection<'_>> {
        let mut guard = super::connection_wait::acquire(&self.conn, &self.persona_metrics)?;
        guard.bus = Some(self.event_bus.clone());
        let premise_withdrawal = self.feature_flag_enabled(super::PROGRESSION_QUESTION_PREMISE_WITHDRAWAL_FLAG, true);
        guard.premise_withdrawal_scope = Some(PremiseWithdrawalScope::enter(&self.conn, premise_withdrawal));
        Ok(guard)
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(self)"), start_fn(vis = "pub(self)"))]
pub struct ConnectionGuard<'a> {
    owner: Option<ConnectionOwner>,
    guard: Option<std::sync::MutexGuard<'a, Connection>>,
    caller: &'static std::panic::Location<'static>,
    acquired: std::time::Instant,
    waited: std::time::Duration,
    observation: std::rc::Rc<super::db_diagnostics::Observation>,
    connection_id: usize,
    /// Bus on which board events staged during this hold (for example question
    /// withdrawals written by a status write that has no event queue of its
    /// own) are published once the connection is released.
    bus: Option<std::sync::Arc<boss_event_bus::EventBus>>,
    /// Thread-local scope recording whether `progression_question_premise_withdrawal`
    /// is enabled for this `WorkDb` while this connection guard is held.
    premise_withdrawal_scope: Option<PremiseWithdrawalScope>,
}

impl<'a> ConnectionGuard<'a> {
    fn new(
        connection: &Mutex<Connection>,
        guard: std::sync::MutexGuard<'a, Connection>,
        caller: &'static std::panic::Location<'static>,
        waited: std::time::Duration,
        metrics: std::sync::Arc<boss_metrics::Registry>,
    ) -> Self {
        let (connection_id, observation) = super::db_diagnostics::start(&guard, caller, metrics);
        Self::builder()
            .owner(ConnectionOwner::register(connection, caller))
            .connection_id(connection_id)
            .observation(observation)
            .guard(guard)
            .caller(caller)
            .acquired(std::time::Instant::now())
            .waited(waited)
            .build()
    }
}

impl std::ops::Deref for ConnectionGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.guard.as_deref().expect("live connection guard")
    }
}

impl std::ops::DerefMut for ConnectionGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.guard.as_deref_mut().expect("live connection guard")
    }
}

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        if let (Some(bus), Some(conn)) = (self.bus.as_ref(), self.guard.as_deref()) {
            // The guard outlives any transaction opened on it, so a rolled-back
            // write has already discarded its staged rows.
            super::answer_actions::publish_staged_question_withdrawals(conn, bus);
        }
        // Logging must not extend the critical section being measured.
        let query_ms = self.observation.query_time().as_secs_f64() * 1000.0;
        let reads = self
            .guard
            .as_deref()
            .map(|conn| self.observation.finish_reads(conn))
            .unwrap_or_default();
        super::db_diagnostics::finish(self.connection_id);
        drop(self.guard.take());
        drop(self.owner.take());
        super::db_diagnostics::read_volume::record(
            self.caller,
            &self.observation.attribution,
            held,
            &reads,
            super::db_diagnostics::read_volume::Scope::Query,
        );
        if held.max(self.waited) >= std::time::Duration::from_millis(100) {
            tracing::warn!(query_ms, pages_read = reads.pages, verb = %self.observation.attribution.verb, request_id = %self.observation.attribution.request_id, session_id = %self.observation.attribution.session_id, background = %self.observation.attribution.background, wait_ms = self.waited.as_millis() as u64, held_ms = held.as_millis() as u64, caller = %self.caller,
                "work DB connection lock timing");
            super::lock_stats::global().record_timing(self.caller, held);
        }
    }
}

#[track_caller]
pub(super) fn acquire<'a>(
    connection: &'a Mutex<Connection>,
    metrics: &std::sync::Arc<boss_metrics::Registry>,
) -> Result<PooledConnection<'a>> {
    let caller = std::panic::Location::caller();
    let id = mutex_id(connection);
    if let Some(holder) = held_by_this_thread(id) {
        anyhow::bail!(
            "work db connection re-entry at {caller}: this thread already holds it from {holder}; release the connection guard before calling a WorkDb method"
        );
    }
    match connection.try_lock() {
        Ok(guard) => {
            return Ok(ConnectionGuard::new(
                connection,
                guard,
                caller,
                std::time::Duration::ZERO,
                metrics.clone(),
            ));
        }
        Err(TryLockError::Poisoned(_)) => anyhow::bail!("work db connection lock poisoned"),
        Err(TryLockError::WouldBlock) => {}
    }
    let start = std::time::Instant::now();
    let lock = || {
        connection
            .lock()
            .map_err(|_| anyhow::anyhow!("work db connection lock poisoned"))
    };
    // Production uses a multithread runtime. Hand its worker core back before
    // sleeping in std::Mutex so admission, timers and socket IO can progress.
    // Synchronous callers and current-thread test runtimes retain normal locking.
    let guard = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(lock)
        }
        _ => lock(),
    };
    let waited = start.elapsed();
    guard.map(|guard| ConnectionGuard::new(connection, guard, caller, waited, metrics.clone()))
}

#[cfg(test)]
#[path = "connection_reentry_tests.rs"]
mod reentry_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::log_capture;
    use std::sync::Arc;
    use std::time::Duration;

    fn mutex() -> Mutex<Connection> {
        Mutex::new(Connection::open_in_memory().unwrap())
    }

    /// Log lines naming this file as the caller, emitted since `from`.
    fn lines_since(buffer: &log_capture::SharedBuffer, from: usize) -> Vec<String> {
        let log = String::from_utf8_lossy(&buffer.lock()[from..]).into_owned();
        log.lines()
            .filter(|line| line.contains("work DB connection lock timing") && line.contains("connection_wait.rs"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn slow_waits_and_holds_are_logged_with_caller_and_fast_ones_are_not() {
        let buffer = log_capture::install();
        let from = buffer.lock().len();
        let fast = mutex();
        drop(acquire(&fast, &super::super::personas::new_metrics_registry()).unwrap());
        assert!(
            lines_since(&buffer, from).is_empty(),
            "fast uncontended lock must not log"
        );

        let from = buffer.lock().len();
        let held = acquire(&fast, &super::super::personas::new_metrics_registry()).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        drop(held);
        let lines = lines_since(&buffer, from);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("wait_ms=0"), "{}", lines[0]);
        assert!(!lines[0].contains("held_ms=0 "), "{}", lines[0]);

        let from = buffer.lock().len();
        let contended = Arc::new(mutex());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn({
            let contended = contended.clone();
            move || {
                let guard = contended.lock().unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(150));
                drop(guard);
            }
        });
        locked_rx.recv().unwrap();
        drop(acquire(&contended, &super::super::personas::new_metrics_registry()).unwrap());
        holder.join().unwrap();
        let lines = lines_since(&buffer, from);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(!lines[0].contains("wait_ms=0 "), "{}", lines[0]);
    }
}
