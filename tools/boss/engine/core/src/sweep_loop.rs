//! Shared scaffold for the engine's periodic reconciliation sweeps.
//!
//! Most sweep modules in `engine/core` (dead-pid, pool-claim,
//! lost-workspace, terminal-work, orphan, stale-worker, …) hand-roll the
//! identical loop body:
//!
//! ```ignore
//! crate::work::db_diagnostics::spawn(async move {
//!     loop {
//!         let outcome = run_one_pass(...).await;
//!         if outcome.has_activity() {
//!             tracing::info!(...);
//!         }
//!         tokio::time::sleep(interval).await;
//!     }
//! })
//! ```
//!
//! Only the `run_one_pass` argument list and the specific `tracing`
//! fields differ. [`spawn_sweep_loop`] owns the common scaffold; each
//! sweep supplies a `pass_fn` closure that runs one pass and an
//! implementation of [`SweepOutcome`] that decides when a pass is worth
//! logging and what to log.

use std::collections::HashSet;
use std::future::Future;
use std::hash::Hash;
use std::panic::Location;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use boss_engine_callback_registry::{
    CallbackFn, CallbackFuture, CallbackKind, CallbackOutcome, FixtureControl, InvocationRequest, RegistrationSpec,
    Schedule, SchedulingMode,
};
use boss_protocol::WorkExecution;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::DispatchEventSink;
use crate::work::WorkDb;

/// Partition produced by [`confirm_two_pass`]: this pass's candidates split
/// by whether their key was also present on the previous pass.
pub(crate) struct Confirmation<T> {
    /// Candidates whose key appeared on both the previous pass and this one —
    /// confirmed across two consecutive passes, safe to act on.
    pub confirmed: Vec<T>,
    /// Candidates seen for the first time this pass — held one more interval
    /// before any action (the deferred, two-pass half).
    pub pending: Vec<T>,
}

/// Two-pass confirmation bookkeeping shared by the husk-pane and
/// terminal-work sweeps. Both build a set of candidate keys each pass, treat
/// a key absent from the prior `seen` set as pending (deferred one interval),
/// act on a key present in both the prior and current pass, then carry this
/// pass's keys forward as the next pass's `seen`.
///
/// Given the mutable `seen` set (the previous pass's candidate keys) and this
/// pass's `candidates` — each paired with the `K` it is identified by — this
/// partitions the candidates into [`Confirmation::confirmed`] (the key was
/// also in `seen`) and [`Confirmation::pending`] (first seen this pass), and
/// overwrites `seen` in place with this pass's full key set so the next pass
/// can confirm them. `seen` is not mutated mid-scan, so duplicate keys within
/// one pass are classified consistently.
///
/// Per-candidate logging and side effects (retire / reap, dispatch-event
/// emission) stay at the call sites; only this confirm-and-carry-forward
/// bookkeeping is shared. A pass the caller chooses to skip entirely (e.g. a
/// failed candidate lookup) must simply not call this, leaving `seen`
/// untouched so a transient blip does not restart the two-pass wait.
pub(crate) fn confirm_two_pass<K, T>(
    seen: &mut HashSet<K>,
    candidates: impl IntoIterator<Item = (K, T)>,
) -> Confirmation<T>
where
    K: Eq + Hash,
{
    let mut current: HashSet<K> = HashSet::new();
    let mut confirmed = Vec::new();
    let mut pending = Vec::new();

    for (key, item) in candidates {
        if seen.contains(&key) {
            confirmed.push(item);
        } else {
            pending.push(item);
        }
        current.insert(key);
    }

    *seen = current;
    Confirmation { confirmed, pending }
}

