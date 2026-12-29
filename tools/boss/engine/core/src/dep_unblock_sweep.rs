//! Periodic safety-net sweeper for dependency-blocked work items.
//!
//! ## Why this exists
//!
//! The primary unblock path is event-driven: when a prerequisite
//! transitions to a satisfied status (`done` / `archived`), the DB
//! transaction that writes that transition immediately calls
//! `cascade_dependents_after_prereq_status_change`, which walks every
//! `blocks` dependent and calls `maybe_engine_unblock_dependent` for
//! each.
//!
//! That path is fast (sub-second), but it has one known silent-skip
//! condition: if a concurrent update to the dependent row changed
//! `last_status_actor` to `'human'` between when the engine auto-blocked
//! it and when the prereq landed, the old cascade guard would skip the
//! row silently and leave it wedged.
//!
//! The guard was widened (PR that ships this module) to use
//! `blocked_reason = 'dependency'` as the primary signal, making the
//! cascade much more robust. This sweeper is an additional safety net:
//! it re-evaluates every dependency-blocked task on a ≤60 s cadence so
//! that any item the event path still misses (e.g. engine offline at
//! prereq transition time, or a future guard regression) is recovered
//! within one sweep interval rather than hours.
//!
//! ## Observed incident (2026-05-13)
//!
//! The Bazel installer task stayed dependency-blocked for about three hours
//! after its prerequisite (the uninstall scoping fix) landed in PR #424, until
//! an unrelated execution request cleared the stale block. Without this
//! sweeper the stale block cleared only when something called `RequestExecution`
//! on the row, whether an explicit start request or an unrelated path that
//! triggered one.
//!
//! ## Cadence
//!
//! Runs every [`DEP_UNBLOCK_SWEEP_INTERVAL_SECS`] seconds (default 30)
//! and fires immediately on spawn. The sweep is cheap: one DB read of
//! `tasks WHERE status='blocked'` (typically a small set) followed by
//! per-row prereq status lookups.

use std::sync::Arc;
use std::time::Duration;

use crate::metrics::Registry;
#[cfg(test)]
use crate::work::TaskStatus;
use crate::work::{DependencyUnblockOutcome, WorkDb};

/// Interval between sweep passes.
pub const DEP_UNBLOCK_SWEEP_INTERVAL_SECS: u64 = 30;

crate::register_gauge!(
    DEP_UNBLOCK_LONGEST_STALE_SECONDS,
    "dependency_unblock.longest_stale_seconds",
    "Seconds since updated_at for the longest-stale dependency-blocked row observed in the most recent sweep.",
);

/// Register all dep-unblock gauge handles with `registry`. Called from
/// `boss_engine::metrics_init::init_all` at engine startup.
pub fn register_metrics(registry: &Registry) {
    registry.register_gauge(&DEP_UNBLOCK_LONGEST_STALE_SECONDS);
}

/// Counters from one sweep pass.
#[derive(Debug, Default, bon::Builder)]
pub struct DepUnblockSweepOutcome {
    /// Number of dependency-blocked tasks evaluated this pass.
    pub rows_evaluated: usize,
    /// Number of tasks that were unblocked (all prereqs now satisfied).
    pub rows_unblocked: usize,
    /// Number of tasks whose obsolete prerequisite decision card was
    /// reconciled while another hold or gate kept the task from unblocking.
    pub rows_decisions_reconciled: usize,
    /// Seconds since `updated_at` for the longest-stale evaluated row.
    /// Zero when `rows_evaluated == 0`.
    pub longest_stale_secs: u64,
    /// Number of `todo, autostart=true` tasks whose stuck
    /// `waiting_dependency` execution was promoted to `ready` (Part B
    /// recovery sweep).
    pub rows_stuck_promoted: usize,
    /// Number of satisfied same-chain prior-revision `blocks` edges cleared.
    pub same_chain_edges_cleared: usize,
}

impl crate::sweep_loop::SweepOutcome for DepUnblockSweepOutcome {
    /// dep-unblock logs every pass (the `rows_evaluated` / stale-secs line
    /// is a useful heartbeat even when nothing changed), so a pass is
    /// always considered worth logging.
    fn has_activity(&self) -> bool {
        true
    }

