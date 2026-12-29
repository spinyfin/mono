//! `ServerState`'s implementations of the callback traits that background
//! loops in other crates use to act on the server: reaping and nudging
//! workers, and publishing live-state and work-item changes.

use super::*;

#[async_trait]
impl LiveStatusBroadcaster for ServerState {
    async fn broadcast_live_worker_states(&self) {
        // Disambiguate against the trait method of the same name —
        // call the inherent publisher directly via UFCS so this
        // doesn't recurse.
        ServerState::broadcast_live_worker_states(self).await;
    }
}

#[async_trait]
impl boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper for ServerState {
    /// Route the stale-worker reconcile through the exact teardown
    /// `bossctl agents stop` performs: `release_worker_pane` tears down
    /// the token-verified tmux session, detaches the app viewer, and fires
    /// the `reap_worker_process_tree`
    /// SIGTERM/SIGKILL ladder at the worker's process group, releases the
    /// pool slot, and drops the live-state entry. This is what was
    /// missing — the sweep used to free the pool slot without ever
    /// killing the `claude` process, so a redispatch could re-lease the
    /// still-occupied workspace.
    async fn reap_worker(&self, execution_id: &str) {
        let _ = ServerState::release_worker_pane(self, execution_id).await;
    }

    async fn reap_worker_with_outcome(
        &self,
        execution_id: &str,
    ) -> boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome {
        match ServerState::release_worker_pane(self, execution_id).await {
            PaneReleaseOutcome::Reaped => boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome::Cleaned,
            PaneReleaseOutcome::NoLiveWorker => {
                boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome::Failed {
                    detail: "pane_teardown_unconfirmed".to_owned(),
                }
            }
        }
    }
}

#[async_trait]
impl boss_engine_runtime::transient_recovery::TransientRecoveryReaper for ServerState {
    /// Route transient-recovery's slot handback through the same
    /// confirmed-teardown path every other retire uses. `release_slot`
    /// used to call `release_worker_and_kick` without ever asking the
    /// app to tear the pane down, so the next dispatch claimed a slot
    /// the app still hosted and died `SlotBusy`. Reports the teardown's
    /// outcome: the caller preserves the run's work and returns its cube
    /// lease only on `Reaped`.
    async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome {
        // Resume insertion terminalizes the run only after preservation.
        // Keep an unacknowledged viewer's pool claim during that interval.
        let outcome = self
            .release_worker_pane_with_teardown_policy(execution_id, false, true)
            .await;
        if outcome != PaneReleaseOutcome::Reaped {
            return outcome;
        }
        // A successfully reaped worker may have lost its run-to-slot mapping
        // before teardown. Clear any remaining live-state entry so the pool
        // sweep can hand back its terminal claim.
        if let Some(slot_id) = self.live_worker_states.release_slot_for_run(execution_id) {
            tracing::warn!(
                execution_id,
                slot_id,
                "transient-recovery: release_worker_pane found no slot mapping for this run; \
                 dropped its orphaned live-state entry so pool_claim_sweep can reconcile the \
                 held claim",
            );
        }
        outcome
    }
}

/// Enable the transient-recovery sweep to nudge a live idle worker via
/// the same tmux pane-input path that `bossctl agents send` uses.
/// `Arc<ServerState>` can then be coerced to `Arc<dyn WorkerNudger>`.
#[async_trait]
impl boss_engine_runtime::transient_recovery::WorkerNudger for ServerState {
    async fn nudge_worker(&self, run_id: &str, text: String) -> Result<(), String> {
        self.send_input_to_worker(run_id, text)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn verified_kiro_resume_enabled(&self) -> bool {
        self.feature_flags.is_enabled("kiro_verified_resume")
    }

    async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        use boss_engine_runtime::transient_recovery::ResumeTurnError;
        if self.verified_kiro_resume_enabled() {
            return self.resume_kiro_turn_verified(run_id, text, skip_interrupt).await;
        }
        let control = self
            .boundary_control_for_run(run_id)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no native boundary control".into()))?;
        if !control
            .input_ready()
            .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
        {
            let mut pane = self.capture_worker(run_id).await.map_err(ResumeTurnError::Resumable)?;
            if !skip_interrupt && boss_engine_driver::kiro::turn_failure::from_pane(&pane).is_none() {
                self.interrupt_worker_pane(run_id)
                    .await
                    .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
                if control
                    .input_ready()
                    .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
                {
                    return self
                        .nudge_worker(run_id, text)
                        .await
                        .map_err(ResumeTurnError::Resumable);
                }
                pane = self.capture_worker(run_id).await.map_err(ResumeTurnError::Resumable)?;
            }
            control
                .prepare_failed_turn_retry(&pane)
                .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
        }
        self.nudge_worker(run_id, text)
            .await
            .map_err(ResumeTurnError::Resumable)
    }

    async fn settle_failed_turn_worker(&self, run_id: &str) -> Result<(), String> {
        self.settle_pending_kiro_resume(run_id)
            .await
            .map_err(|error| format!("{error:#}"))
    }

    async fn resume_throttled_turn_worker(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        use boss_engine_runtime::transient_recovery::ResumeTurnError;
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::KIRO_THROTTLE_TURN_RECOVERY_FLAG)
        {
            return Err(ResumeTurnError::Resumable(
                "kiro throttle-turn recovery is disabled".into(),
            ));
        }
        let control = self
            .boundary_control_for_run(run_id)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no native boundary control".into()))?;
        // The throttled turn already ended; Escape cannot settle Kiro's
        // un-started placeholder prompt, so release it instead of interrupting.
        if !control
            .input_ready()
            .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?
        {
            control
                .prepare_throttled_turn_retry()
                .map_err(|error| ResumeTurnError::Resumable(error.to_string()))?;
        }
        if self.verified_kiro_resume_enabled() {
            return self.resume_kiro_turn_verified(run_id, text, true).await;
        }
        self.nudge_worker(run_id, text)
            .await
            .map_err(ResumeTurnError::Resumable)
    }

    fn feature_enabled(&self, flag: &str) -> bool {
        self.feature_flags.is_enabled(flag)
    }

    async fn interrupt_credit_worker(&self, run_id: &str) -> Result<(), String> {
        self.interrupt_worker_pane(run_id)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn capture_worker(&self, run_id: &str) -> Result<String, String> {
        let session = self
            .worker_registry
            .pane_for_run(run_id)
            .and_then(|pane| pane.tmux_session_name)
            .ok_or_else(|| "no local worker pane".to_owned())?;
        self.tmux_for_pane_delivery(run_id)
            .map_err(|error| error.to_string())?
            .capture_pane(&session)
            .await
            .map_err(|error| error.to_string())
    }

    async fn broadcast_live_states(&self) {
        ServerState::broadcast_live_worker_states(self).await;
    }
}

#[async_trait::async_trait]
impl boss_engine_runtime::external_tracker::reconcile::WorkInvalidationPublisher for ServerState {
    async fn publish_work_item_invalidated(&self, product_id: &str, work_item_id: &str, reason: &str) {
        self.publisher
            .publish_work_item_changed(product_id, work_item_id, reason)
            .await;
    }
}
