//! Teardown completion shared by stale recovery and restart convergence.
use crate::stale_worker_sweep::{StaleReapCleanupOutcome, StaleWorkerReaper};
use crate::work::WorkDb;

pub async fn reap_recorded_worker(
    db: &WorkDb,
    reaper: &dyn StaleWorkerReaper,
    execution_id: &str,
) -> StaleReapCleanupOutcome {
    let outcome = reaper.reap_worker_with_outcome(execution_id).await;
    let stopped = matches!(outcome, StaleReapCleanupOutcome::Cleaned);
    if let Err(err) = db.finish_worker_stop(execution_id, stopped) {
        tracing::error!(execution_id, ?err, "could not settle recorded worker stop");
        return StaleReapCleanupOutcome::Failed {
            detail: format!("stop settlement failed: {err:#}"),
        };
    }
    outcome
}