    fn log(&self) {
        tracing::info!(
            rows_evaluated = self.rows_evaluated,
            rows_unblocked = self.rows_unblocked,
            rows_decisions_reconciled = self.rows_decisions_reconciled,
            rows_stuck_promoted = self.rows_stuck_promoted,
            same_chain_edges_cleared = self.same_chain_edges_cleared,
            longest_stale_secs = self.longest_stale_secs,
            "dep-unblock sweep: pass complete",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
/// Fires immediately on spawn so items blocked before engine boot are
/// recovered without waiting for the first interval.
///
/// `kick_fn` is called whenever the sweep does any work (unblocks or
/// promotes a stuck execution) so the coordinator scheduler is woken
/// and picks up the newly-ready executions immediately.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    interval: Duration,
    metrics: Arc<Registry>,
    kick_fn: Arc<dyn Fn() + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        let metrics = Arc::clone(&metrics);
        let kick_fn = Arc::clone(&kick_fn);
        async move {
            let outcome = run_one_pass(work_db.as_ref()).await;
            DEP_UNBLOCK_LONGEST_STALE_SECONDS.set(&metrics, outcome.longest_stale_secs as i64);
            if outcome.rows_unblocked > 0 || outcome.rows_stuck_promoted > 0 || outcome.same_chain_edges_cleared > 0 {
                kick_fn();
            }
            outcome
        }
    })
}

/// Run a single sweep pass. Returns per-pass counters for the caller to
/// log or assert in tests.
pub async fn run_one_pass(work_db: &WorkDb) -> DepUnblockSweepOutcome {
    let mut outcome = DepUnblockSweepOutcome::default();

    match work_db.reconcile_same_chain_revision_edges() {
        Ok((edges_cleared, unblocked)) => {
            outcome.same_chain_edges_cleared = edges_cleared;
            outcome.rows_unblocked += unblocked;
        }
        Err(err) => {
            tracing::warn!(
                ?err,
                "dep-unblock sweep: failed to reconcile same-chain revision edges; continuing"
            );
        }
    }

    let candidates = match work_db.list_dependency_blocked_candidates() {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(?err, "dep-unblock sweep: failed to list candidates; skipping pass");
            return outcome;
        }
    };

    outcome.rows_evaluated = candidates.len();

    let now_secs = boss_engine_utils::epoch_time::now_epoch_secs() as u64;

    for (work_item_id, updated_at_epoch) in candidates {
        let stale_secs = now_secs.saturating_sub(updated_at_epoch as u64);
        if stale_secs > outcome.longest_stale_secs {
            outcome.longest_stale_secs = stale_secs;
        }

        match work_db.try_reconcile_dependency_if_resolved(&work_item_id) {
            Ok(DependencyUnblockOutcome::Unblocked) => {
                tracing::info!(
                    work_item_id = %work_item_id,
                    stale_secs,
                    "dep-unblock sweep: unblocked stale dependent — all gating prereqs satisfied",
                );
                outcome.rows_unblocked += 1;
            }
            Ok(DependencyUnblockOutcome::DecisionReconciled) => {
                tracing::info!(
                    work_item_id = %work_item_id,
                    stale_secs,
                    "dep-unblock sweep: reconciled obsolete prerequisite decision card",
                );
                outcome.rows_decisions_reconciled += 1;
            }
            Ok(DependencyUnblockOutcome::Nothing) => {}
            Err(err) => {
                tracing::warn!(
                    work_item_id = %work_item_id,
                    ?err,
                    "dep-unblock sweep: failed to check/unblock candidate; skipping",
                );
            }
        }
    }

    // Part B recovery: find `todo, autostart=true` tasks stuck with a
    // `waiting_dependency` execution (or no execution at all) despite
    // having no gating prereqs, and promote their execution to `ready`.
    // This recovers tasks that were auto-unblocked before the event-path
    // fix landed — their status is already `todo` but the execution was
    // never promoted, so the coordinator never saw them.
    match work_db.promote_todo_autostart_stuck_executions() {
        Ok(promoted) if !promoted.is_empty() => {
            outcome.rows_stuck_promoted = promoted.len();
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(?err, "dep-unblock sweep: failed to promote stuck executions; skipping");
        }
    }

    outcome
}