/// Look up an execution by id for a periodic sweep, logging a
/// per-sweep `warn` and returning `None` on lookup failure.
///
/// Several sweep/watch modules repeat the identical "look the execution
/// up, and if it's gone log a warning and skip this slot" block; the
/// only per-site difference is the log message. `context` is that
/// complete `warn` message (e.g. `"spawn-ack sweep: failed to look up
/// execution; skipping slot"`). On failure the emitted line preserves
/// the `execution_id` and `?err` fields so log output is unchanged.
///
/// Call sites keep their own skip behaviour via `let ... else`:
///
/// ```ignore
/// let Some(execution) =
///     lookup_execution_or_warn(&work_db, execution_id, "spawn-ack sweep: failed to look up execution; skipping slot")
/// else {
///     continue;
/// };
/// ```
pub(crate) fn lookup_execution_or_warn(work_db: &WorkDb, execution_id: &str, context: &str) -> Option<WorkExecution> {
    match work_db.get_execution(execution_id) {
        Ok(execution) => Some(execution),
        Err(err) => {
            tracing::warn!(execution_id, ?err, "{context}");
            None
        }
    }
}

/// Per-pass result of a periodic sweep. The loop scaffold uses
/// [`has_activity`](SweepOutcome::has_activity) to decide whether the
/// pass did meaningful work and [`log`](SweepOutcome::log) to emit the
/// sweep-specific structured `info` line.
pub(crate) trait SweepOutcome {
    /// Whether this pass did meaningful work worth logging.
    fn has_activity(&self) -> bool;

    /// Emit the sweep-specific structured `info` log line. Called by the
    /// loop scaffold only when [`has_activity`](Self::has_activity)
    /// returned `true`.
    fn log(&self);
}

/// Spawn a tokio task that runs `pass_fn` forever at `interval`, logging
/// each pass that reports activity. Fires immediately on spawn (no
/// initial sleep) so state left behind by a previous engine run is
/// reconciled at boot without waiting for the first interval — the
/// behaviour every sweep relies on.
///
/// The pass is registered in the engine's callback catalog before the timer
/// starts. The timer and the deterministic fixture driver invoke the same
/// [`FixtureControl`], so coverage sees the real callback without a second
/// source-derived inventory.
#[track_caller]
pub(crate) fn spawn_sweep_loop<O, Fut, F>(interval: Duration, pass_fn: F) -> tokio::task::JoinHandle<()>
where
    O: SweepOutcome + Send + 'static,
    Fut: Future<Output = O> + Send + 'static,
    F: FnMut() -> Fut + Send + 'static,
{
    spawn_sweep_loop_at(Location::caller(), interval, pass_fn)
}

#[track_caller]
fn spawn_sweep_loop_at<O, Fut, F>(
    caller: &'static Location<'static>,
    interval: Duration,
    pass_fn: F,
) -> tokio::task::JoinHandle<()>
where
    O: SweepOutcome + Send + 'static,
    Fut: Future<Output = O> + Send + 'static,
    F: FnMut() -> Fut + Send + 'static,
{
    let callback = sweep_callback(pass_fn, |outcome: O| {
        let activity = outcome.has_activity();
        if activity {
            outcome.log();
        }
        CallbackOutcome {
            activity,
            next_interval: None,
            error: None,
        }
    });
    let control = register_sweep_control(caller, Schedule::fixed(interval), callback);
    if fixture_scheduling() {
        drop(control);
        return tokio::spawn(std::future::pending());
    }
    crate::work::db_diagnostics::spawn(async move {
        loop {
            control.invoke_with(InvocationRequest::scheduled(), None).await;
            tokio::time::sleep(interval).await;
        }
    })
}

