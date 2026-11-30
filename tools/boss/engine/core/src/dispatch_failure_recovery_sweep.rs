//! Periodic reconciler that re-enqueues work items whose dispatch
//! failed terminally *before* a worker ever spawned.
//!
//! `record_pre_start_failure` already retries a pre-spawn dispatch
//! failure (cube repo ensure, workspace lease, host selection, change
//! create, run start) with backoff — `PRE_START_RETRY_DELAYS`, ~65s
//! total across 3 retries. When those are exhausted,
//! `WorkDb::bounce_dispatch_failed_to_backlog` parks the work item in
//! Backlog (`autostart = 0`, `dispatch_failed_reason` stamped) and
//! raises a `WorkAttentionItem` quoting the underlying error. That is
//! deliberately terminal from the scheduler's point of view: as
//! `request_execution_in_tx_with_live_check` documents, "automatic
//! re-dispatch sweeps (reconcile/rescan) never reach a work item
//! bounced by `bounce_dispatch_failed_to_backlog`... a human must
//! retry deliberately" — no periodic sweep ever revisited a bounced
//! row. That is fine for a genuinely broken dispatch target (bad repo
//! config, cancelled work), but it strands a work item whose failure
//! was merely transient (a flaky host, a momentary cube error) with no
//! self-healing story: `orphan_active_redispatch` / `cube_lease_auto_reap`
//! already provide that for failures *after* `run_started`, but nothing
//! played that role pre-spawn (2026-07-03 incident: a dispatch
//! failed pre-spawn, exhausted its retries, and sat parked for 45+
//! minutes with free worker slots available, until a human ran
//! `bossctl work start`).
//!
//! This sweep closes that gap. Every [`DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS`]
//! it looks for work items still bounced in Backlog and gives them
//! another shot via `WorkDb::reenable_and_request_execution_with_live_check`,
//! which re-enables autostart and requests a fresh execution atomically
//! in one transaction — the same round trip a human's own retry already
//! performs, but with no window where a `request_execution` failure can
//! strand the item with autostart flipped back on and no execution. A
//! churn guard
//! ([`DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD`] terminal
//! executions inside [`DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_WINDOW_SECS`])
//! stops the automatic retries once a work item keeps failing. From
//! then on it stays parked for the human, and the attention item raised
//! at the original bounce remains the escalation; this sweep does not
//! raise a second one on every skip.
//!
//! `crate::orphan_sweep`'s own churn guard also parks a work item through
//! this same `dispatch_failed_reason` representation
//! ([`crate::work::CHURN_GUARD_DISPATCH_FAILED_REASON`]), which makes such a
//! row a candidate here too. Applying this sweep's own looser 5-in-24h guard
//! to it would silently weaken the 3-in-1h contract that parked it in the
//! first place — this sweep would retry it after its 10-minute cooldown,
//! long before orphan_sweep's 1-hour trailing window has drained. So this
//! sweep reads each candidate's `dispatch_failed_reason` and, for a
//! churn-park row, applies orphan_sweep's own
//! [`crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD`]/
//! [`crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS`] instead of its
//! own — the 3-in-1h contract carries over unchanged rather than being
//! diluted by the representation change. For the same reason it also
//! re-applies orphan_sweep's time-independent
//! [`crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD`] to
//! such a row: that half exists because a slow failure loop outruns any
//! trailing window, and a 10-minute cooldown here would un-park a row the
//! moment it elapsed, re-creating the loop one cooldown at a time.
//!
//! `orphan_sweep` also parks a work item through this same representation
//! for a *deliberate* engine park
//! ([`crate::work::DELIBERATE_PARK_DISPATCH_FAILED_REASON`] — the worker
//! declared itself blocked, or the auto-nudge breaker gave up). Unlike a
//! churn park, that condition never eases on its own: it is a human decision
//! the worker explicitly asked for, not a dispatch-health signal this sweep
//! could plausibly re-evaluate. So a `deliberate_park` row is excluded from
//! this sweep's candidates entirely, with no churn-style cooldown or
//! threshold — only an explicit `bossctl work start` / kanban drag-to-Doing
//! may resume it, exactly the contract its underlying attention item already
//! carries. Retrying it here regardless of any churn count would silently
//! turn "wait for a human" back into "retry automatically", undoing the
//! whole point of the park.

