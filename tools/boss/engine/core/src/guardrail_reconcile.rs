//! Startup and periodic reconciliation for durable execution guardrail state.
//!
//! When the engine restarts while a worker has a durable `active` wait in
//! `execution_declared_waits`, the in-memory `WaitRegistry` starts empty (so
//! existing restart nudge-hold semantics are untouched). This reconciler
//! ensures overdue durable waits are still transitioned to `expired` with
//! their original deadline preserved in `occurred_at` and the reconciliation
//! time in `observed_at`, and cancels any active wait whose owning execution
//! terminated before the deadline.
//!
//! All transitions run atomically inside `work-db` with unique event keys, so
//! startup recovery, periodic sweeps, and live `WaitRegistry` polls can never
//! double-count an expiration.

use std::sync::Arc;
use std::time::Duration;

use crate::work::{GuardrailWaitReconcileOutcome, WorkDb};

/// Periodic reconciliation cadence for overdue durable waits.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// Summary of one guardrail reconciliation pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GuardrailReconcileOutcome {
    pub expired_waits: usize,
    pub cancelled_terminal_waits: usize,
}

impl From<GuardrailWaitReconcileOutcome> for GuardrailReconcileOutcome {
    fn from(value: GuardrailWaitReconcileOutcome) -> Self {
        Self {
            expired_waits: value.expired_waits,
            cancelled_terminal_waits: value.cancelled_terminal_waits,
        }
    }
}

impl crate::sweep_loop::SweepOutcome for GuardrailReconcileOutcome {
    fn has_activity(&self) -> bool {
        self.expired_waits > 0 || self.cancelled_terminal_waits > 0
    }

    fn log(&self) {
        tracing::info!(
            expired_waits = self.expired_waits,
            cancelled_terminal_waits = self.cancelled_terminal_waits,
            "guardrail reconcile: pass complete",
        );
    }
}

/// Run one synchronous reconciliation pass at `now_epoch_secs`.
pub fn run_one_pass(work_db: &WorkDb, now_epoch_secs: i64) -> GuardrailReconcileOutcome {
    match work_db.reconcile_durable_waits(now_epoch_secs) {
        Ok(outcome) => outcome.into(),
        Err(err) => {
            tracing::warn!(?err, "guardrail reconcile: failed to reconcile durable waits");
            GuardrailReconcileOutcome::default()
        }
    }
}

/// Boot-time reconciliation executed during engine startup (after orphan
/// reconciliation) so durable waits that elapsed while the engine was down are
/// recorded promptly with their original deadlines.
pub fn reconcile_on_startup(work_db: &WorkDb, now_epoch_secs: i64) -> GuardrailReconcileOutcome {
    let outcome = run_one_pass(work_db, now_epoch_secs);
    if outcome.expired_waits > 0 || outcome.cancelled_terminal_waits > 0 {
        tracing::info!(
            expired_waits = outcome.expired_waits,
            cancelled_terminal_waits = outcome.cancelled_terminal_waits,
            "engine startup: reconciled durable execution guardrail waits",
        );
    }
    outcome
}