/// Same sweep contract, with the next interval supplied by each pass.
///
/// The registered callback returns the pass's chosen interval as
/// [`CallbackOutcome::next_interval`], so a fixture driver can invoke one real
/// pass while the production timer keeps its adaptive cadence.
#[track_caller]
pub(crate) fn spawn_adaptive_sweep_loop<O, Fut, F, C, CFut>(pass_fn: F, cadence: C) -> tokio::task::JoinHandle<()>
where
    O: SweepOutcome + Send + 'static,
    Fut: Future<Output = (O, Duration)> + Send + 'static,
    F: FnMut() -> Fut + Send + 'static,
    C: FnMut() -> CFut + Send + 'static,
    CFut: Future<Output = Option<Duration>> + Send,
{
    let caller = Location::caller();
    let callback = sweep_callback(pass_fn, |(outcome, interval): (O, Duration)| {
        let activity = outcome.has_activity();
        if activity {
            outcome.log();
        }
        CallbackOutcome {
            activity,
            next_interval: Some(interval),
            error: None,
        }
    });
    let control = register_sweep_control(caller, Schedule::adaptive(), callback);
    spawn_adaptive_loop(control, cadence)
}

pub(crate) fn fixture_scheduling() -> bool {
    boss_engine_callback_registry::current_registry()
        .is_some_and(|registry| registry.scheduling_mode() == SchedulingMode::Fixture)
}

/// Register a named production callback. The timer loop and the fixture
/// driver both invoke the returned control, so there is no second inventory.
pub(crate) fn register_named_callback<F, Fut>(
    name: &'static str,
    kind: CallbackKind,
    schedule: Schedule,
    pass_fn: F,
) -> FixtureControl
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = CallbackOutcome> + Send + 'static,
{
    let callback = sweep_callback(pass_fn, |outcome| outcome);
    let spec = RegistrationSpec::new(name, kind, schedule);
    if let Some(registry) = boss_engine_callback_registry::current_registry() {
        registry.register_callback(spec, callback).fixture_control()
    } else {
        FixtureControl::standalone(spec, callback)
    }
}

/// When the catalog is in fixture mode, return a parked handle so the
/// caller can skip boot and timer invocations while keeping the registration.
pub(crate) fn pending_if_fixture() -> Option<tokio::task::JoinHandle<()>> {
    fixture_scheduling().then(|| tokio::spawn(std::future::pending()))
}

/// Register a named fixed-interval callback and spawn its production timer.
///
/// Fixture mode keeps the invokable registration and parks the timer, including
/// the boot pass. `initial_delay` is slept once before the first invoke.
#[track_caller]
pub(crate) fn spawn_named_fixed_loop<F, Fut>(
    name: &'static str,
    interval: Duration,
    initial_delay: Duration,
    pass_fn: F,
) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = CallbackOutcome> + Send + 'static,
{
    let control = register_named_callback(
        name,
        CallbackKind::Sweep,
        Schedule::Fixed {
            interval,
            initial_delay,
        },
        pass_fn,
    );
    if let Some(handle) = pending_if_fixture() {
        drop(control);
        return handle;
    }
    crate::work::db_diagnostics::spawn(async move {
        if !initial_delay.is_zero() {
            tokio::time::sleep(initial_delay).await;
        }
        loop {
            control.invoke_with(InvocationRequest::scheduled(), None).await;
            tokio::time::sleep(interval).await;
        }
    })
}

fn sweep_callback<T, F, Fut, P>(pass_fn: F, project: P) -> Arc<CallbackFn>
where
    T: Send + 'static,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
    P: Fn(T) -> CallbackOutcome + Send + Sync + 'static,
{
    let pass_fn = Arc::new(tokio::sync::Mutex::new(pass_fn));
    let project = Arc::new(project);
    Arc::new(move |_request: InvocationRequest| {
        let pass_fn = Arc::clone(&pass_fn);
        let project = Arc::clone(&project);
        Box::pin(async move {
            let mut pass_fn = pass_fn.lock().await;
            let output = pass_fn().await;
            project(output)
        }) as CallbackFuture
    })
}

fn register_sweep_control(
    caller: &'static Location<'static>,
    schedule: Schedule,
    callback: Arc<CallbackFn>,
) -> FixtureControl {
    let spec = RegistrationSpec::for_caller(caller, CallbackKind::Sweep, schedule);
    if let Some(registry) = boss_engine_callback_registry::current_registry() {
        registry.register_callback(spec, callback).fixture_control()
    } else {
        FixtureControl::standalone(spec, callback)
    }
}

