//! Per-run evidence that spawn failed before a model provider was reached.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mark every unfinished run of `execution_id` as confirmed never reaching
    /// a model provider. Returns whether any row was updated.
    ///
    /// Finished runs are left alone: a prior session that did launch stays
    /// unmarked even when a later pre-start failure is recorded on the same
    /// execution.
    pub fn mark_unfinished_run_provider_never_reached(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let n = conn.execute(
            "UPDATE work_runs SET provider_never_reached = 1
             WHERE execution_id = ?1 AND finished_at IS NULL",
            params![execution_id],
        )?;
        Ok(n > 0)
    }

    /// Whether `run_id` is marked as never having reached a model provider.
    pub fn run_provider_never_reached(&self, run_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let flag: i64 = conn.query_row(
            "SELECT provider_never_reached FROM work_runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )?;
        Ok(flag != 0)
    }
}

/// Mark leftover unfinished runs of `execution_id` inside an open transaction.
pub(crate) fn mark_unfinished_runs_in_tx(tx: &Connection, execution_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE work_runs SET provider_never_reached = 1
         WHERE execution_id = ?1 AND finished_at IS NULL",
        params![execution_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::PreStartFailureOutcome;
    use crate::test_support::*;
    use boss_protocol::{ExecutionStatus, FinishExecutionRunInput};

    #[test]
    fn mark_sets_the_unfinished_run_and_leaves_a_finished_sibling_alone() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "never reached");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, first) = db
            .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&first.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'ready', finished_at = NULL WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        }
        let (_execution, second) = db
            .start_execution_run(&execution.id, "worker-2", "mono", "lease-2", "ws-2", "/tmp/ws-2")
            .unwrap();

        assert!(db.mark_unfinished_run_provider_never_reached(&execution.id).unwrap());
        assert!(!db.run_provider_never_reached(&first.id).unwrap());
        assert!(db.run_provider_never_reached(&second.id).unwrap());
        assert!(
            db.mark_unfinished_run_provider_never_reached(&execution.id).unwrap(),
            "marking an already-marked unfinished run stays successful"
        );
    }

    #[test]
    fn mark_is_a_no_op_when_every_run_is_already_finished() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "already finished");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, run) = db
            .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .build(),
        )
        .unwrap();

        assert!(!db.mark_unfinished_run_provider_never_reached(&execution.id).unwrap());
        assert!(!db.run_provider_never_reached(&run.id).unwrap());
    }

    #[test]
    fn fail_execution_start_inserts_a_marked_bookkeeping_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "fail start");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, run) = db
            .fail_execution_start(&execution.id, "worker-1", Some("mono"), "lease failed")
            .unwrap();
        assert!(db.run_provider_never_reached(&run.id).unwrap());
    }

    #[test]
    fn pre_start_failure_on_a_previously_started_execution_marks_the_new_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "started then pre-start");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, session) = db
            .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&session.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'ready', finished_at = NULL WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        }
        let (_execution, fail_run, outcome) = db
            .record_pre_start_failure(&execution.id, "worker-2", Some("mono"), "cube lease failed", &[])
            .unwrap();
        assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));
        let fail_run = fail_run.expect("permanent fail must insert a bookkeeping run");
        assert!(
            db.run_provider_never_reached(&fail_run.id).unwrap(),
            "the pre-start bookkeeping run never hosted a worker"
        );
        assert!(
            !db.run_provider_never_reached(&session.id).unwrap(),
            "a prior launched session must stay unmarked"
        );
    }

    #[test]
    fn pre_start_failure_marks_a_leftover_unfinished_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "leftover unfinished");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, leftover) = db
            .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'ready', finished_at = NULL WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        }
        let (_execution, fail_run, outcome) = db
            .record_pre_start_failure(&execution.id, "worker-2", Some("mono"), "cube lease failed", &[])
            .unwrap();
        assert!(matches!(outcome, PreStartFailureOutcome::PermanentFail));
        let fail_run = fail_run.expect("permanent fail must insert a bookkeeping run");
        assert!(db.run_provider_never_reached(&fail_run.id).unwrap());
        assert!(
            db.run_provider_never_reached(&leftover.id).unwrap(),
            "an unfinished leftover run of the same execution is confirmed never reached"
        );
    }
}
