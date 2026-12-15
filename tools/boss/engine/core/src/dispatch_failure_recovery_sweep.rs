//! Cooldown recovery for dispatch failures before worker start.
//! Implementation failures park in Backlog with autostart disabled. PR-bound
//! primary items remain in Review and retry through batch admission, legacy
//! review admission, or the selected review-guide attempt as appropriate.
//! Failure stamps remain until a retry is admitted, a host is selected, or a
//! run starts. Deliberate parks require human action; churn parks retain the
//! orphan sweep window and consecutive-failure limits.

use std::sync::Arc;
use std::time::Duration;

use boss_protocol::RequestExecutionInput;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::work::{
    CHURN_GUARD_DISPATCH_FAILED_REASON, DELIBERATE_PARK_DISPATCH_FAILED_REASON,
    DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD, DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_WINDOW_SECS,
    DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS, EXECUTION_CANCELLED_DISPATCH_FAILED_REASON,
    ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD, ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD,
    ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS, WorkDb,
};

/// Counts from one pass of the sweep; logged at `info` when non-zero.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchFailureRecoverySweepOutcome {
    pub redispatched: usize,
    pub churn_skipped: usize,
    pub no_worker_skipped: usize,
    /// Candidates excluded because they carry
    /// `dispatch_failed_reason = DELIBERATE_PARK_DISPATCH_FAILED_REASON` —
    /// a human decision this sweep never auto-retries, regardless of churn
    /// count or cooldown. See the module doc.
    pub deliberate_park_excluded: usize,
    /// PR-review candidates whose retry admitted nothing, including admission
    /// holds and heads returned to normal admission after a push.
    pub review_not_admitted: usize,
    /// Candidates excluded because they carry
    /// `dispatch_failed_reason = EXECUTION_CANCELLED_DISPATCH_FAILED_REASON`
    /// — their governing execution was deliberately cancelled, which this
    /// sweep must never undo.
    pub execution_cancelled_excluded: usize,
}

impl crate::sweep_loop::SweepOutcome for DispatchFailureRecoverySweepOutcome {
    fn has_activity(&self) -> bool {
        self.redispatched > 0 || self.churn_skipped > 0 || self.review_not_admitted > 0
    }

