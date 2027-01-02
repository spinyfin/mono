//! The permits a row takes before it may claim a worker slot: one bounding
//! workspace-lease calls per repository, and one bounding how many workers may
//! be starting at once.
use super::lease_limiter::LeaseAttemptGuard;
use super::start_pacer::StartGuard;
use super::*;

/// Permits held for one dispatch from before the slot claim. Dropping them
/// frees whatever was taken.
#[derive(Default)]
pub(crate) struct DispatchPermits {
    /// Released by `schedule_execution` as soon as the lease returns.
    pub(super) lease: Option<LeaseAttemptGuard>,
    /// Released once the runner reports the worker up. `None` when start
    /// pacing is off or the dispatch is not a new start.
    pub(super) start: Option<StartGuard>,
}

impl DispatchPermits {
    /// Kick the scheduler when these permits free something a row was denied.
    /// Attached only once they back a claimed slot.
    pub(super) fn with_kick(self, coordinator: &Arc<ExecutionCoordinator>) -> Self {
        Self {
            lease: self.lease.map(|guard| guard.with_kick(Arc::clone(coordinator))),
            start: self.start.map(|guard| guard.with_kick(Arc::clone(coordinator))),
        }
    }
}

impl ExecutionCoordinator {
    /// Take the permits a dispatch of `execution` needs, or record why it
    /// waits and return `None`. A spoke lease the host has not answered is a
    /// retry of the stored command, so it proceeds without permits and does
    /// not pin either bound while the host is silent. `miss_reason` overrides
    /// the recorded wait text when another constraint (the interactive cap)
    /// is also holding the row.
    pub(super) async fn begin_dispatch_permits(
        self: &Arc<Self>,
        execution: &WorkExecution,
        changed_waits: &mut Vec<WorkExecution>,
        miss_reason: Option<&str>,
    ) -> Option<DispatchPermits> {
        if self.spoke_lease_retry_skips_repo_bound(execution) {
            return Some(DispatchPermits::default());
        }
        // Neither permit carries a kick here: one dropped without a claimed
        // slot must not re-enter the drain for rows that cannot dispatch.
        let Some(lease) = self
            .repo_lease_limiter
            .try_begin(&execution.repo_remote_url, &execution.id)
        else {
            self.record_permit_miss(
                execution,
                serde_json::json!({
                    "reason": "repo_lease_bound",
                    "repo": execution.repo_remote_url,
                    "bound": self.repo_lease_limiter_bound(),
                }),
                miss_reason.unwrap_or(WAITING_FOR_WORKSPACE_REASON),
                changed_waits,
            )
            .await;
            return None;
        };
        let pacing = self
            .publisher
            .feature_flag_enabled(crate::flags::WORKER_START_PACING.name);
        let start = if pacing {
            let Some(start) = self
                .start_pacer
                .try_begin(&execution.id, self.dispatch_pool_for(execution))
            else {
                self.record_permit_miss(
                    execution,
                    serde_json::json!({
                        "reason": "start_pacing",
                        "bound": self.start_pacer.max(),
                    }),
                    miss_reason.unwrap_or(WAITING_FOR_WORKER_STARTS_REASON),
                    changed_waits,
                )
                .await;
                return None;
            };
            Some(start)
        } else {
            None
        };
        Some(DispatchPermits {
            lease: Some(lease),
            start,
        })
    }

    async fn record_permit_miss(
        &self,
        execution: &WorkExecution,
        details: serde_json::Value,
        wait_reason: &str,
        changed_waits: &mut Vec<WorkExecution>,
    ) {
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            details = %details,
            "spawn_attempt status=ready -> held"
        );
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::WorkerClaimed, DispatchOutcome::Skipped, &execution.id)
                    .with_work_item(&execution.work_item_id)
                    .with_details(details),
            )
            .await;
        changed_waits.extend(self.record_dispatch_wait_reason(execution, wait_reason, None));
    }

    /// Retries of a stored spoke lease the host has not answered are not
    /// new cube leases, so they must not occupy the per-repo bound. A spawn
    /// that is in doubt already holds a lease; that wait is not a lease retry.
    pub(super) fn spoke_lease_retry_skips_repo_bound(&self, execution: &WorkExecution) -> bool {
        match self.work_db.spoke_assignment_for_execution(&execution.id) {
            Ok(Some(assignment)) if assignment.lease_id.is_none() && !assignment.resolved => {
                match self.work_db.spoke_execution_in_doubt(&execution.id) {
                    Ok(in_doubt) => in_doubt,
                    Err(error) => {
                        tracing::warn!(
                            execution_id = %execution.id,
                            error = %format!("{error:#}"),
                            "could not read whether the spoke assignment is in doubt; taking a lease permit"
                        );
                        false
                    }
                }
            }
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    error = %format!("{error:#}"),
                    "could not read the spoke assignment; taking a lease permit"
                );
                false
            }
        }
    }

    pub(super) fn repo_lease_limiter_bound(&self) -> usize {
        self.repo_lease_limiter.max()
    }
}