#[cfg(test)]
mod tests {
    use boss_work_db::WorkDbTestCreators;
    use std::sync::Arc;

    use super::*;
    use crate::test_support::*;
    use crate::work::{
        AddDependencyInput, CreateExecutionInput, ExecutionKind, ExecutionStatus, WorkDb, WorkItemPatch,
    };

    fn create_chore_no_autostart(db: &WorkDb, product_id: &str, name: &str) -> String {
        create_test_chore_manual(db, product_id, name).id
    }

    /// Safety-net path: prereq goes to `done` via a path that bypasses the
    /// event-driven cascade (simulating engine-offline or a future cascade
    /// regression). The sweep must detect and unblock the dependent within
    /// one pass.
    #[tokio::test]
    async fn sweep_unblocks_dependent_when_prereq_done_without_cascade() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        // Wire dependency — auto-blocks the dependent.
        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // Verify auto-block.
        let dep_before = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(before) = dep_before else {
            panic!()
        };
        assert_eq!(before.status, TaskStatus::Blocked);
        assert_eq!(before.blocked_reason.as_deref(), Some("dependency"));

        // Mark prereq done without triggering the cascade.
        db.mark_task_done_for_test_no_cascade(&prereq_id).unwrap();

        // Dependent still blocked — cascade didn't fire.
        let dep_still = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(still) = dep_still else {
            panic!()
        };
        assert_eq!(still.status, TaskStatus::Blocked, "must still be blocked before sweep");

        // Sweep must recover it.
        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(outcome.rows_evaluated, 1);
        assert_eq!(outcome.rows_unblocked, 1, "sweep must unblock the stale dependent");