#[track_caller]
fn spawn_adaptive_loop<C, CFut>(control: FixtureControl, cadence: C) -> tokio::task::JoinHandle<()>
where
    C: FnMut() -> CFut + Send + 'static,
    CFut: Future<Output = Option<Duration>> + Send,
{
    if fixture_scheduling() {
        drop((control, cadence));
        return tokio::spawn(std::future::pending());
    }
    let mut cadence = cadence;
    crate::work::db_diagnostics::spawn(async move {
        loop {
            let completion = control.invoke_with(InvocationRequest::scheduled(), None).await;
            let interval = completion.outcome.next_interval.unwrap_or(Duration::from_secs(1));
            wait_for_cadence(interval, &mut cadence).await;
        }
    })
}

/// Re-read cadence at most once a minute, without running a nomination pass.
/// Deadlines remain relative to the last pass, including after a cadence change.
async fn wait_for_cadence<C, Fut>(mut interval: Duration, cadence: &mut C)
where
    C: FnMut() -> Fut,
    Fut: Future<Output = Option<Duration>>,
{
    let started = tokio::time::Instant::now();
    loop {
        let deadline = started + interval;
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + Duration::from_secs(60))).await;
        if let Some(current) = cadence().await {
            interval = current.max(Duration::from_secs(1));
        }
    }
}

/// The future a [`spawn_work_sweep_loop`] pass returns. Boxed because the
/// pass borrows the `&WorkDb` / `&dyn DispatchEventSink` the helper hands
/// it, and a higher-ranked closure cannot name that borrow's lifetime in a
/// generic future parameter. Costs one allocation per pass — once per
/// sweep interval, against a pass that hits the DB.
type SweepPassFuture<'a, O> = Pin<Box<dyn Future<Output = O> + Send + 'a>>;