    fn log(&self) {
        tracing::info!(
            redispatched = self.redispatched,
            churn_skipped = self.churn_skipped,
            no_worker_skipped = self.no_worker_skipped,
            deliberate_park_excluded = self.deliberate_park_excluded,
            review_not_admitted = self.review_not_admitted,
            execution_cancelled_excluded = self.execution_cancelled_excluded,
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

    // Reviews use their own pool, so a busy main pool must not prevent
    // recovery of a reviewer or guide when review capacity is available.
    let main_idle = coordinator.worker_pool().has_idle_worker().await;
    let review_idle = coordinator.review_worker_pool().has_idle_worker().await;
    if !main_idle && !review_idle {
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
        // A row parked because its governing execution was *cancelled*
        // (`park_work_item_after_cancel`) is a stop-until-asked decision in
        // exactly the same sense: the execution was explicitly cancelled,
        // and only an explicit `bossctl work start` / drag-to-Doing may
        // resume it. Retrying it here would silently undo the cancel.
        if dispatch_failed_reason.as_deref() == Some(EXECUTION_CANCELLED_DISPATCH_FAILED_REASON) {
            outcome.execution_cancelled_excluded += 1;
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

        let is_pr_review_candidate = match work_db.dispatch_failure_requires_review_recovery(&work_item_id) {
            Ok(owed) => owed,
            Err(err) => {
                tracing::warn!(work_item_id = %work_item_id, ?err, "failed to classify dispatch recovery");
                continue;
            }
        };
        // Re-enable only matches todo/active. A leftover stamp on
        // in_review/blocked cannot be recovered on that path, and
        // waiting for churn/idle/re-enable would leave it blocking
        // review admission. Release first; the Ok(None) call below
        // remains a race backstop if status moves after this check.
        if !is_pr_review_candidate && release_stranded_non_review_stamp(work_db, &work_item_id) {
            continue;
        }
        let recent_count = if is_pr_review_candidate {
            work_db.count_recent_review_dispatch_failures(&work_item_id, churn_cutoff)
        } else {
            work_db.count_recent_dispatch_failure_attempts(&work_item_id, churn_cutoff)
        };
        let recent_terminal = match recent_count {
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

        match work_db.is_deliberately_parked(&work_item_id) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %work_item_id,
                    ?err,
                    "dispatch-failure recovery sweep: cannot read park state; skipping item",
                );
                continue;
            }
        }

        let is_live = |exec_id: &str| claimed.contains(exec_id);
        if (is_pr_review_candidate && !review_idle) || (!is_pr_review_candidate && !main_idle) {
            outcome.no_worker_skipped += 1;
            continue;
        }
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
            // candidates and here, or a review's admission was deferred
            // (focus hold, capacity) or its PR head moved on. Persistent
            // stamped obligations need attention; retired or readmitted
            // roots have already cleared their stamp.
            Ok(None) => {
                if is_pr_review_candidate {
                    tracing::info!(
                        work_item_id = %work_item_id,
                        "dispatch-failure recovery sweep: review retry admitted nothing",
                    );
                    outcome.review_not_admitted += 1;
                    // Admission already explains transient capacity/focus holds;
                    // preserve that specific explanation instead of replacing it.
                    let explained = work_db
                        .list_attention_items_for_work_item(&work_item_id)
                        .unwrap_or_default()
                        .iter()
                        .any(|item| {
                            item.kind == crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND
                                && item.status == "open"
                        });
                    if (work_db.get_dispatch_failed_reason(&work_item_id).ok().flatten().is_some()
                        || work_db.dispatch_failed_review_guide_is_owed(&work_item_id).unwrap_or(false))
                        && !explained
                        && let Err(err) = work_db.upsert_refreshing_work_item_attention(
                            &work_item_id,
                            crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
                            "Review recovery needs attention",
                            "Review recovery could not admit a replacement. Check dispatch holds, review capacity, and guide source-capture errors; refresh a failed capture, or explicitly start a new review if the newest batch is already terminal.",
                        ) {
                            tracing::warn!(?err, "could not file review recovery attention");
                    }
                } else {
                    release_stranded_non_review_stamp(work_db, &work_item_id);
                }
                continue;
            }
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

/// Re-enable only matches todo/active. A leftover stamp on in_review or
/// blocked (from an earlier todo/active failure) cannot be recovered on
/// that path and would keep blocking review admission. Called before the
/// churn, idle, and re-enable steps, and again as a race backstop when
/// re-enable returns `Ok(None)`. Returns whether this owner was a
/// stranded non-review case. A remaining never-started failure stays on
/// the execution for an explicit retry.
fn release_stranded_non_review_stamp(work_db: &WorkDb, work_item_id: &str) -> bool {
    let owner = match work_db.get_work_item(work_item_id) {
        Ok(boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task)) => task,
        _ => return false,
    };
    if !matches!(
        owner.status,
        boss_protocol::TaskStatus::InReview | boss_protocol::TaskStatus::Blocked
    ) || owner.dispatch_failed_reason.is_none()
    {
        return false;
    }
    match work_db.clear_dispatch_failed_stamp(work_item_id) {
        Ok(true) => tracing::info!(
            work_item_id = %work_item_id,
            status = %owner.status,
            "dispatch-failure recovery sweep: cleared leftover stamp on an owner re-enable cannot recover",
        ),
        Ok(false) => {}
        Err(err) => tracing::warn!(
            work_item_id = %work_item_id,
            ?err,
            "dispatch-failure recovery sweep: failed to clear leftover non-review stamp",
        ),
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::dispatch_events::RecordingDispatchEventSink;
    use crate::sweep_loop::SweepOutcome;
    use crate::test_support::*;
    use crate::work::PreStartFailureOutcome;
    use crate::work::{CreateChoreInput, CreateExecutionInput, ExecutionStatus, TaskStatus, WorkDb, WorkItemPatch};
    use boss_protocol::ExecutionKind;

    // `NoopCube` and `NoopRunner` come from `crate::test_support::*`.

    struct UnavailableReviewCube;
    crate::stub_cube_client! { UnavailableReviewCube {
        async fn ensure_repo(&self, _origin: &str) -> anyhow::Result<boss_host_execution::types::CubeRepoHandle> {
            anyhow::bail!("repository host unavailable")
        }
    }}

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

    /// A blocked declaration parks the row even when no dispatch-failure stamp
    /// names it: neither the sweep nor the transactional re-enable may mint
    /// over it, and neither may resolve the park attention.
    #[tokio::test]
    async fn blocked_declaration_survives_recovery_sweep() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_bounced_chore(&db, &product_id);
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let execution = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Abandoned)
                    .build(),
            )
            .unwrap();
        let attention = db
            .create_attention_item(boss_protocol::CreateAttentionItemInput {
                execution_id: Some(execution.id.clone()),
                work_item_id: None,
                kind: crate::completion::NUDGE_BREAKER_ATTENTION_KIND.to_owned(),
                status: None,
                title: "Parked".to_owned(),
                body_markdown: "Needs a decision".to_owned(),
                resolved_at: None,
            })
            .unwrap();
        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), coordinator, sink.as_ref()).await;
        assert_eq!(outcome.redispatched, 0);
        assert!(sink.events().await.is_empty());
        assert!(
            db.reenable_and_request_execution_with_live_check(
                &work_item_id,
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .build(),
                |_| false,
            )
            .unwrap()
            .is_none()
        );
        assert!(db.is_deliberately_parked(&work_item_id).unwrap());
        assert_eq!(db.list_executions(Some(&work_item_id)).unwrap().len(), 1);
        let still_open: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_attention_items WHERE id = ?1 AND status = 'open'",
                [&attention.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still_open, 1, "an automatic sweep must not resolve the park attention");
    }

    /// A row parked because its governing execution was cancelled
    /// (`dispatch_failed_reason = EXECUTION_CANCELLED_DISPATCH_FAILED_REASON`)
    /// is a stop-until-asked decision exactly like a deliberate park: this
    /// sweep must never retry it, however old the stamp.
    #[tokio::test]
    async fn execution_cancelled_park_is_never_auto_retried() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("cancelled chore")
                    .build(),
            )
            .unwrap();
        let work_item_id = chore.id;
        let execution = create_ready_chore_execution(&db, work_item_id.clone());
        db.cancel_execution(&execution.id).unwrap();
        assert_eq!(
            get_task(&db, &work_item_id).dispatch_failed_reason.as_deref(),
            Some(crate::work::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON),
            "setup must produce a cancel-parked row"
        );
        make_failure_old(&db, &work_item_id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let outcome = run_one_pass(db.as_ref(), coordinator.clone(), sink.as_ref()).await;

        assert_eq!(outcome.execution_cancelled_excluded, 1);
        assert_eq!(outcome.redispatched, 0, "a cancel park must never be auto-retried");
        assert!(!outcome.has_activity());
        assert!(sink.events().await.is_empty());
        let task = get_task(&db, &work_item_id);
        assert!(!task.autostart);
        assert_eq!(
            task.dispatch_failed_reason.as_deref(),
            Some(crate::work::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON),
        );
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
    async fn guide_retry_exhaustion_stamps_owner_and_sweep_recovers_on_same_build() {
        assert_guide_recovery_with_newer_ci(false).await;
        assert_guide_recovery_with_newer_ci(true).await;
    }

    async fn assert_guide_recovery_with_newer_ci(clear_stamp: bool) {
        use crate::work::{FakePrStateChecker, PrOpenState};
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "guide host outage");
        db.update_work_item(
            &root,
            boss_protocol::WorkItemPatch::builder()
                .status("active")
                .pr_url("https://github.com/acme/widget/pull/9")
                .build(),
        )
        .unwrap();
        let (series, comparison) = seed_review_guide_series(&db, &root);
        let attempt = db
            .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
            .unwrap();
        let execution = db
            .create_pr_review_guide_execution(&comparison, TEST_REPO_REMOTE_URL)
            .unwrap();
        db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
            .unwrap();
        insert_host_capability(&db, "local", "driver=claude", "auto");
        let db = Arc::new(db);
        let failing = Arc::new(
            ExecutionCoordinator::new(
                db.clone(),
                boss_execution_contracts::WorkerPool::new(1),
                Arc::new(UnavailableReviewCube),
                Arc::new(NoopRunner),
            )
            .with_pre_start_retry_delays(vec![]),
        );
        let worker = failing
            .review_worker_pool()
            .claim_worker(&execution.id, None)
            .await
            .unwrap();
        assert!(
            failing
                .schedule_execution_for_test(&execution, &worker, crate::coordinator::DispatchAdmission::Queued)
                .await
                .is_err()
        );
        let owner = get_task(&db, &root);
        assert_eq!(owner.status, boss_protocol::TaskStatus::Active);
        assert!(owner.dispatch_failed_reason.is_some());
        assert_eq!(
            db.count_recent_terminal_executions(&root, 0, None).unwrap(),
            1,
            "comparison-owned guide failures must count against the owner's churn limit"
        );
        assert!(
            db.pr_review_guide_attempt_for_execution(&execution.id)
                .unwrap()
                .unwrap()
                .failed_pre_start
        );
        let newer_ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(root.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Failed)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET created_at = CAST(strftime('%s','now') AS INTEGER) + 1 WHERE id = ?1",
                [&newer_ci.id],
            )
            .unwrap();
        if clear_stamp {
            db.record_pre_start_host(&newer_ci.id, "local").unwrap();
            assert!(get_task(&db, &root).dispatch_failed_reason.is_none());
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE pr_review_guide_attempts SET finished_at = '1' WHERE id = ?1",
                    [&attempt.id],
                )
                .unwrap();
        }
        make_failure_old(&db, &root, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let sink = RecordingDispatchEventSink::new();
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator
            .worker_pool()
            .claim_worker("main-slot-occupied", None)
            .await
            .unwrap();
        let outcome =
            run_one_pass_with_pr_checker(&db, coordinator, &sink, &FakePrStateChecker::always(PrOpenState::Open)).await;
        assert_eq!(outcome.redispatched, 1);
        let guides: Vec<_> = db
            .list_executions(Some(&root))
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == boss_protocol::ExecutionKind::PrReviewGuide && e.status == ExecutionStatus::Ready)
            .collect();
        assert_eq!(guides.len(), 1);
        assert_ne!(guides[0].id, execution.id);
        assert_eq!(guides[0].kind, boss_protocol::ExecutionKind::PrReviewGuide);
        assert_eq!(guides[0].work_item_id, comparison);
        assert!(get_task(&db, &root).dispatch_failed_reason.is_none());
        assert_eq!(get_task(&db, &root).status, boss_protocol::TaskStatus::Active);
    }

    #[tokio::test]
    async fn closed_pr_recovery_retires_candidate_instead_of_retrying_every_pass() {
        use crate::work::{FakePrStateChecker, PrOpenState};
        for state in [PrOpenState::Merged, PrOpenState::ClosedUnmerged] {
            let (_dir, db) = open_db();
            let id = create_bounced_chore(&db, &create_product(&db));
            db.update_work_item(
                &id,
                boss_protocol::WorkItemPatch::builder()
                    .status("in_review")
                    .pr_url("https://github.com/acme/widget/pull/9")
                    .build(),
            )
            .unwrap();
            make_failure_old(&db, &id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
            let db = Arc::new(db);
            let coordinator = make_coordinator(db.clone(), 1);
            let sink = RecordingDispatchEventSink::new();
            for _ in 0..2 {
                let outcome = run_one_pass_with_pr_checker(
                    &db,
                    coordinator.clone(),
                    &sink,
                    &FakePrStateChecker::always(state.clone()),
                )
                .await;
                assert_eq!(outcome.redispatched, 0);
            }
            assert!(db.list_executions(Some(&id)).unwrap().is_empty());
            assert!(get_task(&db, &id).dispatch_failed_reason.is_none());
            assert!(!db.list_dispatch_failed_recovery_candidates(0).unwrap().contains(&id));
        }
    }

    #[tokio::test]
    async fn review_recovery_waits_for_the_review_pool_even_when_main_is_idle() {
        use crate::work::{FakePrStateChecker, PrOpenState};
        let (_dir, db) = open_db();
        let id = create_bounced_chore(&db, &create_product(&db));
        db.update_work_item(
            &id,
            boss_protocol::WorkItemPatch::builder()
                .status("in_review")
                .pr_url("https://github.com/acme/widget/pull/9")
                .build(),
        )
        .unwrap();
        make_failure_old(&db, &id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let pool = coordinator.review_worker_pool();
        let mut occupied = 0;
        while pool
            .claim_worker(&format!("busy-review-{occupied}"), None)
            .await
            .is_some()
        {
            occupied += 1;
        }
        assert!(occupied > 0);
        let sink = RecordingDispatchEventSink::new();
        let outcome =
            run_one_pass_with_pr_checker(&db, coordinator, &sink, &FakePrStateChecker::always(PrOpenState::Open)).await;
        assert_eq!(outcome.redispatched, 0);
        assert_eq!(outcome.no_worker_skipped, 1);
        assert!(db.list_executions(Some(&id)).unwrap().is_empty());
        assert!(get_task(&db, &id).dispatch_failed_reason.is_some());
    }

    #[tokio::test]
    async fn pr_review_dispatch_failure_keeps_in_review_fails_batch_and_sweep_reenqueues() {
        use crate::work::{PrOpenState, PrStateChecker, ReviewBatchCreateInput, ReviewBatchDispatch};
        use boss_protocol::{
            ExecutionKind, ReviewBatchMemberRole, ReviewBatchPhase, ReviewBatchStatus, ReviewClassification,
            ReviewLanguageBucket, ReviewProfile, TaskStatus, WorkItemPatch,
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

        let dispatch = db
            .create_pre_merge_review_batch(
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
                "git@github.com:spinyfin/mono.git",
            )
            .unwrap();
        let ReviewBatchDispatch::Created {
            batch,
            executions: original,
        } = dispatch
        else {
            panic!("expected initial batch");
        };
        let review_exec = &original[0];
        assert!(original.len() > 1, "test must exercise sibling reviewers");
        insert_host_capability(&db, "local", "driver=claude", "auto");
        insert_host_capability(&db, "local", "driver=codex", "auto");

        let db = Arc::new(db);
        let failing = Arc::new(
            ExecutionCoordinator::new(
                db.clone(),
                boss_execution_contracts::WorkerPool::new(1),
                Arc::new(UnavailableReviewCube),
                Arc::new(NoopRunner),
            )
            .with_pre_start_retry_delays(vec![]),
        );
        let worker = failing
            .review_worker_pool()
            .claim_worker(&review_exec.id, None)
            .await
            .unwrap();
        assert!(
            failing
                .schedule_execution_for_test(review_exec, &worker, crate::coordinator::DispatchAdmission::Queued)
                .await
                .is_err()
        );
        for execution in &original {
            assert!(
                db.get_execution(&execution.id).unwrap().status.is_terminal(),
                "failed batch must settle every never-started sibling"
            );
        }

        let after_bounce = get_task(&db, &chore.id);
        assert_eq!(after_bounce.status, TaskStatus::InReview, "must stay in_review");
        assert!(after_bounce.autostart, "autostart must not be cleared");
        assert_eq!(
            after_bounce.dispatch_failed_reason.as_deref(),
            Some("cube_repo_ensure_failed")
        );
        let newer_ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Failed)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET created_at = CAST(strftime('%s','now') AS INTEGER) + 1 WHERE id = ?1",
                [&newer_ci.id],
            )
            .unwrap();
        let failed_batch = db.review_batch(&batch.id).unwrap().unwrap();
        assert_eq!(failed_batch.status, ReviewBatchStatus::Failed);

        make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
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
        let batches = db.review_batches_for_cycle_root(&chore.id).unwrap();
        assert_eq!(batches.len(), 2);
        let replacement = &batches[0];
        assert_eq!(replacement.generation, batch.generation + 1);
        assert_eq!(replacement.target_sha, batch.target_sha);
        assert_eq!(replacement.base_sha, batch.base_sha);
        let members = db.review_batch_members(&replacement.id).unwrap();
        assert_eq!(members.len(), original.len());
        assert!(members.iter().all(|m| m.execution_id.is_some()));
        assert!(
            !members.iter().any(|m| m.role == ReviewBatchMemberRole::Supervisor),
            "supervisor must wait for reviewer quorum"
        );
        assert_eq!(replacement.status, ReviewBatchStatus::Collecting);
        for member in members {
            let execution_id = member.execution_id.unwrap();
            let payload = serde_json::json!({
                "batch_id": replacement.id, "target_sha": replacement.target_sha,
                "report": {"batch_id": replacement.id, "pr_url": pr_url,
                    "target_sha": replacement.target_sha, "phase": "pre_merge", "summary": "Clean",
                    "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
                    "findings": []}
            })
            .to_string();
            db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &chore.id,
                kind: boss_protocol::ProposalKind::ReviewReport,
                payload_json: &payload,
                idempotency_key: &execution_id,
            })
            .unwrap()
            .unwrap();
        }
        assert!(
            db.review_batch_members(&replacement.id)
                .unwrap()
                .iter()
                .any(|m| m.role == ReviewBatchMemberRole::Supervisor && m.execution_id.is_some()),
            "replacement reports must consolidate through a supervisor after quorum"
        );
    }

    #[tokio::test]
    async fn outage_across_the_automatic_generation_budget_still_gets_a_review_after_hosts_return() {
        use crate::work::{FakePrStateChecker, PrOpenState, ReviewBatchCreateInput, ReviewBatchDispatch};
        use boss_protocol::{
            ReviewBatchPhase, ReviewBatchStatus, ReviewClassification, ReviewLanguageBucket, ReviewProfile, TaskStatus,
            WorkItemPatch,
        };

        struct NoReadmission;
        #[async_trait::async_trait]
        impl boss_observation_contracts::ReviewBatchEnqueuer for NoReadmission {
            async fn enqueue(
                &self,
                _: &WorkDb,
                _: &str,
                _: &str,
                _: &str,
                _: usize,
            ) -> anyhow::Result<ReviewBatchDispatch> {
                panic!("the poller must not admit a stamped outage root")
            }
        }
        let (_dir, db) = open_db();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(create_product(&db))
                    .name("outage chore")
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/example/repo/pull/4001";
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(chore.id.clone())
            .pr_url(pr_url)
            .pr_number(4001)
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
            .build();
        let ReviewBatchDispatch::Created { executions, .. } = db
            .create_pre_merge_review_batch(input.clone(), "git@github.com:spinyfin/mono.git")
            .unwrap()
        else {
            panic!("expected initial batch");
        };
        insert_host_capability(&db, "local", "driver=claude", "auto");
        insert_host_capability(&db, "local", "driver=codex", "auto");
        let fail = |db: &WorkDb, execution_id: &str| {
            db.fail_review_batch_for_dispatch_failure(execution_id, "no_eligible_host", "down")
                .unwrap();
            db.bounce_dispatch_failed_to_backlog(&chore.id, "no_eligible_host", "down")
                .unwrap();
            make_failure_old(db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        };
        // Generation one fails; the deferred-admission poller leaves the
        // stamped root to the sweep.
        fail(&db, &executions[0].id);
        let db = Arc::new(db);
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let sink = RecordingDispatchEventSink::new();
        let batch_id = db.review_batches_for_cycle_root(&chore.id).unwrap().remove(0).id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_batches SET status = 'completed' WHERE id = ?1",
                [&batch_id],
            )
            .unwrap();
        for _ in 0..2 {
            let outcome = run_one_pass_with_pr_checker(&db, make_coordinator(db.clone(), 1), &sink, &checker).await;
            assert_eq!(outcome.review_not_admitted, 1);
            assert_eq!(
                db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
                    .unwrap()
                    .len(),
                1
            );
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_batches SET status = 'failed' WHERE id = ?1",
                [&batch_id],
            )
            .unwrap();
        // The outage continues through generations two and three, which is
        // past the automatic budget of two.
        for generation in 2..=3 {
            assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
            let poller = crate::merge_poller::test_support::sweep_deferred_review_admission(&db, &NoReadmission).await;
            assert_eq!(poller.review_admission_recovered, 0);
            let coordinator = make_coordinator(db.clone(), 1);
            let outcome = run_one_pass_with_pr_checker(&db, coordinator, &sink, &checker).await;
            assert_eq!(outcome.redispatched, 1, "generation {generation} must be admitted");
            assert!(
                db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
                    .unwrap()
                    .is_empty()
            );
            let newest = db.review_batches_for_cycle_root(&chore.id).unwrap().remove(0);
            assert_eq!(newest.generation, generation);
            let member = db.review_batch_members(&newest.id).unwrap().remove(0);
            fail(&db, member.execution_id.as_deref().unwrap());
        }
        // Hosts return: the next pass admits a review that can run.
        let coordinator = make_coordinator(db.clone(), 1);
        let outcome = run_one_pass_with_pr_checker(&db, coordinator, &sink, &checker).await;
        assert_eq!(outcome.redispatched, 1);
        let newest = db.review_batches_for_cycle_root(&chore.id).unwrap().remove(0);
        assert_eq!(newest.generation, 4);
        assert_ne!(newest.status, ReviewBatchStatus::Failed);
        assert_eq!(get_task(&db, &chore.id).status, TaskStatus::InReview);
        assert!(get_task(&db, &chore.id).dispatch_failed_reason.is_none());

        struct MovedHead;
        impl crate::work::PrStateChecker for MovedHead {
            fn check(&self, _: &str) -> anyhow::Result<PrOpenState> {
                Ok(PrOpenState::Open)
            }
            fn inspect(&self, _: &str) -> anyhow::Result<crate::work::PrInspect> {
                Ok(crate::work::PrInspect {
                    open_state: PrOpenState::Open,
                    head_sha: Some("new-head".into()),
                    head_ref_name: None,
                })
            }
        }
        let member = db.review_batch_members(&newest.id).unwrap().remove(0);
        fail(&db, member.execution_id.as_deref().unwrap());
        let outcome = run_one_pass_with_pr_checker(&db, make_coordinator(db.clone(), 1), &sink, &MovedHead).await;
        assert_eq!(outcome.review_not_admitted, 1);
        assert!(get_task(&db, &chore.id).dispatch_failed_reason.is_none());
        assert!(
            db.list_tasks_awaiting_pre_merge_review_admission()
                .unwrap()
                .iter()
                .any(|candidate| candidate.task_id == chore.id)
        );
        let mut fresh = input;
        fresh.target_sha = "new-head".into();
        let ReviewBatchDispatch::Created { batch, .. } = db
            .create_pre_merge_review_batch(fresh, "git@github.com:spinyfin/mono.git")
            .unwrap()
        else {
            panic!("moved head must admit a fresh review")
        };
        assert_eq!(batch.target_sha, "new-head");
    }

    /// A PR-bound CI-remediation start failure is stamped without moving to
    /// Review, and the sweep re-queues that remediation instead of minting a
    /// review batch.
    #[tokio::test]
    async fn pr_bound_ci_remediation_failure_is_requeued_not_reviewed() {
        assert_failed_ci_remediation_requeued("todo").await;
    }

    #[tokio::test]
    async fn active_pr_bound_ci_remediation_failure_is_requeued_not_reviewed() {
        assert_failed_ci_remediation_requeued("active").await;
    }

    async fn assert_failed_ci_remediation_requeued(task_status: &str) {
        let (_dir, db) = open_db();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(create_product(&db))
                    .name("ci rem chore")
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some(task_status.to_owned()),
                pr_url: Some("https://github.com/test/repo/pull/77".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        db.claim_execution_for_dispatch(&ci.id).unwrap();
        let (failed, _, outcome) = db
            .record_pre_start_failure(&ci.id, "worker-1", None, "no eligible host", &[])
            .unwrap();
        assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));
        assert_eq!(failed.status, ExecutionStatus::Failed);
        assert!(
            db.bounce_dispatch_failed_to_backlog_for_kind(
                &chore.id,
                "no_eligible_host",
                "down",
                Some(ExecutionKind::CiRemediation),
            )
            .unwrap()
        );
        make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), coordinator, sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 1);
        assert_eq!(outcome.review_not_admitted, 0);
        let task = get_task(&db, &chore.id);
        let expected = if task_status == "todo" {
            TaskStatus::Todo
        } else {
            TaskStatus::Active
        };
        assert_eq!(task.status, expected);
        assert!(task.dispatch_failed_reason.is_none());
        assert!(db.review_batches_for_cycle_root(&chore.id).unwrap().is_empty());
        let executions = db.list_executions(Some(&chore.id)).unwrap();
        let newest_live = executions
            .iter()
            .find(|execution| !execution.status.is_terminal())
            .expect("a dispatchable execution must exist");
        assert_eq!(newest_live.kind, ExecutionKind::CiRemediation);
        assert_eq!(newest_live.id, ci.id, "the failed attempt is retried in place");
        assert!(
            !executions
                .iter()
                .any(|execution| execution.kind == ExecutionKind::PrReview)
        );
        assert_eq!(newest_live.pre_start_failure_count, 0);
        assert!(newest_live.dispatch_not_before.is_none());
        assert!(newest_live.last_error.is_none());
        for attempt in 2..=DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD {
            db.claim_execution_for_dispatch(&ci.id).unwrap();
            let (_, _, retry) = db
                .record_pre_start_failure(&ci.id, "worker-1", None, "still down", &[std::time::Duration::ZERO])
                .unwrap();
            assert!(matches!(retry, PreStartFailureOutcome::Retry { .. }));
            db.claim_execution_for_dispatch(&ci.id).unwrap();
            let (_, _, failure) = db
                .record_pre_start_failure(&ci.id, "worker-1", None, "still down", &[std::time::Duration::ZERO])
                .unwrap();
            assert!(matches!(failure, PreStartFailureOutcome::PermanentFail));
            db.bounce_dispatch_failed_to_backlog_for_kind(
                &chore.id,
                "no_eligible_host",
                "down",
                Some(ExecutionKind::CiRemediation),
            )
            .unwrap();
            make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
            assert_eq!(
                db.count_recent_dispatch_failure_attempts(&chore.id, 0).unwrap(),
                attempt
            );
            let outcome = run_one_pass(&db, make_coordinator(db.clone(), 1), sink.as_ref()).await;
            if attempt < DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD {
                assert_eq!(outcome.redispatched, 1);
            } else {
                assert_eq!(outcome.redispatched, 0);
                assert_eq!(outcome.churn_skipped, 1);
                assert_eq!(db.get_execution(&ci.id).unwrap().status, ExecutionStatus::Failed);
            }
        }
    }

    /// A stamp applied while todo/active and later moved to in_review cannot
    /// be recovered by re-enable. The leftover stamp must be cleared so it
    /// does not block review admission on every later pass.
    #[tokio::test]
    async fn stamped_in_review_owner_with_failed_ci_clears_leftover_stamp() {
        let (_dir, db) = open_db();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(create_product(&db))
                    .name("stamped then reviewed")
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                pr_url: Some("https://github.com/test/repo/pull/88".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        db.claim_execution_for_dispatch(&ci.id).unwrap();
        let (_, _, outcome) = db
            .record_pre_start_failure(&ci.id, "worker-1", None, "no eligible host", &[])
            .unwrap();
        assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));
        assert!(
            db.bounce_dispatch_failed_to_backlog_for_kind(
                &chore.id,
                "no_eligible_host",
                "down",
                Some(ExecutionKind::CiRemediation),
            )
            .unwrap()
        );
        assert!(get_task(&db, &chore.id).dispatch_failed_reason.is_some());
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        db.upsert_refreshing_work_item_attention(
            &chore.id,
            crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
            "Review waiting for admission",
            "No pre-merge batch yet; ordinary admission uses this marker.",
        )
        .unwrap();
        assert!(db.review_batches_for_cycle_root(&chore.id).unwrap().is_empty());

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), coordinator, sink.as_ref()).await;

        assert_eq!(outcome.redispatched, 0);
        assert!(get_task(&db, &chore.id).dispatch_failed_reason.is_none());
        assert_eq!(get_task(&db, &chore.id).status, TaskStatus::InReview);
        assert_eq!(db.get_execution(&ci.id).unwrap().status, ExecutionStatus::Failed);
        assert!(
            !db.list_dispatch_failed_recovery_candidates(0)
                .unwrap()
                .contains(&chore.id)
        );
        assert_eq!(
            db.list_open_attention_items_of_kind(crate::work::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
                .unwrap()
                .iter()
                .filter(|item| item.work_item_id.as_deref() == Some(chore.id.as_str()))
                .count(),
            1,
            "stamp-only cleanup must leave the deferred-admission marker open"
        );
        assert!(
            db.list_tasks_awaiting_pre_merge_review_admission()
                .unwrap()
                .iter()
                .any(|candidate| candidate.task_id == chore.id || candidate.cycle_root_id == chore.id),
            "in_review owner with no batch must remain a pre-merge admission candidate"
        );
    }

    /// A leftover stamp on in_review must be released before the churn
    /// guard, even when recent terminal executions would otherwise skip
    /// the item and leave the stamp blocking review admission.
    #[tokio::test]
    async fn stamped_in_review_owner_clears_leftover_stamp_despite_churn_guard() {
        let (_dir, db) = open_db();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(create_product(&db))
                    .name("stamped in review under churn")
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                pr_url: Some("https://github.com/test/repo/pull/89".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let ci = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        db.claim_execution_for_dispatch(&ci.id).unwrap();
        let (_, _, outcome) = db
            .record_pre_start_failure(&ci.id, "worker-1", None, "no eligible host", &[])
            .unwrap();
        assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));
        assert!(
            db.bounce_dispatch_failed_to_backlog_for_kind(
                &chore.id,
                "no_eligible_host",
                "down",
                Some(ExecutionKind::CiRemediation),
            )
            .unwrap()
        );
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        make_failure_old(&db, &chore.id, DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS + 60);
        let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
        for i in 0..DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD {
            db.insert_terminal_execution_for_test(&chore.id, "chore_implementation", "failed", now_epoch - i)
                .unwrap();
        }

        let db = Arc::new(db);
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), coordinator, sink.as_ref()).await;

        assert_eq!(
            outcome.churn_skipped, 0,
            "stamp release must run before the churn guard"
        );
        assert_eq!(outcome.redispatched, 0);
        assert!(get_task(&db, &chore.id).dispatch_failed_reason.is_none());
        assert_eq!(get_task(&db, &chore.id).status, TaskStatus::InReview);
    }
}
