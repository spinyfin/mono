//! Per-run evidence that spawn failed before a model provider was reached.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// The run of `execution_id`'s current attempt: its newest run, if that run
    /// is still unfinished. Older runs never qualify, even while unfinished:
    /// a NULL `finished_at` does not show that their worker never launched.
    pub fn current_attempt_run_id(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let newest = conn
            .query_row(
                "SELECT id, finished_at IS NULL FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![execution_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?;
        Ok(newest.and_then(|(run_id, unfinished)| unfinished.then_some(run_id)))
    }

    /// Mark the unfinished run `run_id` as confirmed never reaching a model
    /// provider. Returns whether the row was updated.
    pub fn mark_run_provider_never_reached(&self, run_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let n = conn.execute(
            "UPDATE work_runs SET provider_never_reached = 1
             WHERE id = ?1 AND finished_at IS NULL",
            params![run_id],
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

/// Marks one attempt's run as never having reached its provider if dropped while
/// armed. The run is pinned at construction, so a run created later is never
/// marked in its place.
pub struct ProviderNeverReachedOnDrop<'a> {
    db: &'a WorkDb,
    run_id: Option<String>,
    armed: bool,
}

impl<'a> ProviderNeverReachedOnDrop<'a> {
    /// Pin the current attempt's run of `execution_id`, armed.
    pub fn new(db: &'a WorkDb, execution_id: &str) -> Self {
        let run_id = db.current_attempt_run_id(execution_id).unwrap_or_else(|err| {
            tracing::warn!(execution_id, ?err, "failed to find the run to watch for provider reach");
            None
        });
        Self {
            db,
            run_id,
            armed: true,
        }
    }

    /// From here on a worker may exist.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// It is confirmed that no worker was started.
    pub fn arm(&mut self) {
        self.armed = true;
    }
}

impl Drop for ProviderNeverReachedOnDrop<'_> {
    fn drop(&mut self) {
        let Some(run_id) = self.run_id.as_deref().filter(|_| self.armed) else {
            return;
        };
        if let Err(err) = self.db.mark_run_provider_never_reached(run_id) {
            tracing::warn!(run_id, ?err, "failed to mark run as provider never reached");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::PreStartFailureOutcome;
    use crate::test_support::*;
    use boss_protocol::{ExecutionStatus, FinishExecutionRunInput};

    #[test]
    fn current_attempt_is_the_newest_run_and_older_runs_stay_unmarked() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "never reached");
        let execution = request_manual_execution(&db, &chore.id);
        let (_execution, first) = db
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
        let (_execution, second) = db
            .start_execution_run(&execution.id, "worker-2", "mono", "lease-2", "ws-2", "/tmp/ws-2")
            .unwrap();

        let current = db.current_attempt_run_id(&execution.id).unwrap().unwrap();
        assert_eq!(current, second.id);
        assert!(db.mark_run_provider_never_reached(&current).unwrap());
        assert!(!db.run_provider_never_reached(&first.id).unwrap());
        assert!(db.run_provider_never_reached(&second.id).unwrap());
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

        assert_eq!(db.current_attempt_run_id(&execution.id).unwrap(), None);
        assert!(!db.mark_run_provider_never_reached(&run.id).unwrap());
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
    fn pre_start_failure_leaves_an_older_unfinished_run_unmarked() {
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
            !db.run_provider_never_reached(&leftover.id).unwrap(),
            "an older unfinished run may have launched and crashed"
        );
    }
}
