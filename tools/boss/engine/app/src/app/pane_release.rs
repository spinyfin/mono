//! Releasing a worker's pane: tearing down the worker and detaching its
//! viewer, deciding who hands the pool slot back, and dropping the run's
//! cached state.

use super::*;

impl ServerState {
    /// Whether `execution_id`'s row has reached a terminal status.
    ///
    /// Used by [`Self::release_worker_pane`] to decide who owns handing a
    /// worker-pool slot back when the app never confirmed the pane teardown.
    /// [`boss_engine_runtime::pool_claim_sweep`] only reconciles claims whose execution is
    /// terminal, so anything else — a live row, a missing row (test and
    /// legacy paths register a slot with no execution behind it), or a DB
    /// read that failed — must fall back to releasing inline rather than
    /// leaving a claim nothing will ever collect. Fail-open on purpose: a
    /// slot leaked forever is worse than one `SlotBusy` rejection.
    pub(in crate::app) fn execution_is_terminal(&self, execution_id: &str) -> bool {
        match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution.status.is_terminal(),
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "release_worker_pane: no execution row to classify; releasing the pool claim inline",
                );
                false
            }
        }
    }

    /// Reap the tmux worker allocated for `run_id` and detach its viewer.
    /// Safe to call repeatedly: `take_slot_for_run` returns `None` after the
    /// first call so duplicate releases (completion-detection followed by a
    /// chore-done update or `bossctl agents stop`) don't error out.
    /// Errors talking to the app are logged and swallowed — the slot
    /// mapping has already been removed, so a future release can't
    /// retry without a fresh registration.
    ///
    /// Remote executions release their virtual slot once terminal and proven dead. For local workers,
    /// durable tmux identity and verified teardown are required before removing
    /// the registry entry or returning the workspace lease. Missing identity
    /// or unavailable tmux evidence preserves the worker for rollback/drain.
    /// A verified teardown also clears live-state and detaches its app viewer.
    pub async fn release_worker_pane(&self, run_id: &str) -> PaneReleaseOutcome {
        self.release_worker_pane_with_teardown_policy(run_id, false, false)
            .await
    }

    #[cfg(test)]
    pub(super) async fn release_proven_dead_remote_pane_for_test(&self, run_id: &str) -> PaneReleaseOutcome {
        self.release_worker_pane_with_teardown_policy(run_id, true, false).await
    }

    pub(in crate::app) async fn release_worker_pane_with_teardown_policy(
        &self,
        run_id: &str,
        remote_proven_dead: bool,
        hold_unconfirmed_claim: bool,
    ) -> PaneReleaseOutcome {
        // ACP-backed workers get their graceful protocol close before the
        // process-group reap; this is a no-op for terminal/pane drivers.
        self.close_acp_worker_session(run_id).await;
        let boundary_control = self.boundary_control_for_run(run_id);
        if let Some(control) = &boundary_control
            && let Err(error) = control.stop_delivery()
        {
            tracing::error!(run_id, %error, "could not close native prompt admission before teardown");
        }
        // A spoke worker is stopped by its own host's supervisor; whether it is
        // gone is then decided by the same proof every remote worker needs.
        if !remote_proven_dead {
            self.stop_spoke_worker(run_id).await;
        }
        // Terminal status alone does not prove a remote worker has stopped.
        if self.execution_is_terminal(run_id)
            && self
                .work_db
                .latest_run_host_for_execution(run_id)
                .ok()
                .flatten()
                .is_some_and(|host| host != "local")
            && matches!(self.work_db.tmux_identity_for_execution(run_id), Ok(None))
        {
            if !remote_proven_dead
                && !self
                    .completion_handler
                    .stop_and_confirm_remote_worker_gone(run_id)
                    .await
            {
                return PaneReleaseOutcome::NoLiveWorker;
            }
            self.settle_probes_for_released_run(run_id).await;
            self.worker_registry.take_slot_for_run(run_id);
            if let Some(slot_id) = self.live_worker_states.release_slot_for_run(run_id) {
                self.live_status_manager.stop_slot_for_run(slot_id, run_id);
            }
            self.live_worker_states.release_persona_for_run(run_id);
            self.agent_jsonl_progress_manager.stop_run(run_id);
            self.forget_run_caches(run_id);
            self.forget_approval_watch(run_id);
            boss_engine_runtime::stale_worker_sweep::resolve_stale_worker_attention(&self.work_db, run_id);
            self.broadcast_live_worker_states().await;
            return PaneReleaseOutcome::Reaped;
        }
        if self.reap_tmux_worker(run_id).await != tmux_teardown::TmuxTeardownOutcome::Reaped {
            return PaneReleaseOutcome::NoLiveWorker;
        }
        // A slot leaving the live-state registry can never be visited by
        // the stale-worker sweep again, so resolve any open stale_worker
        // attention here — completion and explicit-stop teardown share this
        // path. Dead-pid reaps resolve it in their shared teardown instead.
        boss_engine_runtime::stale_worker_sweep::resolve_stale_worker_attention(&self.work_db, run_id);
        // A file ingress is prepared before pane spawn, so stop it even when
        // no slot was ever mapped. Cancellation closes the source stream and
        // lets the generic reader flush/drain without blocking teardown.
        if boundary_control.is_some() {
            self.agent_jsonl_progress_manager.drain_run(run_id);
        } else {
            self.agent_jsonl_progress_manager.stop_run(run_id);
        }
        // Settle any probe still waiting for a delivery boundary on this run.
        // The pane is going away, so the boundary the engine committed to when
        // it answered `ProbeQueued` is never going to arrive — leaving the
        // probe in the queue means `bossctl probe-status` reports `queued`
        // forever against a run that no longer exists. Runs *before* the
        // no-slot early return below: a run that never finished spawning can
        // have probes queued against it too (`dispatch_probe_if_idle` leaves
        // them there when no slot is mapped yet).
        self.settle_probes_for_released_run(run_id).await;
        let Some(pane) = self.worker_registry.take_worker_pane_for_run(run_id) else {
            // The tmux worker was reaped even if this engine never adopted its slot.
            return self.detach_untracked_worker_viewer(run_id).await;
        };
        let slot_id = pane.slot_id;
        // Between the drain above and `take_worker_pane_for_run` just now, the slot
        // mapping still read `Some`: a concurrent probe insert guarded on
        // `slot_for_run(...).is_none()` (`requeue_probe_front`,
        // `handle_probe_run`'s post-insert re-check) could have passed that
        // guard and landed a probe on this run's queue in that window. Now
        // that the slot mapping is actually gone, re-run the drain so that
        // probe does not strand reading `queued` forever. Idempotent: a no-op
        // when nothing landed in the window.
        let abandoned_late = self.abandon_pending_probes_for_terminated_run(run_id, "worker pane released");
        self.surface_undelivered_probes(
            run_id,
            &abandoned_late,
            ProbeDeliveryState::Abandoned,
            "the probe was queued in the window between the teardown drain and the slot mapping \
             being taken, against a run that was already going away",
        )
        .await;
        let request = EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: run_id.to_owned(),
            slot_id,
        });
        // Whether the app has actually told us the slot no longer hosts a
        // pane. This is what gates the WorkerPool handback below — see
        // `PANE_RELEASE_ACK_TIMEOUT` and the release site for why an
        // unconfirmed teardown must not be reported to the pool as "free".
        let pane_confirmed_released = match self.send_to_app(request, PANE_RELEASE_ACK_TIMEOUT).await {
            Ok(EngineToAppResponse::DetachWorkerPane { result: Ok(_) }) => {
                tracing::info!(run_id, slot_id, "detached tmux-hosted worker pane");
                true
            }
            Ok(EngineToAppResponse::DetachWorkerPane {
                result: Err(EngineToAppError::UnknownSlot),
            }) => {
                tracing::debug!(
                    run_id,
                    slot_id,
                    "release_worker_pane: app reports tmux viewer already detached",
                );
                true
            }
            Ok(other) => {
                tracing::warn!(
                    run_id,
                    slot_id,
                    ?other,
                    "release_worker_pane: app returned unexpected response",
                );
                false
            }
            // A disconnected app may still display its viewer until it reconnects.
            Err(SendToAppError::NotRegistered) => {
                tracing::warn!(
                    run_id,
                    slot_id,
                    "release_worker_pane: no app session registered; cannot confirm the pane is \
                     actually gone, treating as unconfirmed",
                );
                false
            }
            Err(err) => {
                tracing::warn!(?err, run_id, slot_id, "release_worker_pane: failed");
                false
            }
        };
        // Preserve the existing viewer-slot acknowledgement contract: terminal
        // claims with an unconfirmed detach are handed back by pool_claim_sweep.
        // Transient recovery terminalizes after preservation, so it explicitly
        // retains unconfirmed claims until then. Other nonterminal callers
        // release here because the sweep only considers terminal rows.
        // The tmux process has already been reaped.
        if let Some(worker_id) = boss_execution_contracts::try_worker_id_for_slot(slot_id) {
            let sweep_owns_handback =
                !pane_confirmed_released && (hold_unconfirmed_claim || self.execution_is_terminal(run_id));
            if sweep_owns_handback {
                tracing::warn!(
                    run_id,
                    slot_id,
                    grace_secs = boss_engine_runtime::pool_claim_sweep::LEAK_GRACE_SECS,
                    "release_worker_pane: app never confirmed the pane teardown; holding the worker \
                     pool claim so a fresh dispatch cannot land on a slot the app may still host \
                     (pool_claim_sweep reconciles it)",
                );
            } else {
                self.execution_coordinator
                    .release_worker_and_kick(&worker_id, run_id, None)
                    .await;
            }
        }
        // Dispatch can reuse the slot during the viewer-detach await or
        // the pool release above. Only retire this run's live state.
        self.live_worker_states.release_slot_for_run(run_id);
        // Tear down the per-slot live-status task. The manager
        // doesn't await the task's exit so a wedged Anthropic call
        // can't block the release path.
        self.live_status_manager.stop_slot_for_run(slot_id, run_id);
        // Bounded per-run caches; work_runs remains the durable source.
        self.forget_run_caches(run_id);
        self.forget_approval_watch(run_id);
        self.broadcast_live_worker_states().await;
        // A slot was mapped, so a worker had finished spawning: its pane
        // was torn down and (above) its OS process tree signalled. Report
        // `Reaped` so the caller may free the workspace lease.
        PaneReleaseOutcome::Reaped
    }

    pub(super) fn forget_run_caches(&self, run_id: &str) {
        self.transcript_path_cache.forget(run_id);
        self.run_cost_capture.forget(run_id);
        self.agy_background_tasks.forget(run_id);
        self.wait_registry.forget(run_id);
        if self
            .work_db
            .get_execution(run_id)
            .is_ok_and(|execution| execution.status.is_terminal())
        {
            for prefix in ["kiro_credit_recovery", "kiro_pending_resume"] {
                if let Err(error) = self.work_db.delete_metadata(&format!("{prefix}.{run_id}")) {
                    tracing::warn!(run_id, %error, "could not clean settled Kiro recovery");
                }
            }
        }
    }
}