use std::sync::Arc;
use std::time::Duration;

use boss_protocol::RequestExecutionInput;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::work::{
    CHURN_GUARD_DISPATCH_FAILED_REASON, DELIBERATE_PARK_DISPATCH_FAILED_REASON,
    DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD, DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_WINDOW_SECS,
    DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS, ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD,
    ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD, ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS, WorkDb,
};

/// Counts from one pass of the sweep; logged at `info` when non-zero.
#[derive(Debug, Default)]
pub struct DispatchFailureRecoverySweepOutcome {
    pub redispatched: usize,
    pub churn_skipped: usize,
    pub no_worker_skipped: usize,
    /// Candidates excluded because they carry
    /// `dispatch_failed_reason = DELIBERATE_PARK_DISPATCH_FAILED_REASON` —
    /// a human decision this sweep never auto-retries, regardless of churn
    /// count or cooldown. See the module doc.
    pub deliberate_park_excluded: usize,
}

impl crate::sweep_loop::SweepOutcome for DispatchFailureRecoverySweepOutcome {
    fn has_activity(&self) -> bool {
        self.redispatched > 0 || self.churn_skipped > 0
    }

    fn log(&self) {
        tracing::info!(
            redispatched = self.redispatched,
            churn_skipped = self.churn_skipped,
            no_worker_skipped = self.no_worker_skipped,
            deliberate_park_excluded = self.deliberate_park_excluded,
            "dispatch-failure recovery sweep: pass complete",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
/// Fires immediately on spawn so rows bounced while the engine was down
/// get a chance without waiting a full interval.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_work_sweep_loop(
        work_db,
        coordinator,
        dispatch_events,
        interval,
        |work_db, coordinator, dispatch_events| Box::pin(run_one_pass(work_db, coordinator, dispatch_events)),
    )
}

/// Run a single dispatch-failure-recovery sweep pass. Returns a summary
/// of what happened; callers may log it.
pub async fn run_one_pass(
    work_db: &WorkDb,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
) -> DispatchFailureRecoverySweepOutcome {
    run_one_pass_with_pr_checker(work_db, coordinator, dispatch_events, &crate::work::GhPrStateChecker).await
}

/// Testable entry point allowing callers to inject a [`crate::work::PrStateChecker`].
pub async fn run_one_pass_with_pr_checker(
    work_db: &WorkDb,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    pr_checker: &dyn crate::work::PrStateChecker,
) -> DispatchFailureRecoverySweepOutcome {
    let mut outcome = DispatchFailureRecoverySweepOutcome::default();

    // Fast-path: a fresh `ready` execution would just queue behind a
    // full pool, so skip the DB scan entirely when nothing is idle.
    if !coordinator.worker_pool().has_idle_worker().await {
        outcome.no_worker_skipped = 1;
        return outcome;
    }

    let candidates = match work_db.list_dispatch_failed_recovery_candidates(DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(
                ?err,
                "dispatch-failure recovery sweep: failed to list candidates; skipping pass"
            );
            return outcome;
        }
    };

    let now_epoch_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();

    // Snapshot of claimed execution ids across every pool, same shape
    // orphan_sweep uses, so a live execution is never mistaken for dead.
    let claimed = coordinator.all_claimed_execution_ids().await;