        let dep_after = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(after) = dep_after else {
            panic!()
        };
        assert_eq!(after.status, TaskStatus::Todo);
        assert!(after.blocked_reason.is_none(), "blocked_reason must be cleared");
    }

    /// A parked `blocked: dependency` row whose prerequisites complete still
    /// advances to `todo` (its lifecycle position stays truthful) but nothing
    /// is minted for it — exactly as `deferred` behaves — neither by the
    /// cascade nor by the sweep's stuck-execution promotion.
    #[tokio::test]
    async fn sweep_unblocks_a_parked_dependent_without_minting_an_execution() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;
        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();
        db.park_work_item_as_actor(&dep_id, true, Some("not now"), "human")
            .unwrap();
        db.mark_task_done_for_test_no_cascade(&prereq_id).unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(outcome.rows_evaluated, 1, "the parked row is still a cascade candidate");
        assert_eq!(outcome.rows_unblocked, 1, "it still flips blocked -> todo");
        assert_eq!(
            outcome.rows_stuck_promoted, 0,
            "stuck-execution promotion leaves it alone"
        );
        let boss_protocol::WorkItem::Chore(after) = db.get_work_item(&dep_id).unwrap() else {
            panic!()
        };
        assert_eq!(after.status, TaskStatus::Todo);
        assert!(after.blocked_reason.is_none(), "blocked_reason must be cleared");
        assert!(after.is_parked(), "unblocking does not un-park");
        let live: Vec<_> = db
            .list_executions(Some(&dep_id))
            .unwrap()
            .into_iter()
            .filter(|execution| !execution.status.is_terminal())
            .collect();
        assert!(live.is_empty(), "no execution is minted for a parked row: {live:?}");
    }

    /// Regression: an archived revision is tombstoned in the same transition.
    /// A row blocked before the archive-cascade fix must still recover through
    /// the safety-net sweep, and its parked execution must become dispatchable.
    #[tokio::test]
    async fn sweep_unblocks_waiting_dependent_of_tombstoned_archived_prereq() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();
        let waiting = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(dep_id.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::WaitingDependency)
                    .build(),
            )
            .unwrap();

        // Simulate a row stranded before the event-driven archive cascade
        // existed: its archived status and tombstone were committed, but the
        // dependent still waits on the edge.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'archived', deleted_at = '1' WHERE id = ?1",
                rusqlite::params![prereq_id],
            )
            .unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;
        assert_eq!(outcome.rows_evaluated, 1);
        assert_eq!(outcome.rows_unblocked, 1, "the archived prerequisite must not gate");

        let dep_after = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(after) = dep_after else {
            panic!()
        };
        assert_eq!(after.status, TaskStatus::Todo);
        assert!(after.blocked_reason.is_none());
        assert_eq!(
            db.get_execution(&waiting.id).unwrap().status,
            ExecutionStatus::Ready,
            "the sweep must promote a stranded waiting_dependency execution"
        );
    }

    /// Actor-mismatch path: the engine auto-blocked the dependent, a
    /// subsequent update reset `last_status_actor` to `'human'`. The sweep
    /// must still recover it because `blocked_reason = 'dependency'` is the
    /// authoritative signal (the 2026-05-13 incident scenario).
    #[tokio::test]
    async fn sweep_unblocks_when_actor_is_human_but_blocked_reason_is_dependency() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // Simulate a concurrent update that reset last_status_actor to 'human'.
        db.force_last_status_actor_for_test(&dep_id, "human").unwrap();

        // Mark prereq done without cascade.
        db.mark_task_done_for_test_no_cascade(&prereq_id).unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(
            outcome.rows_unblocked, 1,
            "sweep must unblock despite last_status_actor='human'"
        );

        let dep_after = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(after) = dep_after else {
            panic!()
        };
        assert_eq!(after.status, TaskStatus::Todo);
        assert!(after.blocked_reason.is_none());
    }

    /// The cascade fix (using blocked_reason as primary guard) must also
    /// unblock the dependent directly when the prereq goes to done via the
    /// normal update path — even if last_status_actor was reset to 'human'.
    #[tokio::test]
    async fn cascade_unblocks_via_update_work_item_despite_human_actor() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // Reset actor to 'human' (previously caused cascade to skip this row).
        db.force_last_status_actor_for_test(&dep_id, "human").unwrap();

        // Mark prereq done via the normal path — cascade fires.
        db.update_work_item(
            &prereq_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // With the new blocked_reason guard the cascade must now unblock directly.
        let dep_after = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(after) = dep_after else {
            panic!()
        };
        assert_eq!(
            after.status,
            TaskStatus::Todo,
            "cascade must unblock when blocked_reason='dependency', even if actor='human'",
        );
        assert!(after.blocked_reason.is_none());
    }

    /// A dependent with a still-unsatisfied prereq must not be unblocked.
    #[tokio::test]
    async fn sweep_leaves_dependent_blocked_when_prereq_still_active() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // prereq is still 'todo' — no unblock should happen.
        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(outcome.rows_evaluated, 1);
        assert_eq!(outcome.rows_unblocked, 0, "must not unblock when prereq is still todo");

        let dep_after = db.get_work_item(&dep_id).unwrap();
        let boss_protocol::WorkItem::Chore(after) = dep_after else {
            panic!()
        };
        assert_eq!(after.status, TaskStatus::Blocked);
    }

    /// A manually-blocked item (blocked_reason IS NULL, last_status_actor = 'human')
    /// must not appear in the sweeper's candidate list.
    #[tokio::test]
    async fn sweep_ignores_human_blocked_items_without_dependency_reason() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let task_id = create_test_chore(&db, &product_id, "manually-blocked").id;

        // Block manually via the public API — last_status_actor='human', blocked_reason=NULL.
        db.update_work_item(
            &task_id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(
            outcome.rows_evaluated, 0,
            "human-blocked items must not appear in candidates",
        );
        assert_eq!(outcome.rows_unblocked, 0);
    }

    /// When a task is auto-unblocked via the sweep, `rows_unblocked` is set so the
    /// caller (spawn_loop) knows to fire kick_fn.
    #[tokio::test]
    async fn sweep_reports_unblock_in_outcome() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        db.mark_task_done_for_test_no_cascade(&prereq_id).unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(
            outcome.rows_unblocked, 1,
            "outcome must record the unblock so spawn_loop can kick"
        );
    }

    /// Part B recovery: a `todo, autostart=true` task with a `waiting_dependency`
    /// execution and no gating prereqs must be promoted to `ready` by the sweep.
    /// This covers the T664 regression where auto-unblock wrote `todo` but the
    /// execution was never promoted.
    #[tokio::test]
    async fn sweep_promotes_stuck_todo_waiting_dependency_execution() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // Prereq goes to done via the cascade (normal path), which now also
        // creates a `ready` execution for dep. Simulate the pre-fix state
        // by manually demoting the execution back to `waiting_dependency`.
        db.update_work_item(
            &prereq_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // dep should now be `todo` with a `ready` execution (post-fix normal path).
        // Simulate the pre-fix stuck state: dep is `todo`, execution is `waiting_dependency`.
        boss_work_db::test_support::force_execution_status_for_test(&db, &dep_id, ExecutionStatus::WaitingDependency)
            .unwrap();

        let executions_before = db.list_executions(Some(&dep_id)).unwrap();
        assert_eq!(executions_before.len(), 1);
        assert_eq!(
            executions_before[0].status,
            ExecutionStatus::WaitingDependency,
            "setup check"
        );

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(outcome.rows_stuck_promoted, 1, "sweep must promote the stuck execution");

        let executions_after = db.list_executions(Some(&dep_id)).unwrap();
        assert_eq!(executions_after.len(), 1);
        assert_eq!(
            executions_after[0].status,
            ExecutionStatus::Ready,
            "execution must be promoted to ready"
        );
    }

    /// Fix (b) regression: when the gate clears, `try_unblock_dependency_if_resolved`
    /// must NOT create a new `ready` execution when a live (running) execution is
    /// already attached to the work item. This covers the scenario where a worker
    /// was dispatched on a gated row via a timing race; the gate-clear must not
    /// double-dispatch.
    #[tokio::test]
    async fn gate_clear_with_live_execution_does_not_create_new_ready() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let prereq_id = create_test_chore(&db, &product_id, "prereq").id;
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // Simulate a worker being dispatched on the gated row via a timing race:
        // directly insert a `running` execution as the engine would after dispatch.
        db.create_execution(
            crate::work::CreateExecutionInput::builder()
                .work_item_id(dep_id.clone())
                .kind(crate::work::ExecutionKind::ChoreImplementation)
                .status(crate::work::ExecutionStatus::Running)
                .repo_remote_url("https://github.com/test/repo")
                .build(),
        )
        .unwrap();

        // Clear the gate (prereq done without cascade to isolate this path).
        db.mark_task_done_for_test_no_cascade(&prereq_id).unwrap();

        // The sweep's per-item unblock: gate is clear, so the item transitions
        // to `todo` and attempts execution reconcile.
        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        // The item is unblocked (status → todo).
        assert_eq!(outcome.rows_unblocked, 1);

        // Crucially: no NEW execution must have been created — the running one
        // is already doing the work.
        let executions = db.list_executions(Some(&dep_id)).unwrap();
        assert_eq!(
            executions.len(),
            1,
            "must not create a second execution when a live one is already attached"
        );
        assert_eq!(
            executions[0].status,
            crate::work::ExecutionStatus::Running,
            "the existing running execution must be preserved"
        );
    }

    /// Part B: sweep must NOT promote a `todo` task that still has gating prereqs.
    #[tokio::test]
    async fn sweep_does_not_promote_still_gated_todo_task() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        // prereq has autostart=false so it won't appear in the promote scan
        // (which only scans autostart=1 tasks). This isolates the assertion to
        // dep only.
        let prereq_id = create_chore_no_autostart(&db, &product_id, "prereq");
        let dep_id = create_test_chore(&db, &product_id, "dependent").id;

        db.add_dependency(AddDependencyInput {
            dependent: dep_id.clone(),
            prerequisite: prereq_id.clone(),
            relation: None,
        })
        .unwrap();

        // dep is `blocked` (prereq not done). Directly force it to `todo` in
        // the DB (bypassing the gating check) to simulate a hypothetical stuck
        // state. The sweep must NOT promote the execution because gating
        // prereqs remain.
        db.force_task_status_for_test(&dep_id, "todo").unwrap();

        let db = Arc::new(db);
        let outcome = run_one_pass(db.as_ref()).await;

        assert_eq!(
            outcome.rows_stuck_promoted, 0,
            "must not promote while prereq is still todo"
        );
    }

    /// Pre-existing stuck same-chain prior-revision `blocks` edges are cleared
    /// and unblocked on sweep/startup, while `blocks` edges to an unrelated
    /// chore's open PR are preserved untouched.
    #[tokio::test]
    async fn sweep_reconciles_stuck_prior_revision_edge_and_preserves_external_chore_edge() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open);

        let root_a = create_test_chore(&db, &product_id, "PR A").id;
        let root_b = create_test_chore(&db, &product_id, "PR B").id;
        let external_chore = create_test_chore(&db, &product_id, "Other chore open PR").id;
        {
            let conn = db.connect().unwrap();
            for (id, url) in [
                (&root_a, "https://github.com/test/repo/pull/251"),
                (&root_b, "https://github.com/test/repo/pull/4242"),
                (&external_chore, "https://github.com/test/repo/pull/4200"),
            ] {
                conn.execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                    rusqlite::params![id, url],
                )
                .unwrap();
            }
        }

        let r_a1 = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&root_a)
                    .description("R1 on PR A")
                    .build(),
                &checker,
            )
            .unwrap();
        let r_a2 = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&root_a)
                    .description("R2 on PR A")
                    .build(),
                &checker,
            )
            .unwrap();

        let r_b1 = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&root_b)
                    .description("R1 on PR B")
                    .build(),
                &checker,
            )
            .unwrap();
        let r_b2 = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&root_b)
                    .description("R2 on PR B")
                    .depends_on(vec![external_chore.clone()])
                    .build(),
                &checker,
            )
            .unwrap();

        // Simulate pre-existing stuck state: r_a1 and r_b1 reached in_review
        // without cascading/deleting their downstream edges.
        {
            let conn = db.connect().unwrap();
            for id in [&r_a1.id, &r_b1.id] {
                conn.execute(
                    "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                    [id],
                )
                .unwrap();
                conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [id])
                    .unwrap();
            }
        }

        let outcome = run_one_pass(&db).await;
        assert_eq!(outcome.same_chain_edges_cleared, 2);
        assert!(outcome.rows_unblocked >= 1);

        // r_a2 is unblocked with a Ready execution and no remaining edges.
        let r_a2_execs = db.list_executions(Some(&r_a2.id)).unwrap();
        assert_eq!(r_a2_execs[0].status, ExecutionStatus::Ready);
        assert!(
            db.list_dependencies(boss_protocol::ListDependenciesInput {
                work_item: r_a2.id.clone(),
                direction: Some(boss_protocol::DependencyDirection::Prereqs),
            })
            .unwrap()
            .prerequisites
            .is_empty()
        );

        // r_b2 had its stale r_b1 edge removed, but keeps its external_chore edge
        // and stays blocked until external_chore merges.
        let r_b2_prereqs = db
            .list_dependencies(boss_protocol::ListDependenciesInput {
                work_item: r_b2.id.clone(),
                direction: Some(boss_protocol::DependencyDirection::Prereqs),
            })
            .unwrap()
            .prerequisites;
        assert_eq!(r_b2_prereqs.len(), 1);
        assert_eq!(r_b2_prereqs[0].prerequisite_id, external_chore);
        assert_eq!(
            db.list_executions(Some(&r_b2.id)).unwrap()[0].status,
            ExecutionStatus::WaitingDependency
        );

        // Once external_chore merges, the next pass unblocks r_b2 to Ready too.
        db.mark_task_done_for_test_no_cascade(&external_chore).unwrap();
        let outcome2 = run_one_pass(&db).await;
        assert_eq!(outcome2.rows_unblocked, 1);
        assert_eq!(
            db.list_executions(Some(&r_b2.id)).unwrap()[0].status,
            ExecutionStatus::Ready
        );
    }
}
