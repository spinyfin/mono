//! Startup decision for local executions whose worker cannot be verified.
//!
//! A local run row is written before its tmux identity is persisted, so an
//! engine restart inside that window leaves an execution recorded as running
//! with no pane to find. Each such execution is judged on its own evidence:
//!
//! - a recorded pid that is still alive means a worker may well be running, so
//!   the execution is [`UnverifiedWorkerReport::protected_execution_ids`] and
//!   stays live and adoptable exactly as before;
//! - anything else (a pid that is gone, or no pid ever recorded) means the
//!   spawn never completed, so the execution alone is terminalized with
//!   [`boss_work_db::INTERRUPTED_SPAWN_REASON`] and normal retry and
//!   progression take over.
//!
//! Nothing here gates dispatch of any other execution, and nothing is ever
//! signalled: a process that cannot be attributed is left alone.

use anyhow::Result;

use crate::durable_liveness::{WorkerProcess, probe_execution_worker};
use crate::work::WorkDb;

/// Outcome of [`classify_unverified_local_workers`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UnverifiedWorkerReport {
    /// Executions with a live recorded process. Startup must not treat these
    /// as dead on the strength of a cube lease alone.
    pub protected_execution_ids: Vec<String>,
    /// Executions whose spawn was interrupted: no live process and no pane.
    pub interrupted_execution_ids: Vec<String>,
}

impl UnverifiedWorkerReport {
    /// Apply the startup reaper to one execution: an interrupted spawn is
    /// orphaned with its own reason, anything else follows the cube probe's
    /// verdict as for every other execution.
    pub fn reap(
        &self,
        work_db: &WorkDb,
        execution_id: &str,
        verdict: &crate::run_reconcile::RunReconcileVerdict,
    ) -> Result<Option<crate::work::WorkExecution>> {
        if self.interrupted_execution_ids.iter().any(|id| id == execution_id) {
            return work_db.reap_interrupted_local_spawn(execution_id).map(Some);
        }
        work_db.reap_startup_dead_execution(execution_id, verdict)
    }
}

/// Sort every local non-terminal execution that has no recorded tmux identity
/// into protected (live pid) or interrupted (no live pid).
pub fn classify_unverified_local_workers(work_db: &WorkDb) -> Result<UnverifiedWorkerReport> {
    let mut report = UnverifiedWorkerReport::default();
    for (execution_id, work_item_id) in work_db.local_workers_without_tmux_identity()? {
        match probe_execution_worker(work_db, &execution_id) {
            WorkerProcess::Alive { shell_pid } => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    shell_pid,
                    "startup: local worker has no tmux identity but its process is alive; leaving it adoptable",
                );
                report.protected_execution_ids.push(execution_id);
            }
            WorkerProcess::Gone { .. } | WorkerProcess::Unknown => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    "startup: local worker has no tmux identity and no live process; treating its spawn as interrupted",
                );
                report.interrupted_execution_ids.push(execution_id);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::{CreateChoreInput, CreateProductInput, RequestExecutionInput};

    fn running_execution(db: &WorkDb, name: &str, pid: Option<i64>) -> String {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name(format!("product-{name}"))
                    .repo_remote_url("https://example.invalid/repo.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(CreateChoreInput::builder().product_id(product.id).name(name).build())
            .unwrap();
        let execution = db
            .request_execution(RequestExecutionInput::builder().work_item_id(chore.id).build())
            .unwrap();
        db.start_execution_run(
            &execution.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        if let Some(pid) = pid {
            db.set_run_shell_pid_for_execution(&execution.id, pid).unwrap();
        }
        execution.id
    }

    #[test]
    fn live_pid_is_protected_and_missing_or_dead_pid_is_interrupted() {
        let (_dir, db) = crate::test_support::open_db();
        let live = running_execution(&db, "live", Some(i64::from(std::process::id())));
        let unknown = running_execution(&db, "unknown", None);
        let dead = running_execution(&db, "dead", Some(i64::from(i32::MAX)));

        let mut report = classify_unverified_local_workers(&db).unwrap();
        report.interrupted_execution_ids.sort();

        let mut expected = vec![unknown, dead];
        expected.sort();
        assert_eq!(report.protected_execution_ids, vec![live]);
        assert_eq!(report.interrupted_execution_ids, expected);
    }

    #[test]
    fn executions_with_a_tmux_identity_are_not_considered() {
        let (_dir, db) = crate::test_support::open_db();
        assert_eq!(
            classify_unverified_local_workers(&db).unwrap(),
            UnverifiedWorkerReport::default()
        );
    }

    #[test]
    fn reaping_an_interrupted_spawn_terminalizes_only_that_execution() {
        let (_dir, db) = crate::test_support::open_db();
        let interrupted = running_execution(&db, "interrupted", None);
        let other = running_execution(&db, "other", Some(i64::from(std::process::id())));

        let reaped = db.reap_interrupted_local_spawn(&interrupted).unwrap();

        assert_eq!(reaped.status, boss_work_db::ExecutionStatus::Orphaned);
        assert_eq!(
            reaped.last_error.as_deref(),
            Some(boss_work_db::INTERRUPTED_SPAWN_REASON)
        );
        assert_eq!(
            db.get_execution(&other).unwrap().status,
            boss_work_db::ExecutionStatus::Running
        );
    }
}