    for work_item_id in candidates {
        let dispatch_failed_reason = match work_db.get_dispatch_failed_reason(&work_item_id) {
            Ok(reason) => reason,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %work_item_id,
                    ?err,
                    "dispatch-failure recovery sweep: failed to read dispatch_failed_reason; skipping item",
                );
                continue;
            }
        };

        // A row `orphan_sweep` parked for a *deliberate* engine park (the
        // worker declared itself blocked, or the auto-nudge breaker gave up)
        // carries `dispatch_failed_reason = DELIBERATE_PARK_DISPATCH_FAILED_REASON`.
        // That is a human decision, not a dispatch-health condition — unlike
        // a churn park (handled below), no cooldown or threshold ever makes
        // it appropriate for this sweep to touch: only an explicit `bossctl
        // work start` / kanban drag-to-Doing may resume it. Excluded here
        // entirely, before any churn accounting, so it is never a candidate
        // for automatic retry regardless of how the churn count looks.
        if dispatch_failed_reason.as_deref() == Some(DELIBERATE_PARK_DISPATCH_FAILED_REASON) {
            outcome.deliberate_park_excluded += 1;
            continue;
        }

        // A row parked by `bounce_churn_guard_parked_to_backlog` carries
        // `dispatch_failed_reason = CHURN_GUARD_DISPATCH_FAILED_REASON`. Its
        // guard was orphan_sweep's tighter 3-in-1h contract, not this sweep's
        // looser 5-in-24h one — applying the looser threshold here would let
        // this sweep re-dispatch a row twice inside ~20 minutes before the
        // 3-in-1h guard it inherited ever gets a chance to stick. Use the
        // orphan sweep's own threshold/window for that reason so the
        // contract survives the churn park moving off `active` status onto
        // this representation.
        let is_churn_park = dispatch_failed_reason.as_deref() == Some(CHURN_GUARD_DISPATCH_FAILED_REASON);
        let (churn_threshold, churn_window_secs) = if is_churn_park {
            (
                ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD,
                ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS,
            )
        } else {
            (
                DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD,
                DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_WINDOW_SECS,
            )
        };
        let churn_cutoff = now_epoch_secs - churn_window_secs;

        let recent_terminal = match work_db.count_recent_terminal_executions(&work_item_id, churn_cutoff, None) {
            Ok(n) => n,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %work_item_id,
                    ?err,
                    "dispatch-failure recovery sweep: failed to count recent terminal executions; skipping item",
                );
                continue;
            }
        };
        // The consecutive half of orphan_sweep's guard is time-independent
        // by construction, so it must be re-applied here for the same
        // reason the windowed half is: this sweep's 10-minute cooldown is
        // shorter than any window, and a row parked for an unbroken streak
        // of dead runs would otherwise be un-parked by *this* sweep the
        // moment the cooldown elapsed — turning a park into a slower
        // redispatch loop instead of ending one. Only churn-park rows are
        // subject to it; a row parked for an ordinary pre-spawn dispatch
        // failure keeps this sweep's own looser contract.
        let consecutive_terminal = if is_churn_park {
            match work_db.list_consecutive_unproductive_terminal_execution_ids(&work_item_id) {
                Ok(ids) => ids.len() as i64,
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        ?err,
                        "dispatch-failure recovery sweep: failed to count consecutive terminal \
                         executions; skipping item",
                    );
                    continue;
                }
            }
        } else {
            0
        };
        let consecutive_tripped = consecutive_terminal >= ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD;
        if recent_terminal >= churn_threshold || consecutive_tripped {
            tracing::warn!(
                work_item_id = %work_item_id,
                recent_terminal,
                consecutive_terminal,
                consecutive_tripped,
                threshold = churn_threshold,
                window_secs = churn_window_secs,
                is_churn_park,
                "dispatch-failure recovery sweep: churn guard tripped; leaving parked for human attention",
            );
            outcome.churn_skipped += 1;
            continue;
        }

        let is_live = |exec_id: &str| claimed.contains(exec_id);
        let is_pr_review_candidate = work_db.primary_pr_awaits_review(&work_item_id).unwrap_or(false);
        let enqueued = if is_pr_review_candidate {
            work_db.retry_pr_review_after_dispatch_failure(&work_item_id, pr_checker)
        } else {
            work_db.reenable_and_request_execution_with_live_check(
                &work_item_id,
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .build(),
                is_live,
            )
        };
        let new_execution = match enqueued {
            Ok(Some(exec)) => exec,
            // Raced a human retry (or the row moved on) between listing
            // candidates and here — nothing left to do.
            Ok(None) => continue,
            Err(err) => {
                // The autostart re-enable and `request_execution` ran in
                // one transaction, so this rolled back together — the
                // item is left exactly as it was (autostart = 0,
                // dispatch_failed_reason still set), still a candidate
                // for the next pass, instead of stranded with
                // autostart = 1 and no execution.
                tracing::warn!(
                    work_item_id = %work_item_id,
                    ?err,
                    "dispatch-failure recovery sweep: failed to re-enqueue; leaving bounced for next pass",
                );
                continue;
            }
        };

        tracing::info!(
            work_item_id = %work_item_id,
            execution_id = %new_execution.id,
            "dispatch-failure recovery sweep: re-enqueuing work item after pre-spawn dispatch failure",
        );

        dispatch_events
            .emit(
                DispatchEvent::new(Stage::DispatchFailureRecoveryRedispatch, Outcome::Ok, &new_execution.id)
                    .with_work_item(&work_item_id)
                    .with_details(serde_json::json!({
                        "recent_terminal_executions": recent_terminal,
                    })),
            )
            .await;

        coordinator.kick();
        outcome.redispatched += 1;
    }

    outcome
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::dispatch_events::RecordingDispatchEventSink;
    use crate::sweep_loop::SweepOutcome;
    use crate::test_support::*;
    use crate::work::{CreateChoreInput, ExecutionStatus, WorkDb};

    // `NoopCube` and `NoopRunner` come from `crate::test_support::*`.

    fn create_bounced_chore(db: &WorkDb, product_id: &str) -> String {
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("test chore")
                    .build(),
            )
            .unwrap();
        assert!(
            db.bounce_dispatch_failed_to_backlog(&chore.id, "cube_workspace_lease_failed", "boom")
                .unwrap(),
            "bounce must apply to a fresh todo/autostart chore"
        );
        chore.id
    }

    /// Stamp `dispatch_failed_at` to `age_secs` in the past so the
    /// cooldown gate passes (or not, for the "too recent" test).
    fn make_failure_old(db: &WorkDb, work_item_id: &str, age_secs: i64) {
        let old_epoch = boss_engine_utils::epoch_time::now_epoch_secs() - age_secs;
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET dispatch_failed_at = ?2 WHERE id = ?1",
            rusqlite::params![work_item_id, old_epoch.to_string()],
        )
        .unwrap();
    }

    fn get_task(db: &WorkDb, work_item_id: &str) -> boss_protocol::Task {
        match db.get_work_item(work_item_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t,
            other => panic!("expected a task/chore work item, got {other:?}"),
        }
    }

    /// A bounced item whose failure is older than the cooldown gets
    /// re-enqueued: `autostart` flips back on, `dispatch_failed_reason`
    /// clears, and a fresh `ready` execution appears.
    #[tokio::test]
    async fn redispatches_bounced_item_past_cooldown() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 1, "should have re-enqueued the bounced item");

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "dispatch_failure_recovery_redispatch");
        assert_eq!(events[0].outcome, "ok");
        assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()));

        let task = get_task(&db, &work_item_id);
        assert!(task.autostart, "autostart must be re-enabled");
        assert!(
            task.dispatch_failed_reason.is_none(),
            "dispatch failure marker must clear"
        );

        let executions = db.list_executions(Some(&work_item_id)).unwrap();
        assert!(
            executions.iter().any(|e| e.status == ExecutionStatus::Ready),
            "expected a fresh ready execution after re-enqueue"
        );
    }

    /// A bounce still inside the cooldown window is left alone.
    #[tokio::test]
    async fn no_redispatch_before_cooldown_elapses() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        // Deliberately do NOT age dispatch_failed_at — it's "now".

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 0, "cooldown has not elapsed yet");
        assert!(sink.events().await.is_empty());

        let task = get_task(&db, &work_item_id);
        assert!(!task.autostart, "autostart must remain cleared during cooldown");
    }

    /// A task with no dispatch failure recorded is never touched.
    #[tokio::test]
    async fn ignores_healthy_todo_item() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("healthy chore")
                    .build(),
            )
            .unwrap();

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 0);
        assert!(sink.events().await.is_empty());
        let _ = chore;
    }

    /// Churn guard: a work item that keeps producing terminal executions
    /// is left parked for a human instead of being retried forever.
    #[tokio::test]
    async fn churn_guard_skips_repeatedly_failing_item() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
        for i in 0..DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD {
            db.insert_terminal_execution_for_test(&work_item_id, "chore_implementation", "failed", now_epoch - i)
                .unwrap();
        }

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.churn_skipped, 1, "churn guard should have fired");
        assert_eq!(outcome.redispatched, 0);
        assert!(sink.events().await.is_empty(), "no event on churn skip");

        let task = get_task(&db, &work_item_id);
        assert!(
            !task.autostart,
            "autostart must stay cleared once the churn guard trips"
        );
    }

    /// Regression: a row parked by `orphan_sweep`'s churn guard
    /// (`dispatch_failed_reason = CHURN_GUARD_DISPATCH_FAILED_REASON`) must
    /// keep its 3-in-1h contract even after this sweep's own looser
    /// 5-in-24h churn guard would otherwise let it through. Before the fix,
    /// `list_dispatch_failed_recovery_candidates` applied
    /// `DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD` (5) unconditionally,
    /// so a churn-parked row with only `ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD`
    /// (3) terminal executions would be re-dispatched here 10 minutes after
    /// being parked — defeating the guard that parked it.
    #[tokio::test]
    async fn churn_park_keeps_orphan_threshold_not_recovery_threshold() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("churn-parked chore")
                    .build(),
            )
            .unwrap();
        let work_item_id = chore.id;

        let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
        for i in 0..crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD {
            db.insert_terminal_execution_for_test(&work_item_id, "chore_implementation", "failed", now_epoch - i)
                .unwrap();
        }
        db.bounce_churn_guard_parked_to_backlog(
            &work_item_id,
            "orphan_sweep",
            3,
            &[],
            "terminal executions",
            crate::work::ChurnTrip::Window,
        );
        assert_eq!(
            get_task(&db, &work_item_id).dispatch_failed_reason.as_deref(),
            Some(crate::work::CHURN_GUARD_DISPATCH_FAILED_REASON),
            "setup must produce a churn-guard-parked row"
        );
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(
            outcome.churn_skipped, 1,
            "orphan sweep's 3-in-1h threshold must still apply to a churn-parked row"
        );
        assert_eq!(outcome.redispatched, 0);
        assert!(sink.events().await.is_empty());

        let task = get_task(&db, &work_item_id);
        assert!(
            !task.autostart,
            "a churn-parked row must stay parked, not be re-dispatched on the looser recovery threshold"
        );
    }

    /// Regression: a row `orphan_sweep` parked for a *deliberate* engine park
    /// (`dispatch_failed_reason = DELIBERATE_PARK_DISPATCH_FAILED_REASON`)
    /// must never be picked up by this sweep, no matter how old the park or
    /// how clean its churn count — unlike a churn park, there is no
    /// threshold at which retrying it automatically becomes correct. Only
    /// an explicit `bossctl work start` may resume it.
    #[tokio::test]
    async fn deliberate_park_is_never_auto_retried() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("deliberately parked chore")
                    .build(),
            )
            .unwrap();
        let work_item_id = chore.id;

        // Deliberately zero terminal executions: if this sweep's own churn
        // guard were the only thing standing between this row and a retry,
        // it would let it straight through — the exclusion must not depend
        // on churn count at all.
        db.bounce_deliberate_park_to_backlog(&work_item_id, "orphan_sweep", None);
        assert_eq!(
            get_task(&db, &work_item_id).dispatch_failed_reason.as_deref(),
            Some(crate::work::DELIBERATE_PARK_DISPATCH_FAILED_REASON),
            "setup must produce a deliberate-park-parked row"
        );
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(
            outcome.deliberate_park_excluded, 1,
            "a deliberate park must be excluded outright, not merely churn-skipped"
        );
        assert!(
            !outcome.has_activity(),
            "excluding an unchanged park is not log-worthy activity"
        );
        assert_eq!(outcome.churn_skipped, 0);
        assert_eq!(outcome.redispatched, 0, "a deliberate park must never be auto-retried");
        assert!(sink.events().await.is_empty());

        let task = get_task(&db, &work_item_id);
        assert!(
            !task.autostart,
            "a deliberately parked row must stay parked; only an explicit work start clears it"
        );
        assert_eq!(
            task.dispatch_failed_reason.as_deref(),
            Some(crate::work::DELIBERATE_PARK_DISPATCH_FAILED_REASON),
        );
    }

    /// A conflict revision whose attempt failed in workspace preparation is
    /// recovered only by the conflict-workspace probe. Respawning it here
    /// would repeat the same Cube refusal every pass and block that probe.
    #[tokio::test]
    async fn workspace_failed_conflict_revision_is_never_respawned() {
        use crate::work::ConflictResolutionInsertInput;
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let attempt = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: work_item_id.clone(),
                pr_url: "https://github.com/foo/bar/pull/42".into(),
                pr_number: 42,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                head_sha_before: Some("head".into()),
                base_sha_at_trigger: Some("base".into()),
            })
            .unwrap()
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &work_item_id)
            .unwrap();
        assert_eq!(
            db.list_dispatch_failed_recovery_candidates(DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS)
                .unwrap(),
            vec![work_item_id.clone()],
            "control: a live attempt leaves the bounced revision a candidate"
        );
        db.fail_conflict_workspace(&attempt.id, "cube refused").unwrap();

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        for _ in 0..2 {
            let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;
            assert_eq!(outcome.redispatched, 0);
        }
        assert!(db.list_executions(Some(&work_item_id)).unwrap().is_empty());
        assert!(!get_task(&db, &work_item_id).autostart);
    }

    /// If `request_execution` fails *after* autostart has been
    /// re-enabled, the whole re-enable-and-request must roll back
    /// together: the item is left exactly as it was before the sweep
    /// touched it (autostart cleared, dispatch_failed_reason still
    /// set), so it remains a candidate for the next pass instead of
    /// being stranded with autostart on and no execution.
    #[tokio::test]
    async fn rolls_back_autostart_when_request_execution_fails_after_reenable() {
        use boss_protocol::AddDependencyInput;

        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        // Gate the bounced chore on a still-incomplete prerequisite so
        // `request_execution_in_tx_with_live_check`'s gating check bails.
        let prereq = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("prereq chore")
                    .build(),
            )
            .unwrap();
        db.add_dependency(AddDependencyInput {
            dependent: work_item_id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(
            outcome.redispatched, 0,
            "gated request_execution must not count as redispatched"
        );
        assert!(
            sink.events().await.is_empty(),
            "no redispatch event on a rolled-back attempt"
        );

        let task = get_task(&db, &work_item_id);
        assert!(
            !task.autostart,
            "autostart re-enable must roll back alongside the failed request_execution"
        );
        assert!(
            task.dispatch_failed_reason.is_some(),
            "dispatch failure marker must still be set so the item remains a recovery candidate"
        );

        let executions = db.list_executions(Some(&work_item_id)).unwrap();
        assert!(
            !executions.iter().any(|e| e.status == ExecutionStatus::Ready),
            "no fresh execution should have been created"
        );
    }

    /// All worker slots busy → sweep returns early without touching the DB.
    #[tokio::test]
    async fn no_redispatch_when_all_workers_busy() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker("dummy-exec-id", None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 0);
        assert_eq!(outcome.no_worker_skipped, 1);
        assert!(sink.events().await.is_empty());
    }

    #[tokio::test]
    async fn pr_review_dispatch_failure_keeps_in_review_fails_batch_and_sweep_reenqueues() {
        use crate::work::{PrOpenState, PrStateChecker, ReviewBatchCreateInput, ReviewBatchMemberCreateInput};
        use boss_protocol::{
            ExecutionKind, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus,
            ReviewClassification, ReviewLanguageBucket, ReviewProfile, TaskStatus, WorkItemPatch,
        };

        struct OpenPrChecker;
        impl PrStateChecker for OpenPrChecker {
            fn check(&self, _pr_url: &str) -> anyhow::Result<PrOpenState> {
                Ok(PrOpenState::Open)
            }
        }

        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("pr-bound chore")
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/example/repo/pull/3983";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let review_exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Failed)
                    .repo_remote_url("git@example.com:example/repo.git")
                    .build(),
            )
            .unwrap();
        let (batch, _) = db
            .create_review_batch(
                ReviewBatchCreateInput::builder()
                    .cycle_root_id(chore.id.clone())
                    .pr_url(pr_url)
                    .pr_number(3983)
                    .phase(ReviewBatchPhase::PreMerge)
                    .base_sha("base-sha")
                    .target_sha("head-sha")
                    .classification(
                        ReviewClassification::builder()
                            .changed_files(vec!["tools/boss/engine/core/src/lib.rs".to_owned()])
                            .complexity_flags(vec![])
                            .has_production_code(true)
                            .metadata_missing(vec![])
                            .production_languages(vec![ReviewLanguageBucket::Rust])
                            .profile(ReviewProfile::Light)
                            .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                            .additions(1)
                            .deletions(0)
                            .build(),
                    )
                    .build(),
                &[ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("high")
                    .requested_driver("claude")
                    .resolved_model("claude-opus")
                    .role(ReviewBatchMemberRole::ClaudeReviewer)
                    .status(ReviewBatchMemberStatus::Pending)
                    .execution_id(review_exec.id.clone())
                    .build()],
            )
            .unwrap();

        assert!(
            db.fail_review_batch_for_dispatch_failure(
                &review_exec.id,
                "no_eligible_host",
                "local dispatch quarantined"
            )
            .unwrap()
        );
        assert!(
            db.bounce_dispatch_failed_to_backlog(&chore.id, "no_eligible_host", "local dispatch quarantined")
                .unwrap()
        );

        let after_bounce = get_task(&db, &chore.id);
        assert_eq!(after_bounce.status, TaskStatus::InReview, "must stay in_review");
        assert!(after_bounce.autostart, "autostart must not be cleared");
        assert_eq!(after_bounce.dispatch_failed_reason.as_deref(), Some("no_eligible_host"));
        let failed_batch = db.review_batch(&batch.id).unwrap().unwrap();
        assert_eq!(failed_batch.status, ReviewBatchStatus::Failed);

        make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome =
            run_one_pass_with_pr_checker(db.as_ref(), coordinator.clone(), sink.as_ref(), &OpenPrChecker).await;
        assert_eq!(outcome.redispatched, 1);

        let recovered = get_task(&db, &chore.id);
        assert_eq!(recovered.status, TaskStatus::InReview);
        assert!(recovered.dispatch_failed_reason.is_none());
        let executions = db.list_executions(Some(&chore.id)).unwrap();
        assert!(
            executions
                .iter()
                .any(|e| e.kind == ExecutionKind::PrReview && e.status == ExecutionStatus::Ready),
            "sweep must re-enqueue a ready PrReview execution"
        );
    }
}
