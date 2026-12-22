//! Periodic reconciler that reaps a LIVE worker pane whose bound work
//! item (or its execution) has already reached a terminal state.
//!
//! ## The zombie this closes (the "O'Brien" case)
//!
//! A worker's normal terminal act is opening its PR; the engine reaps it
//! immediately afterward via the completion path's
//! `boss_engine::app::ServerState::release_worker_pane`. But that teardown can
//! fail to land: the laptop is closed, an API call wedges, the run hangs
//! mid-turn. The worker then sits alive — typically in `waiting_for_input`
//! — holding its slot indefinitely, long after its task went `done` and
//! its PR merged. The real incident: run `exec_…8d` on slot 8 stayed alive
//! for ~2.5 DAYS after its bound work item had gone to `done` and its PR
//! had merged, and had to be reaped by hand.
//!
//! Every other reconciler deliberately skips this case:
//!
//! * [`crate::dead_pid_sweep`] requires a *dead* PID AND a non-terminal
//!   status — the O'Brien worker's PID is alive and its status may be
//!   terminal, so it is skipped on both counts.
//! * [`crate::stale_worker_sweep`] only inspects slots whose activity is
//!   `working` with no tool in flight — a `waiting_for_input` zombie is
//!   skipped.
//! * [`crate::transient_recovery`] recovers *unfinished* work after a
//!   transient API error; it never checks whether the work item is already
//!   done, and respawning a `done` task is meaningless.
//! * [`crate::pool_claim_sweep`] reconciles the engine's *pool claim*, and
//!   deliberately leaves any claim still backed by a live pane to the
//!   completion path — exactly the path that failed to fire here.
//!
//! So nothing reaps a live worker whose reason for existing is already
//! gone. This sweep closes that gap.
//!
//! ## The other zombie this closes (the "Seven" case: a deleted work item)
//!
//! A second, distinct gap: the bound work item's row can be deleted
//! entirely (`delete_work_item`'s soft-delete, or a row that never
//! existed) while its execution is still live. [`WorkDb::get_work_item`]
//! collapses "row confirmed gone" and "DB lookup failed for some other
//! reason" into the same generic error, and the old behaviour treated
//! both as a conservative skip — which meant a genuinely deleted row's
//! worker was *never* reaped, logging the same "failed to look up bound
//! work item" WARN on every pass forever. The real incident: a review
//! worker sat `waiting_for_input` on slot 25 for 2+ hours bound to a task
//! id `boss task show` already reported as `unknown work item`, hit by
//! this exact sweep every ~60s the whole time, and had to be stopped by
//! hand. [`WorkDb::work_item_row_missing`] tells the two cases apart: a
//! confirmed-missing row is treated as an orphan and reaped through the
//! same elapsed-time path as the O'Brien case (`reason = "work_item_missing"`
//! in the emitted [`DispatchEvent`]), while a lookup failure that can't be
//! confirmed as "row gone" still falls back to the old conservative skip.
//! Deletion is expected to tear its own live executions down synchronously
//! (see `app::work_items::handle_delete_work_item`) — this sweep is the
//! backstop for whatever path doesn't (or fails to).
//!
//! ## Why this is the safest possible reap signal
//!
//! The overriding constraint is: never reap a worker that is actively
//! doing things. This sweep reaps ONLY on strong, positive evidence of
//! terminality — the bound work item is `done` / `archived` / `cancelled`,
//! or the execution itself is `completed` / `failed` /
//! `cancelled` / `orphaned`. A `done` task means the PR already merged: the
//! work provably landed, so there is nothing active to destroy. An
//! `in_review` task (PR open, awaiting review) is NOT terminal and is left
//! alone. A worker bound to a *revision* of a done task carries the
//! revision's (still-active) work-item id, not the parent's, so it is never
//! mistaken for the zombie.
//!
//! Three independent guards make a wrong reap impossible:
//!
//! 1. **The teardown mark.** Every completion path marks its execution in
//!    [`crate::teardown_registry`] BEFORE the write that terminalizes it,
//!    and clears the mark only once the pane is released, driver state is
//!    torn down and the cube lease is freed. A marked execution is skipped
//!    outright: its pane already has an owner. This is what makes "never
//!    reap a worker mid-completion" an invariant rather than a bet on
//!    teardown being faster than the sweep interval — the 2026-07-30
//!    incident lost that bet by 388 s when an unbounded `cube workspace
//!    release` sat inside the window. A mark that outlives
//!    [`crate::teardown_registry::MAX_TEARDOWN_PROTECTION`] stops
//!    protecting (logged loudly), because a wedged teardown is exactly the
//!    strand this sweep exists to reclaim.
//! 2. **Elapsed-time confirmation.** A candidate is reaped only once it has
//!    been continuously observed as terminal-and-live, *and unmarked*, for
//!    at least [`DEFAULT_INTERVAL`] of WALL-CLOCK time, tracked via
//!    [`crate::sweep_loop::confirm_after_delay`] (first-seen timestamp, not a
//!    pass count). Normal completion teardown fires within seconds of
//!    terminality, so a candidate that survives a full interval is a genuine
//!    strand, never a teardown still in flight. Because the guard is a
//!    timestamp rather than "seen on two consecutive passes", an
//!    event-triggered out-of-cycle pass (see [`spawn_loop`]) can run the
//!    check more often WITHOUT shortening the confirmation delay itself — it
//!    can only notice a confirmed strand sooner once the delay has actually
//!    elapsed. If the status flips back to non-terminal between passes (a
//!    reopened task), the candidate drops out and is not reaped. A candidate
//!    skipped for an in-flight teardown is likewise dropped from the
//!    carried-forward set, so its confirmation clock restarts from scratch
//!    once the teardown finishes.
//! 3. **Run-id-keyed idempotent reap.** Reaping goes through the same
//!    `release_worker_pane(run_id)` the completion path uses, which resolves
//!    the slot from the run id via an atomic `take_slot_for_run`. If the
//!    slot was freed and recycled to a DIFFERENT execution between this
//!    sweep's snapshot and the reap call, the lookup returns `None` and the
//!    reap is a no-op — we can never tear down a live worker that merely
//!    happens to occupy the same slot now.
//!
//! When in doubt the sweep does nothing: a DB lookup failure is a
//! conservative skip, and a non-terminal worker is simply left running.
//!
//! ## Why only this sweep consults the teardown mark
//!
//! This is the only reconciler whose reap precondition is satisfied
//! *during* a normal teardown. [`crate::pool_claim_sweep`] skips any claim
//! still backed by a live-state entry, and `release_worker_pane` frees the
//! pool slot before it drops that entry, so a teardown in flight always
//! looks "claimed + live entry" to it. [`crate::husk_pane_sweep`] fires
//! only once the engine has already forgotten a slot the app still hosts —
//! the opposite of an in-flight teardown, which the engine has very much
//! not forgotten. [`crate::dead_pid_sweep`], [`crate::dead_pane_sweep`]
//! and [`crate::lost_workspace_sweep`] all additionally require a
//! NON-terminal execution, which a teardown window never is.
//!
//! ## Teardown on reap
//!
//! A reap kills the worker's process tree, so this sweep owns the same
//! post-mortem obligation the completion path has: it runs
//! [`crate::driver_teardown::teardown_driver_workspace`] AFTER the reap,
//! for every reap reason. Before, only the `work_item_missing` arm did it,
//! and it did it *before* the reap — so a Codex process still alive at
//! that moment could refresh its auth token after the per-run credential
//! file had already been adopted back, and the two other reap reasons
//! never tore driver state down at all.
//!
//! ## Cadence
//!
//! Runs every [`DEFAULT_INTERVAL`] and fires once shortly after boot. The
//! first pass after boot only *records* candidates (elapsed-time guard), so
//! the earliest a post-restart zombie is reaped is one interval in — giving
//! any legitimate teardown a full interval to act first.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::teardown_registry::{TeardownRegistry, TeardownState};
use crate::work::WorkDb;
use boss_execution_contracts::CubeClient;