/// Spawn a sweep loop over the engine's three standard sweep collaborators.
///
/// The `work_db` / `coordinator` / `dispatch_events` sweeps (dead-pane,
/// dispatch-failure recovery, PR-review recovery) all captured the
/// same `Arc` triple and re-cloned it per pass by hand. This owns that
/// capture: it clones the triple each pass and hands `pass_fn` the exact
/// shape `run_one_pass` already takes, so a call site is just
/// `Box::pin(run_one_pass(work_db, coordinator, dispatch_events))`.
///
/// `coordinator` arrives as an owned `Arc` because the kick path needs
/// `Arc<ExecutionCoordinator>`; the other two are borrows for the pass's
/// duration. A sweep needing extra per-pass collaborators (a PR-state
/// checker, a reaper) drops down to [`spawn_sweep_loop`] and closes over
/// them at the call site rather than widening this signature — that is why
/// the orphan sweep is not on this list: it needs a fourth collaborator
/// (`LiveWorkerConvergence`) to hand a live-worker contradiction to.
///
/// Inherits [`spawn_sweep_loop`]'s fire-immediately-on-spawn contract.
#[track_caller]
pub(crate) fn spawn_work_sweep_loop<O, F>(
    work_db: Arc<WorkDb>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    interval: Duration,
    pass_fn: F,
) -> tokio::task::JoinHandle<()>
where
    O: SweepOutcome + Send + 'static,
    F: for<'a> Fn(&'a WorkDb, Arc<ExecutionCoordinator>, &'a dyn DispatchEventSink) -> SweepPassFuture<'a, O>
        + Send
        + Sync
        + 'static,
{
    let caller = Location::caller();
    let pass_fn = Arc::new(pass_fn);
    spawn_sweep_loop_at(caller, interval, move || {
        let work_db = Arc::clone(&work_db);
        let coordinator = Arc::clone(&coordinator);
        let dispatch_events = Arc::clone(&dispatch_events);
        let pass_fn = Arc::clone(&pass_fn);
        async move { pass_fn(work_db.as_ref(), coordinator, dispatch_events.as_ref()).await }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Fake [`SweepOutcome`] that records how many times `log()` was
    /// invoked and reports a caller-supplied `has_activity` verdict.
    struct FakeOutcome {
        has_activity: bool,
        log_calls: Arc<AtomicUsize>,
    }

    impl SweepOutcome for FakeOutcome {
        fn has_activity(&self) -> bool {
            self.has_activity
        }

        fn log(&self) {
            self.log_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Hand control back to the runtime enough times for the spawned
    /// sweep task to be polled to its next `sleep(...).await` park point.
    /// The sweep future is always immediately ready, so a single poll
    /// completes a pass; we yield a few times purely for robustness and
    /// it consumes no virtual time, keeping the tests deterministic.
    async fn settle() {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
    }

    // (1) The boot-time reconciliation contract: `pass_fn` must fire once
    // immediately on spawn, before any interval has elapsed. We never
    // advance virtual time here, so the only way the counter can reach 1
    // is the loop running a pass before its first `sleep`.
    #[tokio::test(start_paused = true)]
    async fn fires_immediately_on_spawn_without_initial_sleep() {
        let passes = Arc::new(AtomicUsize::new(0));
        let log_calls = Arc::new(AtomicUsize::new(0));

        let passes_c = passes.clone();
        let log_c = log_calls.clone();
        let handle = spawn_sweep_loop(Duration::from_secs(60), move || {
            passes_c.fetch_add(1, Ordering::SeqCst);
            let log_c = log_c.clone();
            async move {
                FakeOutcome {
                    has_activity: false,
                    log_calls: log_c,
                }
            }
        });

        settle().await;

        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "pass_fn must fire exactly once immediately on spawn, without waiting for the interval",
        );

        handle.abort();
    }

    // (2) After each interval elapses, `pass_fn` fires again — once per
    // interval, forever. We drive virtual time forward by exactly one
    // interval at a time and check the pass count ticks up by one.
    #[tokio::test(start_paused = true)]
    async fn fires_once_per_interval_after_the_first() {
        let interval = Duration::from_secs(60);
        let passes = Arc::new(AtomicUsize::new(0));
        let log_calls = Arc::new(AtomicUsize::new(0));

        let passes_c = passes.clone();
        let log_c = log_calls.clone();
        let handle = spawn_sweep_loop(interval, move || {
            passes_c.fetch_add(1, Ordering::SeqCst);
            let log_c = log_c.clone();
            async move {
                FakeOutcome {
                    has_activity: false,
                    log_calls: log_c,
                }
            }
        });

        // Boot pass.
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 1, "boot pass");

        // Not yet due: advancing less than a full interval must not fire
        // another pass.
        tokio::time::advance(interval / 2).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "no pass before a full interval has elapsed",
        );

        // Completing the first interval fires the second pass.
        tokio::time::advance(interval / 2).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 2, "pass after first interval");

        // And it keeps firing once per interval.
        tokio::time::advance(interval).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 3, "pass after second interval");

        tokio::time::advance(interval).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 4, "pass after third interval");

        handle.abort();
    }

    // ─── confirm_two_pass ────────────────────────────────────────────────────

    // First-seen keys land in `pending`; on a second consecutive pass the
    // same key is `confirmed`. `seen` is carried forward to this pass's keys.
    #[test]
    fn confirm_two_pass_defers_then_confirms() {
        let mut seen: HashSet<u8> = HashSet::new();

        let first = confirm_two_pass(&mut seen, vec![(1u8, "a"), (2u8, "b")]);
        assert!(first.confirmed.is_empty(), "nothing was seen last pass");
        assert_eq!(first.pending.len(), 2);
        assert_eq!(seen, HashSet::from([1, 2]));

        let second = confirm_two_pass(&mut seen, vec![(1u8, "a"), (2u8, "b")]);
        let mut confirmed = second.confirmed.clone();
        confirmed.sort_unstable();
        assert_eq!(confirmed, vec!["a", "b"], "both keys confirmed on the second pass");
        assert!(second.pending.is_empty());
    }

    // A key that drops out this pass leaves `seen`, so it cannot confirm; a
    // brand-new key this pass starts its own confirmation clock as pending.
    #[test]
    fn confirm_two_pass_drops_absent_keys_and_defers_new_ones() {
        let mut seen: HashSet<u8> = HashSet::from([1, 2]);

        // Key 1 persists (confirmed), key 2 vanished, key 3 is new (pending).
        let out = confirm_two_pass(&mut seen, vec![(1u8, "a"), (3u8, "c")]);
        assert_eq!(out.confirmed, vec!["a"]);
        assert_eq!(out.pending, vec!["c"]);
        // `seen` now reflects only this pass's keys — key 2 is gone.
        assert_eq!(seen, HashSet::from([1, 3]));
    }

    // (3) `log()` is invoked only on passes where `has_activity()` is
    // true and skipped otherwise. The fake alternates activity per pass
    // (active, inactive, active, …) so the log count only advances on the
    // active passes.
    #[tokio::test(start_paused = true)]
    async fn log_invoked_only_on_active_passes() {
        let interval = Duration::from_secs(60);
        let passes = Arc::new(AtomicUsize::new(0));
        let log_calls = Arc::new(AtomicUsize::new(0));

        let passes_c = passes.clone();
        let log_c = log_calls.clone();
        let handle = spawn_sweep_loop(interval, move || {
            // fetch_add returns the pre-increment value: 0, 1, 2, …
            let n = passes_c.fetch_add(1, Ordering::SeqCst);
            let has_activity = n.is_multiple_of(2); // passes 0, 2, 4 active; 1, 3 inactive
            let log_c = log_c.clone();
            async move {
                FakeOutcome {
                    has_activity,
                    log_calls: log_c,
                }
            }
        });

        // Pass 0 (active) → log fires.
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 1);
        assert_eq!(log_calls.load(Ordering::SeqCst), 1, "log() must fire on an active pass",);

        // Pass 1 (inactive) → log skipped.
        tokio::time::advance(interval).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 2);
        assert_eq!(
            log_calls.load(Ordering::SeqCst),
            1,
            "log() must be skipped when has_activity() is false",
        );

        // Pass 2 (active) → log fires again.
        tokio::time::advance(interval).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 3);
        assert_eq!(
            log_calls.load(Ordering::SeqCst),
            2,
            "log() must fire again on the next active pass",
        );

        // Pass 3 (inactive) → log skipped once more.
        tokio::time::advance(interval).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 4);
        assert_eq!(
            log_calls.load(Ordering::SeqCst),
            2,
            "log() count must not advance on an inactive pass",
        );

        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn sweep_loop_registration_is_enumerated_and_invokable() {
        use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};

        let registry = CallbackRegistry::new();
        let passes = Arc::new(AtomicUsize::new(0));
        let passes_c = Arc::clone(&passes);
        let handle = registry.sync_scope(|| {
            spawn_sweep_loop(Duration::from_secs(60), move || {
                passes_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    FakeOutcome {
                        has_activity: false,
                        log_calls: Arc::new(AtomicUsize::new(0)),
                    }
                }
            })
        });
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 1, "boot pass through the timer");

        let registrations = registry.registrations();
        assert_eq!(registrations.len(), 1, "the scaffold registered the real callback");
        let registration = Arc::clone(&registrations[0]);
        assert_eq!(registration.metadata().name, "sweep_loop");

        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage.clone());
        let completion = driver.invoke(registration.id()).await.unwrap();

        assert_eq!(passes.load(Ordering::SeqCst), 2, "fixture invoked the same callback");
        assert_eq!(completion.registration_id, *registration.id());
        assert!(coverage.completion(registration.id()).is_some());
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_scheduling_runs_only_explicit_driver_invocations() {
        use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};

        let registry = CallbackRegistry::for_fixtures();
        let remaining = Arc::new(AtomicUsize::new(1));
        let remaining_c = Arc::clone(&remaining);
        let handle = registry.sync_scope(|| {
            spawn_sweep_loop(Duration::from_secs(1), move || {
                remaining_c.fetch_sub(1, Ordering::SeqCst);
                async move {
                    FakeOutcome {
                        has_activity: false,
                        log_calls: Arc::new(AtomicUsize::new(0)),
                    }
                }
            })
        });
        settle().await;
        assert_eq!(
            remaining.load(Ordering::SeqCst),
            1,
            "boot pass must not consume fixture state"
        );
        tokio::time::advance(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            remaining.load(Ordering::SeqCst),
            1,
            "timer must not consume fixture state"
        );

        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage);
        let registration = Arc::clone(&registry.registrations()[0]);
        driver.invoke(registration.id()).await.unwrap();
        assert_eq!(
            remaining.load(Ordering::SeqCst),
            0,
            "only an explicit driver invocation runs the callback"
        );
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_scheduling_suppresses_adaptive_boot_and_timer() {
        use boss_engine_callback_registry::CallbackRegistry;

        let registry = CallbackRegistry::for_fixtures();
        let remaining = Arc::new(AtomicUsize::new(1));
        let remaining_c = Arc::clone(&remaining);
        let handle = registry.sync_scope(|| {
            spawn_adaptive_sweep_loop(
                move || {
                    remaining_c.fetch_sub(1, Ordering::SeqCst);
                    async move {
                        (
                            FakeOutcome {
                                has_activity: false,
                                log_calls: Arc::new(AtomicUsize::new(0)),
                            },
                            Duration::from_secs(1),
                        )
                    }
                },
                || async { Some(Duration::from_secs(1)) },
            )
        });
        settle().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            remaining.load(Ordering::SeqCst),
            1,
            "adaptive fixture mode must not run boot or timer passes"
        );
        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn spawned_sweep_loops_are_attributed_to_the_call_site() {
        boss_task_scope::run(async {
            let expected_file = file!();
            let expected_line = line!() + 1;
            let handle = spawn_sweep_loop(Duration::from_secs(60), || async {
                FakeOutcome {
                    has_activity: false,
                    log_calls: Arc::new(AtomicUsize::new(0)),
                }
            });
            let locations = boss_task_scope::live_spawn_locations();
            assert!(
                locations
                    .iter()
                    .any(|loc| loc.file() == expected_file && loc.line() == expected_line),
                "fixed loop must name the spawn_sweep_loop call site, got {locations:?}"
            );
            handle.abort();

            let expected_line = line!() + 1;
            let handle = spawn_adaptive_sweep_loop(
                || async {
                    (
                        FakeOutcome {
                            has_activity: false,
                            log_calls: Arc::new(AtomicUsize::new(0)),
                        },
                        Duration::from_secs(1),
                    )
                },
                || async { Some(Duration::from_secs(1)) },
            );
            let locations = boss_task_scope::live_spawn_locations();
            assert!(
                locations
                    .iter()
                    .any(|loc| loc.file() == expected_file && loc.line() == expected_line),
                "adaptive loop must name the spawn_adaptive_sweep_loop call site, got {locations:?}"
            );
            handle.abort();
        })
        .await;
    }
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn shorter_published_interval_advances_deadline_without_an_early_pass() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let seconds = Arc::new(AtomicU64::new(10 * 86400));
        let current = seconds.clone();
        let waiter = tokio::spawn(async move {
            wait_for_cadence(Duration::from_secs(10 * 86400), &mut || {
                let duration = Duration::from_secs(current.load(Ordering::SeqCst));
                async move { Some(duration) }
            })
            .await;
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        seconds.store(300, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(239)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "no pass before the new deadline");
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(waiter.is_finished(), "pass follows the shortened deadline");
        waiter.await.unwrap();
    }
}