/// Spawn the periodic durable-wait reconciliation sweep.
pub fn spawn_loop(work_db: Arc<WorkDb>, interval: Duration) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        async move {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            run_one_pass(work_db.as_ref(), now)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_active_chore, create_old_execution, create_product, open_db};
    use crate::wait_registry::{DeclareWaitInput, WaitRegistry};
    use crate::work::{DurableWaitState, ExecutionGuardrailEventKind, wait_expired_event_key};

    fn seed_running_execution(db: &WorkDb, name: &str) -> String {
        let product_id = create_product(db);
        let work_item_id = create_active_chore(db, &product_id, name);
        let execution_id = create_old_execution(db, &work_item_id);
        db.start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        execution_id
    }

    #[test]
    fn startup_reconcile_records_overdue_wait_once_across_restart_and_repeated_passes() {
        let (_dir, db) = open_db();
        let path = db.path().to_path_buf();
        let exec_id = seed_running_execution(&db, "overdue across restart");

        let registry_before = WaitRegistry::with_work_db(Arc::new(db.clone()));
        let record = registry_before
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&exec_id)
                    .reason("long bazel build")
                    .duration_secs(120)
                    .now_epoch_secs(10_000)
                    .proposal_id("prop_1")
                    .build(),
            )
            .unwrap();
        assert_eq!(record.generation, 1);
        drop(registry_before);
        drop(db);

        // Simulated restart after the deadline (10_120) has passed.
        let reopened = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
        let first = reconcile_on_startup(&reopened, 10_300);
        assert_eq!(
            first,
            GuardrailReconcileOutcome {
                expired_waits: 1,
                cancelled_terminal_waits: 0,
            }
        );

        // Repeated startup / periodic passes produce zero duplicates.
        assert_eq!(run_one_pass(&reopened, 10_360), GuardrailReconcileOutcome::default());
        assert_eq!(
            reconcile_on_startup(&reopened, 10_420),
            GuardrailReconcileOutcome::default()
        );

        let events = reopened.list_execution_guardrail_events(&exec_id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::WaitExpired);
        assert_eq!(events[0].event_key, wait_expired_event_key(&exec_id, 1));
        assert_eq!(events[0].occurred_at, 10_120);
        assert_eq!(events[0].observed_at, 10_300);
        assert_eq!(events[0].wait_id, record.wait_id);
        assert_eq!(events[0].wait_generation, Some(1));
    }

    #[test]
    fn unexpired_wait_survives_restart_then_expires_or_renews_cleanly() {
        let (_dir, db) = open_db();
        let path = db.path().to_path_buf();
        let expiring_exec = seed_running_execution(&db, "expires later");
        let renewing_exec = seed_running_execution(&db, "renews after restart");
        let cancelling_exec = seed_running_execution(&db, "cancels after restart");

        let before = WaitRegistry::with_work_db(Arc::new(db.clone()));
        before
            .declare(&expiring_exec, "still waiting".into(), None, 300, 20_000)
            .unwrap();
        before
            .declare(&renewing_exec, "will renew".into(), None, 300, 20_000)
            .unwrap();
        before
            .declare(&cancelling_exec, "will cancel".into(), None, 300, 20_000)
            .unwrap();
        drop(before);
        drop(db);

        // Engine restarts BEFORE the 20_300 deadline at 20_100: nothing expires yet.
        let reopened = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
        assert_eq!(
            reconcile_on_startup(&reopened, 20_100),
            GuardrailReconcileOutcome::default()
        );

        let after = WaitRegistry::with_work_db(Arc::new(reopened.clone()));
        // Renewing execution declares gen 2 before gen 1 expires.
        let renewed = after
            .declare(&renewing_exec, "renewed".into(), None, 300, 20_200)
            .unwrap();
        assert_eq!(renewed.generation, 2);

        // Cancelling execution cancels before gen 1 expires.
        after.forget_at(&cancelling_exec, 20_250, "completed");

        // At 20_350: only expiring_exec's gen 1 has expired; renewing_exec's gen 2 (deadline 20_500) is still live.
        let pass = run_one_pass(&reopened, 20_350);
        assert_eq!(
            pass,
            GuardrailReconcileOutcome {
                expired_waits: 1,
                cancelled_terminal_waits: 0,
            }
        );

        let expiring_events = reopened.list_execution_guardrail_events(&expiring_exec).unwrap();
        assert_eq!(expiring_events.len(), 1);
        assert_eq!(expiring_events[0].occurred_at, 20_300);
        assert_eq!(expiring_events[0].observed_at, 20_350);

        assert!(
            reopened
                .list_execution_guardrail_events(&renewing_exec)
                .unwrap()
                .is_empty()
        );
        assert!(
            reopened
                .list_execution_guardrail_events(&cancelling_exec)
                .unwrap()
                .is_empty()
        );

        let cancelling_waits = reopened.list_durable_waits_for_execution(&cancelling_exec).unwrap();
        assert_eq!(cancelling_waits[0].state, DurableWaitState::Cancelled);
    }

    #[test]
    fn reconcile_cancels_active_wait_whose_execution_finished_before_deadline() {
        let (_dir, db) = open_db();
        let exec_id = seed_running_execution(&db, "terminal before deadline");
        let now = 30_000;
        let registry = WaitRegistry::with_work_db(Arc::new(db.clone()));
        registry.declare(&exec_id, "build".into(), None, 300, now).unwrap();

        // Simulate a crash where execution became terminal at 30_100 without settling the wait row.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
                rusqlite::params![exec_id, (now + 100).to_string()],
            )
            .unwrap();
        }

        // Reconciling even well past the original 30_300 deadline cancels rather than expires the wait.
        let outcome = reconcile_on_startup(&db, now + 1_000);
        assert_eq!(
            outcome,
            GuardrailReconcileOutcome {
                expired_waits: 0,
                cancelled_terminal_waits: 1,
            }
        );
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());
        let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
        assert_eq!(waits[0].state, DurableWaitState::Cancelled);
        assert_eq!(waits[0].end_reason.as_deref(), Some("execution_completed"));
    }
}