/// How often the terminal-work reconciler runs. 60s mirrors the dead-pid,
/// stale-worker, and pool-claim sweeps. Because a candidate must be
/// observed as terminal-and-live for at least this long (see
/// `sweep_loop::confirm_after_delay`), this interval also sets the minimum
/// confirmation delay before a strand is reaped.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// Minimum retry spacing for one execution while teardown owns it.
const EVENT_QUIESCE: Duration = Duration::from_secs(5);

/// Tears down a live worker pane bound to a run id. Implemented by
/// `boss_engine::app::ServerState` (delegating to `release_worker_pane`);
/// stubbed in tests and in contexts without an app session.
#[async_trait::async_trait]
pub trait WorkerReaper: Send + Sync {
    /// Reap the live worker pane bound to `run_id` (the execution id):
    /// release the app pane, signal the OS process tree, free the engine
    /// pool slot, and drop the live-state entry — the same teardown the
    /// completion path uses.
    ///
    /// MUST be idempotent and keyed on `run_id`: if the slot mapped to
    /// `run_id` has already been released (or recycled to a different
    /// execution) the call MUST be a no-op. The reconciler relies on this
    /// to guarantee it never reaps the wrong (live) worker.
    async fn reap_terminal_worker(&self, run_id: &str);
}

/// No-op reaper for contexts without an app session (and a default for
/// tests that don't care about the teardown side effect).
pub struct NoopWorkerReaper;

#[async_trait::async_trait]
impl WorkerReaper for NoopWorkerReaper {
    async fn reap_terminal_worker(&self, _run_id: &str) {}
}

/// Counts from one sweep pass; logged at `info` when any worker was reaped.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TerminalWorkSweepOutcome {
    /// Stranded workers (terminal work item / execution, confirmed after
    /// the elapsed-time delay) that were reaped this pass.
    pub reaped: usize,
    /// Candidates seen terminal+live for the first time; held until the
    /// confirmation delay has elapsed.
    pub pending_confirmation: usize,
    /// Live workers left alone because their work item and execution are
    /// both still non-terminal — the normal, healthy case.
    pub active_skipped: usize,
    /// Slots skipped this pass because the execution's own completion
    /// teardown is still in flight (see [`crate::teardown_registry`]).
    /// These are NOT strands — the pane already has an owner.
    pub teardown_in_flight_skipped: usize,
    /// Slots skipped this pass because a fallible lookup failed
    /// (execution row, post-merge membership, …) — conservative, retried
    /// next pass.
    pub lookup_failed_skipped: usize,
}

impl crate::sweep_loop::SweepOutcome for TerminalWorkSweepOutcome {
    fn has_activity(&self) -> bool {
        self.reaped > 0
    }

    fn log(&self) {
        tracing::info!(
            reaped = self.reaped,
            pending_confirmation = self.pending_confirmation,
            active_skipped = self.active_skipped,
            teardown_in_flight_skipped = self.teardown_in_flight_skipped,
            lookup_failed_skipped = self.lookup_failed_skipped,
            "terminal-work sweep: reaped stranded worker(s) whose work was already terminal",
        );
    }
}

/// Collaborators shared by targeted and full terminal-work passes.
#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct SweepContext {
    pub work_db: Arc<WorkDb>,
    pub live_states: Arc<LiveWorkerStateRegistry>,
    pub reaper: Arc<dyn WorkerReaper>,
    pub cube_client: Arc<dyn CubeClient>,
    pub dispatch_events: Arc<dyn DispatchEventSink>,
    pub teardown_registry: Arc<TeardownRegistry>,
}

/// Run periodic full passes and targeted terminal-event reconciles using
/// the same teardown ownership and elapsed-time confirmation guards.
pub fn spawn_loop(
    context: SweepContext,
    interval: Duration,
    execution_terminal_events: boss_event_bus::Subscription,
) -> tokio::task::JoinHandle<()> {
    // Candidates observed terminal+live, keyed to when each was FIRST observed.
    // A candidate is reaped only once it has stayed observed for a full
    // `interval` of wall-clock time, so this map is the confirmation memory
    // that must survive across passes.
    let seen_terminal: Arc<tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut previous_pass = None;
    crate::sweep_loop::spawn_sweep_loop_with_events(
        interval,
        EVENT_QUIESCE,
        execution_terminal_events,
        "terminal-work sweep",
        move |execution_id| {
            crate::sweep_metrics::TERMINAL_WORK_SWEEP
                .record_tick(context.work_db.metrics_registry(), &mut previous_pass);
            let context = context.clone();
            let seen_terminal = Arc::clone(&seen_terminal);
            async move {
                let mut seen_terminal = seen_terminal.lock().await;
                let gather_context = context.clone();
                let target = execution_id.clone();
                let gathered = crate::work::db_diagnostics::spawn_blocking(move || {
                    gather_filtered_candidates(
                        &gather_context.work_db,
                        &gather_context.live_states,
                        &gather_context.teardown_registry,
                        target.as_deref(),
                    )
                })
                .await;
                let gathered = match gathered {
                    Ok(gathered) => gathered,
                    Err(err) => {
                        tracing::error!(?err, "terminal-work sweep: candidate gathering did not complete");
                        return (TerminalWorkSweepOutcome::default(), execution_id.map(|_| interval));
                    }
                };
                // A targeted lookup must not erase another execution's clock.
                let mut target_seen = HashMap::new();
                let seen = if let Some(id) = &execution_id {
                    if let Some(first) = seen_terminal.remove(id) {
                        target_seen.insert(id.clone(), first);
                    }
                    &mut target_seen
                } else {
                    &mut *seen_terminal
                };
                let outcome = reap_confirmed_candidates(
                    gathered,
                    &context.work_db,
                    context.reaper.as_ref(),
                    context.cube_client.as_ref(),
                    context.dispatch_events.as_ref(),
                    seen,
                    interval,
                )
                .await;
                let retry = execution_id.as_ref().and_then(|id| {
                    if let Some(first) = target_seen.get(id) {
                        Some(interval.saturating_sub(first.elapsed()))
                    } else if outcome.teardown_in_flight_skipped + outcome.lookup_failed_skipped > 0 {
                        Some(EVENT_QUIESCE)
                    } else {
                        None
                    }
                });
                seen_terminal.extend(target_seen);
                (outcome, retry)
            }
        },
    )
}

/// Per-pass confirmation memory and the minimum observation duration.
pub struct Confirmation<'a> {
    pub seen: &'a mut HashMap<String, tokio::time::Instant>,
    pub min_delay: Duration,
}

/// Run a single terminal-work reconciliation pass over every live worker
/// slot. `seen_terminal` carries, for each run id observed terminal-and-live,
/// the timestamp it was FIRST observed; on return it holds this pass's
/// candidates (first-seen timestamps preserved) so the next pass can confirm
/// them. A candidate is only confirmed once `min_confirm_delay` of
/// wall-clock time has elapsed since it was first observed — NOT merely
/// because two passes ran, so an out-of-cycle (event-triggered) pass can
/// never shorten the effective confirmation delay. Callers pass
/// [`DEFAULT_INTERVAL`] as `min_confirm_delay` in production; tests may pass
/// a different value together with a paused [`tokio::time`] clock. Returns a
/// summary; callers may log it.
pub async fn run_one_pass(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    reaper: &dyn WorkerReaper,
    cube_client: &dyn CubeClient,
    dispatch_events: &dyn DispatchEventSink,
    teardown_registry: &TeardownRegistry,
    confirmation: Confirmation<'_>,
) -> TerminalWorkSweepOutcome {
    let Confirmation {
        seen: seen_terminal,
        min_delay: min_confirm_delay,
    } = confirmation;
    let gathered = gather_reap_candidates(work_db, live_states, teardown_registry);
    reap_confirmed_candidates(
        gathered,
        work_db,
        reaper,
        cube_client,
        dispatch_events,
        seen_terminal,
        min_confirm_delay,
    )
    .await
}

