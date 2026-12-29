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
    let settlement = if stopped || crate::durable_liveness::probe_execution_worker(db, execution_id).is_alive() {
        db.finish_worker_stop(execution_id, stopped)
    } else {
        // Failure is not proof that the worker survived: teardown may have
        // killed it before losing its confirmation. Keep the first reason
        // protected until a token-verified retry establishes what happened.
        tracing::warn!(execution_id, "worker stop unconfirmed; retaining intent for retry");
        db.retry_worker_stop(execution_id)
    };
    if let Err(err) = settlement {
        tracing::error!(execution_id, ?err, "could not settle recorded worker stop");
        return StaleReapCleanupOutcome::Failed {
            detail: format!("stop settlement failed: {err:#}"),
        };
    }
    outcome
}
