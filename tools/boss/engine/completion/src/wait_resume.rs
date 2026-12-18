//! Expired waits in the idle-worker safety net are not missing declarations.
use super::*;

impl WorkerCompletionHandler {
    pub fn wait_resume_suppression(&self, execution_id: &str) -> anyhow::Result<Option<String>> {
        if !self.feature_flags.is_enabled("declared_wait_resume") {
            return Ok(Some("kill switch disabled".into()));
        }
        let execution = self.work_db.get_execution(execution_id)?;
        if !execution.status.is_live() || !worker_owns_turn_loop(&execution) {
            return Ok(Some("execution no longer owns a live worker turn loop".into()));
        }
        if self.work_db.execution_run_done_outcome(execution_id)?.is_some() {
            return Ok(Some("worker declared completion".into()));
        }
        if self.hold_registry.get(execution_id).is_some() {
            return Ok(Some("operator hold".into()));
        }
        if self
            .background_activity_probe
            .live_delegated_descendant_count(execution_id)
            .is_ok_and(|count| count > 0)
        {
            return Ok(Some("delegated workers are still active".into()));
        }
        self.try_unresolved_worker_signal_reason(&execution)
    }

    /// Durable eligibility survives both an empty nudge tracker and adoption
    /// after restart. Internal shared waits have their own continuation owner.
    pub(super) fn pending_expired_wait(
        &self,
        execution_id: &str,
    ) -> anyhow::Result<Option<boss_work_db::DurableWaitRow>> {
        if !self.feature_flags.is_enabled("declared_wait_resume")
            || self.work_db.execution_run_done_outcome(execution_id)?.is_some()
            || self
                .live_worker_states
                .as_ref()
                .and_then(|states| states.wait_resume_token(execution_id))
                .is_none()
        {
            return Ok(None);
        }
        let Some(wait) = self.work_db.latest_declared_wait(execution_id)? else {
            return Ok(None);
        };
        if wait.proposal_id.is_none()
            || wait.expires_at > boss_engine_utils::epoch_time::now_epoch_secs()
            || !matches!(
                wait.state,
                boss_work_db::DurableWaitState::Active | boss_work_db::DurableWaitState::Expired
            )
            || self
                .work_db
                .wait_resume_record(&wait.id)?
                .is_some_and(|record| record.state == "resumed")
        {
            return Ok(None);
        }
        Ok(Some(wait))
    }

    pub(super) fn hold_for_expired_wait(&self, execution_id: &str) -> Option<StopOutcome> {
        match self.pending_expired_wait(execution_id) {
            Ok(Some(wait)) => {
                self.probe_queuer.recheck_expired_wait(execution_id);
                tracing::debug!(execution_id, wait_id = %wait.id, "idle fallback for an expired wait takes precedence over completion inference");
                Some(StopOutcome::AwaitingInput)
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(execution_id, %error, "could not read wait resume state");
                Some(StopOutcome::DbError)
            }
        }
    }
}