/// Everything the synchronous half of a pass produces: the per-slot
/// counters so far and this pass's reap candidates, keyed on `run_id` for
/// the two-pass confirmation helper.
pub(crate) struct GatheredCandidates {
    outcome: TerminalWorkSweepOutcome,
    candidates: Vec<(String, ReapCandidate)>,
}

/// The synchronous half of a pass: inspect every live slot, decide whether
/// it is a reap candidate, and collect the candidates. All DB work happens
/// here — one execution point-read per slot plus ONE batched status read
/// for every bound task (see `work/sweep_reads.rs`). No
/// awaits, so [`spawn_loop`] can run it on the blocking pool.
pub(crate) fn gather_reap_candidates(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    teardown_registry: &TeardownRegistry,
) -> GatheredCandidates {
    gather_filtered_candidates(work_db, live_states, teardown_registry, None)
}

fn gather_filtered_candidates(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    teardown_registry: &TeardownRegistry,
    execution_id: Option<&str>,
) -> GatheredCandidates {
    let registry = work_db.metrics_registry();
    let timer = crate::sweep_metrics::TERMINAL_WORK_SWEEP.begin();
    let mut outcome = TerminalWorkSweepOutcome::default();
    if execution_id.is_none()
        && let Err(err) =
            work_db.reconcile_pr_review_guide_attempts_with_live_runs(&std::collections::HashSet::new(), &|id| {
                crate::durable_liveness::probe_execution_worker_within(
                    work_db,
                    id,
                    crate::durable_liveness::REDISPATCH_PID_TRUST_SECS,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                )
                .is_alive()
            })
    {
        tracing::warn!(?err, "terminal-work sweep: review-guide attempt reconcile failed",);
    }
    // One clock read per pass: every candidate's teardown mark is judged
    // against the same instant, so a long pass can't classify two runs
    // inconsistently.
    let pass_started = std::time::Instant::now();
    // Reap candidates gathered this pass (terminal work item and/or terminal
    // execution, live pane). The shared elapsed-time confirmation helper
    // turns these into the confirmed/pending partitions below.
    let mut candidates: Vec<(String, ReapCandidate)> = Vec::new();

    let states: Vec<_> = live_states
        .snapshot()
        .into_iter()
        .filter(|state| execution_id.is_none_or(|id| id == state.run_id))
        .collect();
    let items = states.len();
    let mut slots = Vec::with_capacity(states.len());
    for state in states {
        // `run_id` on a live-state entry IS the execution id (see
        // dead_pid_sweep / pool_claim_sweep).
        let run_id = state.run_id.clone();

        // Look up the execution: it gives us both the execution's own
        // terminality and the bound work-item id. A DB error is not proof
        // of anything — skip conservatively and retry next pass.
        match work_db.get_execution(&run_id) {
            Ok(execution) => slots.push((state, execution)),
            Err(err) => {
                tracing::warn!(
                    run_id = %run_id,
                    slot_id = state.slot_id,
                    ?err,
                    "terminal-work sweep: failed to look up execution; skipping this pass",
                );
                outcome.lookup_failed_skipped += 1;
            }
        }
    }

    // One batched status read for every task/chore bound by a live slot.
    // A slot whose id is absent from the map (a comment binding, a row that
    // vanished, or a failed batch) falls back to the per-id read below,
    // whose error path is what distinguishes "gone" from "DB hiccup".
    let bound_task_ids: Vec<String> = {
        let mut ids: Vec<String> = slots
            .iter()
            .filter(|(_, execution)| {
                !never_binds_work_item(&execution.kind) && execution.work_item_id.starts_with("task_")
            })
            .map(|(_, execution)| execution.work_item_id.clone())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    let closed_states = match work_db.task_closed_states(&bound_task_ids) {
        Ok(closed) => closed,
        Err(err) => {
            tracing::warn!(
                ?err,
                "terminal-work sweep: batched work-item status read failed; falling back to per-slot reads",
            );
            std::collections::HashMap::new()
        }
    };

    for (state, execution) in slots {
        let run_id = state.run_id;
        let execution_terminal = execution.status.is_terminal();

        // `AutomationTriage`'s `work_item_id` is an automation id, and
        // `PrReviewGuide`'s is a source-comparison id — neither is a
        // product/project/task/comment, so bound-item closedness cannot be
        // established for either. Answer-agent executions bind a real
        // comment id, but their completion sweep owns comment-terminal
        // recovery so it can finalize through the answer-agent path and
        // file its lost-signal attention item. Skip all three here and fall
        // back to execution status.
        let never_bound_work_item = never_binds_work_item(&execution.kind);

        // The O'Brien signal: the bound work item is terminal (done /
        // archived / comment resolved|dismissed|answered) even though the
        // worker — and possibly its execution — is still alive. A work-item
        // lookup failure falls back to the execution signal alone rather
        // than guessing, UNLESS the failure is because the row itself is
        // confirmed gone (deleted out from under this execution) — see
        // `work_item_missing` below.
        //
        // A `post_merge` review batch member is a carve-out on the
        // *closedness* signal only: its bound work item is the cycle root,
        // which is `done` by construction (the merge poller creates the
        // batch in the same pass that marks the root merged). Treating that
        // as `work_item_terminal` would reap the reviewer within this
        // sweep's interval of it starting, every time. The bound-item
        // lookup still runs so a confirmed-deleted cycle root
        // (`work_item_missing`) recovers the reviewer the same way it
        // recovers any other orphan. A membership-lookup error is
        // inconclusive — skip this pass rather than silently dropping the
        // exemption (a DB blip must not cause a destructive reap when
        // membership is indeterminate).
        // `execution_terminal` still applies, so a post-merge reviewer
        // whose own execution genuinely finished is reaped normally.
        let mut work_item_missing = false;
        let work_item_terminal = if never_bound_work_item {
            false
        } else {
            let closed = match closed_states.get(&execution.work_item_id) {
                Some(&closed) => Ok(closed),
                None => work_db.is_bound_work_item_closed(&execution.work_item_id),
            };
            match closed {
                Ok(closed) => {
                    if !closed {
                        false
                    } else {
                        match work_db.is_post_merge_review_batch_member(&execution.id) {
                            Ok(true) => false,
                            Ok(false) => true,
                            Err(err) => {
                                tracing::warn!(
                                    run_id = %run_id,
                                    work_item_id = %execution.work_item_id,
                                    ?err,
                                    "terminal-work sweep: failed to look up post-merge review batch membership; skipping this pass",
                                );
                                outcome.lookup_failed_skipped += 1;
                                continue;
                            }
                        }
                    }
                }
                Err(err) => match work_db.work_item_row_missing(&execution.work_item_id) {
                    // The Deleting-a-work-item-orphans-its-worker case: the
                    // row is confirmed gone (never existed, or soft-deleted
                    // by `delete_work_item`), not merely unreachable. This is
                    // an orphan, not a degraded-lookup skip — fall through to
                    // the same elapsed-time reap path as a terminal work item.
                    Ok(true) => {
                        tracing::warn!(
                            run_id = %run_id,
                            work_item_id = %execution.work_item_id,
                            ?err,
                            "terminal-work sweep: bound work item row no longer exists; treating live worker as orphaned",
                        );
                        work_item_missing = true;
                        false
                    }
                    // Either the row genuinely still exists (so the
                    // closedness error was something else entirely) or
                    // we couldn't confirm either way — stay conservative and
                    // retry next pass, exactly as before this case existed.
                    Ok(false) | Err(_) => {
                        tracing::warn!(
                            run_id = %run_id,
                            work_item_id = %execution.work_item_id,
                            ?err,
                            "terminal-work sweep: failed to look up bound work item; using execution status only",
                        );
                        false
                    }
                },
            }
        };

        if !work_item_terminal && !execution_terminal && !work_item_missing {
            // Healthy: the worker still has live work to do. Leave it be.
            outcome.active_skipped += 1;
            continue;
        }

        let reason = if work_item_missing {
            "work_item_missing"
        } else if work_item_terminal {
            "work_item_terminal"
        } else {
            "execution_terminal"
        };

        // The execution is terminal and its pane is live — but that is ALSO
        // the normal shape of a completion teardown mid-flight, because the
        // terminalizing DB write necessarily precedes the pane release. The
        // teardown mark is the explicit signal that tells the two apart.
        match teardown_registry.state(&run_id, pass_started) {
            TeardownState::Idle => {}
            TeardownState::InFlight { elapsed } => {
                // INFO, not DEBUG: the retained engine log keeps INFO and
                // above, and this is the line that answers "why did the
                // sweep leave that terminal-looking slot alone?". It fires
                // at most once per pass per completing run, and only while
                // a teardown is genuinely slow enough to still be running
                // when a pass lands — a healthy teardown never produces it.
                tracing::info!(
                    run_id = %run_id,
                    slot_id = state.slot_id,
                    reason,
                    teardown_elapsed_ms = elapsed.as_millis(),
                    "terminal-work sweep: skipping — this pane's own completion teardown is still \
                     in flight and owns it",
                );
                outcome.teardown_in_flight_skipped += 1;
                // Deliberately NOT pushed as a candidate: dropping it from
                // the carried-forward set restarts its confirmation clock,
                // so a teardown that finishes just after this pass still
                // gets two full intervals of grace before anything reaps.
                continue;
            }
            TeardownState::Expired { elapsed } => tracing::warn!(
                run_id = %run_id,
                slot_id = state.slot_id,
                reason,
                teardown_elapsed_ms = elapsed.as_millis(),
                max_protection_secs = crate::teardown_registry::MAX_TEARDOWN_PROTECTION.as_secs(),
                "terminal-work sweep: this pane's completion teardown has outlived its protection \
                 bound — the teardown is wedged, so treating the pane as a genuine strand",
            ),
        }

        // This slot is a reap candidate this pass. Keyed on `run_id` for the
        // shared elapsed-time confirmation helper.
        candidates.push((
            run_id.clone(),
            ReapCandidate::builder()
                .run_id(run_id)
                .slot_id(state.slot_id)
                .work_item_id(execution.work_item_id)
                .execution_status(execution.status)
                .work_item_terminal(work_item_terminal)
                .execution_terminal(execution_terminal)
                .work_item_missing(work_item_missing)
                .reason(reason)
                .maybe_cube_lease_id(execution.cube_lease_id.clone())
                .maybe_workspace_path(execution.workspace_path.clone())
                .build(),
        ));
    }

    timer.finish(registry, items);
    GatheredCandidates { outcome, candidates }
}

/// Whether an execution kind's `work_item_id` is something other than a
/// product/project/task/comment, so bound-item closedness can never be
/// established for it (see the comment at the use site).
fn never_binds_work_item(kind: &boss_protocol::ExecutionKind) -> bool {
    matches!(
        kind,
        boss_protocol::ExecutionKind::AutomationTriage
            | boss_protocol::ExecutionKind::AnswerAgent
            | boss_protocol::ExecutionKind::PrReviewGuide
    )
}

/// The async half of a pass: confirm this pass's candidates against the
/// previous pass's and reap the confirmed ones.
async fn reap_confirmed_candidates(
    gathered: GatheredCandidates,
    work_db: &WorkDb,
    reaper: &dyn WorkerReaper,
    cube_client: &dyn CubeClient,
    dispatch_events: &dyn DispatchEventSink,
    seen_terminal: &mut HashMap<String, tokio::time::Instant>,
    min_confirm_delay: Duration,
) -> TerminalWorkSweepOutcome {
    let GatheredCandidates {
        mut outcome,
        candidates,
    } = gathered;
    // Elapsed-time confirmation: only reap a run that has been continuously
    // observed terminal+live for at least `min_confirm_delay` of wall-clock
    // time. A teardown still in flight would have completed within the
    // interval, so survival across a full interval marks a genuine strand.
    // Unlike a plain pass count, this cannot be shortened by an
    // event-triggered out-of-cycle pass running sooner than `interval`.
    let crate::sweep_loop::TimedConfirmation { confirmed, pending } = crate::sweep_loop::confirm_after_delay(
        seen_terminal,
        tokio::time::Instant::now(),
        min_confirm_delay,
        candidates,
    );

    outcome.pending_confirmation = pending.len();
    for candidate in pending {
        tracing::debug!(
            run_id = %candidate.run_id,
            slot_id = candidate.slot_id,
            reason = candidate.reason,
            "terminal-work sweep: terminal worker observed; awaiting next-pass confirmation before reaping",
        );
    }

    for candidate in confirmed {
        tracing::warn!(
            run_id = %candidate.run_id,
            slot_id = candidate.slot_id,
            work_item_id = %candidate.work_item_id,
            execution_status = %candidate.execution_status,
            reason = candidate.reason,
            "terminal-work sweep: live worker pane outlived its terminal work; reaping and freeing slot",
        );

        // The missing-work-item case has no other path that ever marks the
        // execution terminal — a `work_item_terminal` or `execution_terminal`
        // candidate's execution status is already settled by whatever made
        // it terminal, but here the execution itself may still be `running`
        // / `waiting_for_input` since nothing tore it down when the row
        // vanished. Mark it `orphaned` before reaping the pane so the DB
        // reflects reality and `bossctl agents transcript` still resolves
        // the row. Best-effort: if the execution turns out already terminal
        // (a race with some other teardown) this is a conservative no-op.
        if candidate.work_item_missing
            && let Err(err) = work_db.mark_execution_orphaned(&candidate.run_id, "bound work item row no longer exists")
        {
            tracing::warn!(
                run_id = %candidate.run_id,
                ?err,
                "terminal-work sweep: failed to mark orphaned execution for missing work item (may already be terminal)",
            );
        }

        // Reap via the canonical, idempotent, run-id-keyed teardown. If the
        // slot was recycled to a different execution since the snapshot,
        // this is a no-op and the live worker now in the slot is untouched.
        reaper.reap_terminal_worker(&candidate.run_id).await;
        outcome.reaped += 1;

        // Reap termination path: tear down any driver-owned state outside
        // the workspace, for EVERY reap reason and strictly AFTER the reap.
        // The reap is what kills the process tree, and running teardown
        // first would let a still-live Codex process refresh its auth token
        // after the per-run credential file had already been adopted back —
        // the same ordering constraint the completion path documents. This
        // is also the half of the 2026-07-30 incident the sweep itself
        // owned: it killed the worker at 22:52:16 while the (pre-empted)
        // completion path did not reach its own teardown until 22:57:19.
        crate::run_cost::capture_final_run_cost_for_execution(
            work_db,
            &candidate.run_id,
            crate::run_cost::process_run_cost_capture(),
        )
        .await;
        crate::driver_teardown::teardown_driver_workspace(
            work_db,
            &candidate.run_id,
            candidate.workspace_path.as_deref().map(std::path::Path::new),
            crate::driver_teardown::TeardownReason::TerminalWorkReconcile,
        )
        .await;

        if candidate.work_item_missing {
            // `mark_execution_orphaned` keeps lease columns for provenance, and
            // this sweep is the terminalizer for this candidate — nothing else
            // will free the lease once the row drops out of every
            // lease-reclaim path's non-terminal filter.
            if let Some(lease_id) = candidate.cube_lease_id.as_deref()
                && let Ok(execution) = work_db.get_execution(&candidate.run_id)
            {
                crate::workspace_lease_release::release_lease_after_inferred_death(
                    work_db,
                    &execution,
                    crate::workspace_lease_release::PaneStatus::Gone,
                    None,
                    Some(cube_client),
                    cube_client.force_release_lease(
                        lease_id,
                        Some("terminal-work sweep: bound work item row no longer exists"),
                    ),
                )
                .await;
            }
        }

        let mut event = DispatchEvent::new(Stage::TerminalWorkReconcile, Outcome::Ok, &candidate.run_id)
            .with_work_item(&candidate.work_item_id);
        if let Some(worker_id) = boss_execution_contracts::try_worker_id_for_slot(candidate.slot_id) {
            event = event.with_worker(worker_id);
        }
        dispatch_events
            .emit(event.with_details(serde_json::json!({
                "reason": candidate.reason,
                "slot_id": candidate.slot_id,
                "execution_status": candidate.execution_status,
                "work_item_terminal": candidate.work_item_terminal,
                "execution_terminal": candidate.execution_terminal,
                "work_item_missing": candidate.work_item_missing,
            })))
            .await;
    }

    outcome
}

/// A live worker slot that is a reap candidate this pass — its bound work
/// item and/or its execution is terminal. Carries the fields the deferred
/// per-candidate logging and reap side effects need, since the shared
/// elapsed-time confirmation helper splits candidates into confirmed/pending
/// after the per-slot lookups have already been done.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ReapCandidate {
    run_id: String,
    slot_id: u8,
    work_item_id: String,
    execution_status: boss_protocol::ExecutionStatus,
    work_item_terminal: bool,
    execution_terminal: bool,
    work_item_missing: bool,
    reason: &'static str,
    /// The execution's cube lease id, if any, captured at snapshot time so
    /// the `work_item_missing` reap arm can force-release it — `mark_
    /// execution_orphaned` deliberately leaves this column intact (see
    /// `lost_workspace_sweep`), so nothing else frees it once the row goes
    /// terminal here.
    cube_lease_id: Option<String>,
    /// The execution's recorded workspace path, captured at snapshot time
    /// so the post-reap [`crate::driver_teardown::teardown_driver_workspace`]
    /// call has it. `None` is expected and fine — a completion path that
    /// already ran nulls the column in the same transaction that
    /// terminalizes the row, and drivers may key their out-of-workspace
    /// state off the persisted runtime state alone.
    workspace_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use boss_protocol::WorkItemBinding;
    use tempfile::TempDir;

    use super::*;
    use crate::dispatch_events::RecordingDispatchEventSink;
    use crate::live_worker_state::LiveWorkerStateRegistry;
    use crate::test_support::*;
    use crate::work::{CreateCommentInput, FakePrStateChecker, PrOpenState, WorkDb, WorkItemPatch};

    // ─── reaper stub ─────────────────────────────────────────────────────────

    /// Records every `run_id` it was asked to reap, and (to model a real
    /// teardown) drops the matching live-state entry so subsequent passes no
    /// longer see the slot. `tear_down = false` models a reap that did not
    /// land (app unreachable) — the entry stays, exercising retry behaviour.
    struct RecordingReaper {
        live_states: Arc<LiveWorkerStateRegistry>,
        reaped: Mutex<Vec<String>>,
        tear_down: bool,
    }

    impl RecordingReaper {
        fn new(live_states: Arc<LiveWorkerStateRegistry>, tear_down: bool) -> Self {
            Self {
                live_states,
                reaped: Mutex::new(Vec::new()),
                tear_down,
            }
        }
        fn reaped(&self) -> Vec<String> {
            self.reaped.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkerReaper for RecordingReaper {
        async fn reap_terminal_worker(&self, run_id: &str) {
            self.reaped.lock().unwrap().push(run_id.to_owned());
            if self.tear_down
                && let Some(slot) = self
                    .live_states
                    .snapshot()
                    .into_iter()
                    .find(|s| s.run_id == run_id)
                    .map(|s| s.slot_id)
            {
                self.live_states.release_slot(slot);
            }
        }
    }

    // ─── helpers ─────────────────────────────────────────────────────────────

    /// Create a chore in `active` status (the normal dispatched state).
    fn set_work_item_status(db: &WorkDb, work_item_id: &str, status: &str) {
        db.update_work_item(
            work_item_id,
            WorkItemPatch {
                status: Some(status.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn create_execution(db: &WorkDb, work_item_id: &str) -> String {
        use boss_protocol::RequestExecutionInput;
        db.request_execution(RequestExecutionInput::builder().work_item_id(work_item_id).build())
            .unwrap()
            .id
    }

    /// Spawn a `post_merge` reviewer bound to a fresh cycle-root chore.
    /// Returns `(cycle_root_id, execution_id)`.
    fn spawn_post_merge_reviewer(db: &WorkDb, product_id: &str) -> (String, String) {
        let cycle_root_id = create_active_chore(db, product_id, "post-merge-root");
        let classification = boss_protocol::ReviewClassification::builder()
            .changed_files(vec!["tools/boss/engine/pr-review/src/parsing.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
            .profile(boss_protocol::ReviewProfile::Light)
            .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
            .additions(12)
            .deletions(3)
            .build();
        let input = crate::work::ReviewBatchCreateInput::builder()
            .cycle_root_id(cycle_root_id.clone())
            .base_sha("base-sha")
            .classification(classification)
            .phase(boss_protocol::ReviewBatchPhase::PostMerge)
            .pr_number(42)
            .pr_url("https://github.com/example/repo/pull/42")
            .target_sha("merge-sha-1")
            .merge_sha("merge-sha-1")
            .build();
        let execution_id = match db
            .create_post_merge_review_batch(input, "git@github.com:example/repo.git")
            .unwrap()
        {
            crate::work::ReviewBatchDispatch::Created { executions, .. } => executions[0].id.clone(),
            other => panic!("expected a newly-created post-merge batch, got {other:?}"),
        };
        (cycle_root_id, execution_id)
    }

    fn create_answer_agent_execution(db: &WorkDb, product_id: &str) -> (String, String) {
        const DOC_REPO: &str = "git@github.com:spinyfin/mono.git";
        const DOC_ARTIFACT: &str = "pr_doc:git@github.com:spinyfin/mono.git:main:docs/design.md";
        let investigation = db
            .create_investigation(
                boss_protocol::CreateInvestigationInput::builder()
                    .product_id(product_id)
                    .name("Investigate answer-agent terminal sweep")
                    .build(),
            )
            .unwrap();
        db.set_task_doc_pointer(&investigation.id, Some(DOC_REPO), Some("main"), Some("docs/design.md"))
            .unwrap();
        let comment = db
            .create_comment(CreateCommentInput {
                artifact_kind: "pr_doc".to_owned(),
                artifact_id: DOC_ARTIFACT.to_owned(),
                doc_version: "v1".to_owned(),
                anchor: boss_protocol::CommentAnchor {
                    exact: "the quoted text".to_owned(),
                    prefix: String::new(),
                    suffix: String::new(),
                },
                body: "why?".to_owned(),
                author: "operator".to_owned(),
                plain_text_projection_version: 0,
            })
            .unwrap();
        let execution = db.create_answer_agent_execution(&comment.id, DOC_REPO).unwrap();
        (comment.id, execution.id)
    }

    /// Raw UPDATE to drive an execution to a terminal status without a full
    /// running-run setup.
    fn force_execution_status(db: &WorkDb, execution_id: &str, status: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            rusqlite::params![execution_id, status],
        )
        .unwrap();
    }

    /// Raw UPDATE to stamp a `cube_lease_id` on an execution without a full
    /// `start_execution_run_on_host` setup — models a live worker still
    /// holding its cube workspace lease.
    fn force_cube_lease_id(db: &WorkDb, execution_id: &str, lease_id: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET cube_lease_id = ?2 WHERE id = ?1",
            rusqlite::params![execution_id, lease_id],
        )
        .unwrap();
    }

    /// Stub `CubeClient` that records every `force_release_lease` call;
    /// every other method is unreachable in this module's tests.
    #[derive(Default)]
    struct RecordingCubeClient {
        force_released: Mutex<Vec<(String, Option<String>)>>,
    }

    crate::stub_cube_client! { RecordingCubeClient {
        async fn force_release_lease(&self, lease_id: &str, reason: Option<&str>) -> anyhow::Result<()> {
            self.force_released
                .lock()
                .unwrap()
                .push((lease_id.to_owned(), reason.map(str::to_owned)));
            Ok(())
        }
    } }

    /// Register a live worker pane (activity `Spawning`, an alive PID) bound
    /// to `work_item_id` / `execution_id`.
    fn register_live_worker(
        live_states: &LiveWorkerStateRegistry,
        slot_id: u8,
        execution_id: &str,
        work_item_id: &str,
    ) {
        live_states.register_spawn(
            slot_id,
            execution_id,
            "claude-opus-4-8",
            std::process::id() as i32,
            Some(WorkItemBinding {
                work_item_id: work_item_id.to_owned(),
                work_item_name: "test chore".to_owned(),
                execution_id: execution_id.to_owned(),
            }),
        );
    }

    fn setup() -> (TempDir, Arc<WorkDb>, String) {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        (dir, Arc::new(db), product_id)
    }

    mod events;

    // ─── tests ───────────────────────────────────────────────────────────────

    /// The O'Brien regression: a live worker whose WORK ITEM is `done` (its
    /// execution still non-terminal — hung) is reaped, but only after the
    /// elapsed-time confirmation delay. The first pass records it; a pass
    /// after `DEFAULT_INTERVAL` has genuinely elapsed reaps it.
    #[tokio::test(start_paused = true)]
    async fn reaps_worker_whose_work_item_is_done() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "obrien");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 8, &execution_id, &work_item_id);

        // Work item goes done (PR merged); execution left non-terminal,
        // modelling the wedged worker.
        set_work_item_status(&db, &work_item_id, "done");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        // Pass 1: candidate observed, not yet reaped.
        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.reaped, 0, "first pass must only record the candidate");
        assert_eq!(first.pending_confirmation, 1);
        assert!(reaper.reaped().is_empty());
        assert!(sink.events().await.is_empty());

        // A pass run again immediately (no time elapsed) must NOT reap —
        // the confirmation delay is wall-clock time, not merely a second
        // call. This is the regression an event-triggered out-of-cycle pass
        // could otherwise race.
        let immediate = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(immediate.reaped, 0, "no reap before the confirmation delay has elapsed");
        assert!(reaper.reaped().is_empty());

        // Once a full DEFAULT_INTERVAL has genuinely elapsed, the candidate
        // is confirmed and reaped.
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(
            second.reaped, 1,
            "pass after the confirmation delay must reap the confirmed strand"
        );
        assert_eq!(reaper.reaped(), vec![execution_id.clone()]);

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "terminal_work_reconcile");
        assert_eq!(events[0].outcome, "ok");
        assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()));
        assert_eq!(events[0].details["reason"], "work_item_terminal");
        assert_eq!(events[0].details["slot_id"], 8);

        // Pass 3: the live state was torn down, so nothing remains to reap.
        let third = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(third.reaped, 0);
        assert_eq!(third.pending_confirmation, 0);
        assert_eq!(third.active_skipped, 0);
    }

    /// A post-merge review batch's cycle root is `done` by construction —
    /// the merge poller creates the batch in the same pass that marks the
    /// root merged — so a live `post_merge_reviewer` execution must never be
    /// treated as `work_item_terminal`.
    #[tokio::test]
    async fn does_not_reap_a_live_post_merge_reviewer_whose_cycle_root_is_done() {
        let (_dir, db, product_id) = setup();
        let (cycle_root_id, execution_id) = spawn_post_merge_reviewer(&db, &product_id);

        // The merge poller marks the cycle root done in the same pass it
        // creates the post-merge batch.
        set_work_item_status(&db, &cycle_root_id, "done");

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 5, &execution_id, &cycle_root_id);

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        for _ in 0..3 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(
                outcome.reaped, 0,
                "a live post-merge reviewer must never be reaped merely because its cycle root is done"
            );
        }
        assert!(reaper.reaped().is_empty());
        assert!(sink.events().await.is_empty());
    }

    /// The post-merge carve-out suppresses only `work_item_terminal` for a
    /// `done` cycle root. A confirmed-deleted root is still an orphan and
    /// must be reaped via `work_item_missing` — folding membership into
    /// `never_bound_work_item` would skip this recovery path entirely.
    #[tokio::test(start_paused = true)]
    async fn reaps_a_live_post_merge_reviewer_whose_cycle_root_was_deleted() {
        let (_dir, db, product_id) = setup();
        let (cycle_root_id, execution_id) = spawn_post_merge_reviewer(&db, &product_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 5, &execution_id, &cycle_root_id);

        db.delete_work_item(&cycle_root_id).unwrap();
        assert!(
            db.get_work_item(&cycle_root_id).is_err(),
            "precondition: the deleted cycle root must be unreachable via get_work_item"
        );

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.reaped, 0, "first pass must only record the candidate");
        assert_eq!(first.pending_confirmation, 1);
        assert!(reaper.reaped().is_empty());

        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(second.reaped, 1, "second pass must reap the confirmed orphan");
        assert_eq!(reaper.reaped(), vec![execution_id.clone()]);

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["reason"], "work_item_missing");
        assert_eq!(events[0].work_item_id.as_deref(), Some(cycle_root_id.as_str()));
    }

    /// A DB error looking up post-merge membership is inconclusive: skip
    /// this pass rather than treating the worker as "not a member", which
    /// would reap a live post-merge reviewer whose cycle root is `done`.
    #[tokio::test]
    async fn post_merge_membership_lookup_failure_is_conservative_skip() {
        let (_dir, db, product_id) = setup();
        let (cycle_root_id, execution_id) = spawn_post_merge_reviewer(&db, &product_id);
        set_work_item_status(&db, &cycle_root_id, "done");

        {
            let conn = db.connect().unwrap();
            conn.execute("DROP TABLE pr_review_batch_members", []).unwrap();
        }

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 5, &execution_id, &cycle_root_id);

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        for _ in 0..3 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(outcome.reaped, 0);
            assert_eq!(outcome.lookup_failed_skipped, 1);
        }
        assert!(reaper.reaped().is_empty());
        assert!(sink.events().await.is_empty());
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            boss_protocol::ExecutionStatus::Ready,
            "execution must be left untouched when membership lookup fails",
        );
    }

    /// A live worker whose EXECUTION is terminal (completion ran but the
    /// pane teardown never landed) is reaped after confirmation, even though
    /// its work item is not itself terminal.
    #[tokio::test(start_paused = true)]
    async fn reaps_worker_whose_execution_is_terminal() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "exec-terminal");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 3, &execution_id, &work_item_id);
        force_execution_status(&db, &execution_id, "completed");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;

        assert_eq!(second.reaped, 1);
        assert_eq!(reaper.reaped(), vec![execution_id]);
        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["reason"], "execution_terminal");
    }

    /// Answer agents are deliberately excluded from this generic reaper even
    /// after a comment is answered/resolved or deleted. Their completion sweep
    /// owns those states so it can use the answer-agent finalizer and surface
    /// a lost completion signal rather than silently releasing the slot.
    #[tokio::test]
    async fn leaves_answer_agents_for_their_completion_sweep() {
        for state in ["answering", "answered", "resolved", "missing"] {
            let (_dir, db, product_id) = setup();
            let (comment_id, execution_id) = create_answer_agent_execution(&db, &product_id);
            if state == "answering" {
                db.transition_comment_to_answering(&comment_id).unwrap();
            } else if state == "answered" {
                db.transition_comment_to_answering(&comment_id).unwrap();
                db.transition_comment_to_answered(&comment_id).unwrap();
            } else if state == "missing" {
                let conn = db.connect().unwrap();
                conn.execute("DELETE FROM work_comments WHERE id = ?1", [&comment_id])
                    .unwrap();
            } else {
                db.set_comment_status(&comment_id, state, Some("operator")).unwrap();
            }

            let live_states = Arc::new(LiveWorkerStateRegistry::new());
            register_live_worker(&live_states, 7, &execution_id, &comment_id);
            let reaper = RecordingReaper::new(live_states.clone(), true);
            let cube = RecordingCubeClient::default();
            let sink = Arc::new(RecordingDispatchEventSink::new());
            let teardown = TeardownRegistry::new();
            let mut seen = HashMap::new();

            let first = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            let second = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(first.active_skipped, 1, "{state} answer agent must be ignored");
            assert_eq!(second.active_skipped, 1, "{state} answer agent must stay ignored");
            assert!(
                reaper.reaped().is_empty(),
                "{state} answer agent must use its completion sweep"
            );
            assert!(
                sink.events().await.is_empty(),
                "{state} answer agent must not emit terminal-work events"
            );
        }
    }

    /// The "Seven" regression: a live worker whose bound work item ROW WAS
    /// DELETED (soft-deleted out from under it, e.g. by `boss task delete`)
    /// is reaped after the confirmation delay, its execution is marked
    /// `orphaned` (not just torn down at the pane level), and the emitted
    /// event carries `reason = "work_item_missing"` — distinct from the
    /// O'Brien `work_item_terminal` case, since the row isn't merely
    /// terminal, it no longer exists at all. Modelled on a review-kind
    /// chore whose parent task already went `done` (its PR merged) before
    /// the chore itself was deleted, matching the incident. Modelled on a
    /// review-kind chore whose parent task already went `done` (its PR
    /// merged) before a revision CHILD of that parent — bound to the live
    /// worker — was cascade-tombstoned by the parent's deletion, matching
    /// `delete_parent_cascades_to_revisions_and_restore_brings_them_back`
    /// (`work/tests/t01.rs`): the live worker is bound to the revision's id,
    /// not the parent's, and the parent's delete is what tombstones it.
    #[tokio::test(start_paused = true)]
    async fn reaps_worker_whose_bound_work_item_row_was_deleted() {
        let (_dir, db, product_id) = setup();
        let pr_url = "https://github.com/spinyfin/mono/pull/9001";
        let parent_id = create_active_chore(&db, &product_id, "parent coding task");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                rusqlite::params![parent_id, pr_url],
            )
            .unwrap();
        }
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&parent_id)
                    .description("Automated PR review found 4 finding(s)")
                    .build(),
                &checker,
            )
            .unwrap();
        let work_item_id = revision.id;
        let execution_id = create_execution(&db, &work_item_id);
        db.force_started_at_for_test(&execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 25, &execution_id, &work_item_id);

        // The PR merges (parent goes `done`), then the parent is deleted —
        // cascade-tombstoning the revision the live worker is bound to. The
        // exact failure mode the incident describes: `get_work_item` now
        // returns "unknown work item" for a worker that is still alive.
        set_work_item_status(&db, &parent_id, "done");
        db.delete_work_item(&parent_id).unwrap();
        assert!(
            db.get_work_item(&work_item_id).is_err(),
            "precondition: the cascade-deleted revision must be unreachable via get_work_item"
        );

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let lease_id = "lease-25";
        force_cube_lease_id(&db, &execution_id, lease_id);
        // A path that does not exist is provably empty, so the occupancy
        // gate does not swallow the missing recovery pointer. A live
        // tempfile would be UNKNOWN on a Linux sandbox whose /proc scan
        // hits an unreadable same-uid cwd, and that keep reason does not
        // file bookmark attention.
        let missing_workspace = {
            let dir = tempfile::tempdir().unwrap();
            dir.path().join("never-created").display().to_string()
        };
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET workspace_path = ?2 WHERE id = ?1",
                rusqlite::params![execution_id, missing_workspace],
            )
            .unwrap();
        }
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        // Pass 1: candidate observed, not yet reaped — mirrors the O'Brien
        // elapsed-time guard so a delete-then-immediately-torn-down-by-the-
        // deletion-path race isn't double-reaped.
        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.reaped, 0, "first pass must only record the candidate");
        assert_eq!(first.pending_confirmation, 1);
        assert!(reaper.reaped().is_empty());

        // Pass 2: confirmed once the confirmation delay has elapsed — reap
        // the pane/slot AND mark the execution orphaned (there is no other
        // path that would have done so, since the row is gone and no normal
        // completion ever fired).
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(second.reaped, 1, "second pass must reap the confirmed orphan");
        assert_eq!(reaper.reaped(), vec![execution_id.clone()]);

        let execution = db.get_execution(&execution_id).unwrap();
        assert_eq!(
            execution.status,
            boss_protocol::ExecutionStatus::Orphaned,
            "execution must be marked orphaned since deletion never tore it down",
        );

        // Reaping releases the lease too. No recovery pointer was recorded
        // for this fixture, so teardown cannot preserve anything: it says so
        // in an inspection warning and still returns the workspace.
        assert_eq!(cube.force_released.lock().unwrap().len(), 1);
        assert_eq!(execution.cube_lease_id.as_deref(), None);
        let items = db.list_attention_items(&execution_id).unwrap();
        assert!(items.iter().any(|item| item.kind == "preserved_work_needs_inspection"));
        assert!(
            items
                .iter()
                .all(|item| item.kind != crate::workspace_lease_release::LEASE_UNRELEASED_ATTENTION_KIND)
        );

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["reason"], "work_item_missing");
        assert_eq!(events[0].details["slot_id"], 25);
        assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()));
    }

    /// A live worker whose execution row exists (so the outer
    /// `get_execution` lookup succeeds) but whose `work_item_id` never
    /// resolves at all (garbage id, not merely a soft-deleted row) hits a
    /// `classify_id` failure inside `work_item_row_missing` too — this must
    /// fall back to the same conservative skip as any other unconfirmable
    /// lookup failure, not be treated as a confirmed-missing orphan.
    #[tokio::test]
    async fn lookup_failure_with_unclassifiable_work_item_id_is_conservative_skip() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "garbage-bound");
        let execution_id = create_execution(&db, &work_item_id);
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET work_item_id = 'not-a-real-work-item-id' WHERE id = ?1",
                rusqlite::params![execution_id],
            )
            .unwrap();
        }

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 9, &execution_id, "not-a-real-work-item-id");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        for _ in 0..3 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(outcome.reaped, 0);
            assert_eq!(outcome.active_skipped, 1);
        }
        assert!(reaper.reaped().is_empty());
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            boss_protocol::ExecutionStatus::Ready,
            "execution must be left untouched, not orphaned, on an unconfirmable lookup failure",
        );
    }

    /// The safety core: a live worker whose work item is `active` and whose
    /// execution is non-terminal is NEVER reaped, no matter how many passes
    /// run. This is the "do not reap an active worker" invariant.
    #[tokio::test]
    async fn never_reaps_active_worker() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "busy");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 2, &execution_id, &work_item_id);

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        for _ in 0..5 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(outcome.reaped, 0, "active worker must never be reaped");
            assert_eq!(outcome.active_skipped, 1);
        }
        assert!(reaper.reaped().is_empty());
        assert!(sink.events().await.is_empty());
    }

    /// A worker that is terminal on pass 1 but whose status flips back to
    /// active before pass 2 (a reopened task) is NOT reaped — the
    /// confirmation guard re-checks current terminality each pass rather
    /// than trusting stale memory.
    #[tokio::test]
    async fn does_not_reap_when_status_reverts_before_confirmation() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "flapper");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 5, &execution_id, &work_item_id);
        set_work_item_status(&db, &work_item_id, "done");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        // Pass 1: candidate recorded.
        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.pending_confirmation, 1);

        // Status reverts to active before the confirming pass.
        set_work_item_status(&db, &work_item_id, "active");

        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(second.reaped, 0, "reverted candidate must not be reaped");
        assert_eq!(second.active_skipped, 1);
        assert!(reaper.reaped().is_empty());
    }

    /// A DB lookup failure (execution row missing) is a conservative skip,
    /// never a reap.
    #[tokio::test]
    async fn lookup_failure_is_conservative_skip() {
        let (_dir, db, _product_id) = setup();

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        // Live state references an execution id that does not exist in the DB.
        register_live_worker(&live_states, 1, "exec-does-not-exist", "wi-missing");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        for _ in 0..3 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                &teardown,
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(outcome.reaped, 0);
            assert_eq!(outcome.lookup_failed_skipped, 1);
        }
        assert!(reaper.reaped().is_empty());
    }

    /// If a reap does not land (app unreachable — the live state stays), the
    /// strand remains a confirmed candidate and is reaped again on the next
    /// pass. Persistent retry is the desired behaviour for the O'Brien hang.
    #[tokio::test(start_paused = true)]
    async fn retries_reap_when_teardown_does_not_land() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "wedged");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 7, &execution_id, &work_item_id);
        set_work_item_status(&db, &work_item_id, "archived");

        // tear_down = false: the reap is recorded but the live state is left
        // in place, modelling an app that did not actually release the pane.
        let reaper = RecordingReaper::new(live_states.clone(), false);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await; // record
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let p2 = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await; // reap
        let p3 = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await; // retry

        assert_eq!(p2.reaped, 1);
        assert_eq!(p3.reaped, 1, "an un-landed reap must be retried next pass");
        assert_eq!(reaper.reaped(), vec![execution_id.clone(), execution_id]);
    }

    /// **The 2026-07-30 invariant.** An execution whose own completion
    /// teardown is in flight is never a reap candidate — *however long the
    /// teardown takes*. The point of the mark rather than a longer grace is
    /// exactly that no number of passes changes the answer, so this runs
    /// far more passes than the two-pass guard would need.
    #[tokio::test(start_paused = true)]
    async fn never_reaps_while_a_teardown_mark_is_held() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "mid-completion");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 3, &execution_id, &work_item_id);

        // Exactly the incident's state: the completion path has marked its
        // teardown, its terminalizing write has landed, and its pane is
        // still live because `release_pane` has not run yet.
        let teardown = Arc::new(TeardownRegistry::new());
        let guard = teardown.begin(&execution_id);
        force_execution_status(&db, &execution_id, "completed");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let mut seen = HashMap::new();

        for pass in 1..=10 {
            let outcome = run_one_pass(
                db.as_ref(),
                &live_states,
                &reaper,
                &cube,
                sink.as_ref(),
                teardown.as_ref(),
                Confirmation {
                    seen: &mut seen,
                    min_delay: DEFAULT_INTERVAL,
                },
            )
            .await;
            assert_eq!(
                outcome.reaped, 0,
                "pass {pass}: an in-flight teardown must never be reaped"
            );
            assert_eq!(outcome.teardown_in_flight_skipped, 1, "pass {pass}");
            assert_eq!(
                outcome.pending_confirmation, 0,
                "pass {pass}: a marked run must not even accumulate confirmation",
            );
        }
        assert!(reaper.reaped().is_empty());
        assert!(sink.events().await.is_empty());

        // Once teardown finishes without releasing the pane (the genuine
        // strand shape), the sweep resumes ownership — and, because the
        // marked passes were dropped from the carried-forward set, it still
        // takes a full confirmation delay.
        drop(guard);
        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            teardown.as_ref(),
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.reaped, 0, "the confirmation clock restarts after the mark clears");
        assert_eq!(first.pending_confirmation, 1);
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            teardown.as_ref(),
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(
            second.reaped, 1,
            "a strand left behind by a finished teardown is still reaped"
        );
        assert_eq!(reaper.reaped(), vec![execution_id]);
    }

    /// The mark must not become a way to leak a slot forever: a teardown
    /// that outlives its protection bound is a wedged teardown, which is
    /// exactly the strand this sweep exists to reclaim.
    #[tokio::test(start_paused = true)]
    async fn reaps_when_a_teardown_mark_outlives_its_protection_bound() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "wedged-teardown");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 6, &execution_id, &work_item_id);

        // A zero protection bound models a mark that is already overrun,
        // without the test having to sleep for the real ten minutes.
        let teardown = Arc::new(TeardownRegistry::with_max_protection(Duration::ZERO));
        let _guard = teardown.begin(&execution_id);
        force_execution_status(&db, &execution_id, "completed");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let mut seen = HashMap::new();

        let first = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            teardown.as_ref(),
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(first.teardown_in_flight_skipped, 0, "an overrun mark stops protecting");
        assert_eq!(first.pending_confirmation, 1);
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            teardown.as_ref(),
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(second.reaped, 1, "a wedged teardown must still be reclaimable");
        assert_eq!(reaper.reaped(), vec![execution_id]);
    }

    /// A reap kills the worker's process tree, so the sweep owns driver
    /// teardown for the run it just killed — on every reap reason, not only
    /// the `work_item_missing` one, and strictly after the reap so the
    /// process is already dead when driver credentials are adopted back.
    ///
    /// Single-threaded runtime: `driver_teardown`'s test hook counts calls
    /// in a thread-local.
    #[tokio::test(start_paused = true)]
    async fn reaping_a_strand_also_tears_down_driver_state() {
        let (_dir, db, product_id) = setup();
        let work_item_id = create_active_chore(&db, &product_id, "driver-state");
        let execution_id = create_execution(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_live_worker(&live_states, 11, &execution_id, &work_item_id);
        force_execution_status(&db, &execution_id, "completed");

        let reaper = RecordingReaper::new(live_states.clone(), true);
        let cube = RecordingCubeClient::default();
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let teardown = TeardownRegistry::new();
        let mut seen = HashMap::new();

        crate::driver_teardown::test_hooks::reset();
        run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(
            crate::driver_teardown::test_hooks::count(),
            0,
            "a pass that reaps nothing must not tear driver state down",
        );
        tokio::time::advance(DEFAULT_INTERVAL).await;
        let second = run_one_pass(
            db.as_ref(),
            &live_states,
            &reaper,
            &cube,
            sink.as_ref(),
            &teardown,
            Confirmation {
                seen: &mut seen,
                min_delay: DEFAULT_INTERVAL,
            },
        )
        .await;
        assert_eq!(second.reaped, 1);
        assert_eq!(
            crate::driver_teardown::test_hooks::count(),
            1,
            "the `execution_terminal` reap arm must tear driver state down too",
        );
    }
}
