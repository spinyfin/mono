//! Driver policy and durable failure for refused pane input.
use super::*;
use boss_tmux::Tmux;

impl ServerState {
    pub(super) fn native_boundary_ready(&self, run_id: &str) -> bool {
        self.boundary_control_for_run(run_id)
            .is_none_or(|control| control.input_ready().unwrap_or(false))
    }

    pub(super) async fn reject_invalid_native_boundary(
        &self,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> bool {
        if incoming.is_turn_boundary()
            && let Some(run_id) = incoming.run_id.as_deref()
            && let Some(control) = self.boundary_control_for_run(run_id)
            && let Err(error) = control.verify_boundary()
        {
            let _ = control.stop_delivery();
            if let Ok(execution) = self.work_db.get_execution(run_id) {
                self.completion_handler
                    .finalize_driver_terminal_error(
                        &execution,
                        &format!("Kiro configuration integrity failed at native boundary: {error:#}"),
                    )
                    .await;
            }
            return true;
        }
        false
    }

    pub(super) async fn settle_blocked_probe(&self, run_id: &str, probe_id: &str, detail: String) {
        self.take_in_flight_probe_if(run_id, probe_id, |_| true);
        self.set_probe_lifecycle_detail(
            probe_id,
            boss_protocol::ProbeDeliveryState::Abandoned,
            Some(detail.clone()),
        );
        self.surface_undelivered_probe(run_id, probe_id, boss_protocol::ProbeDeliveryState::Abandoned, &detail)
            .await;
    }

    pub(super) fn guard_pane_input(&self, run_id: &str, tmux: Tmux) -> anyhow::Result<Tmux> {
        anyhow::ensure!(
            !self.work_db.get_execution(run_id)?.status.is_terminal(),
            "execution is terminal; pane input refused"
        );
        let driver = self.pane_input_driver(run_id)?;
        Ok(tmux.with_blocking_dialog_markers(driver.blocking_dialog_markers()))
    }

    pub(super) fn pane_input_driver(&self, run_id: &str) -> anyhow::Result<Arc<dyn boss_engine_driver::AgentDriver>> {
        if let Some(slug) = self.work_db.launched_driver_slug(run_id)?
            && let Some(driver) = boss_engine_driver::DriverRegistry::shared().get_for_guard(&slug)
            && driver.boundary_control(run_id).is_some()
        {
            return Ok(driver.clone());
        }
        boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)
            .context("no spawned driver recorded for pane input")
    }

    pub(super) async fn settle_spoke_dialog_failure(
        &self,
        run_id: &str,
        outcome: &boss_execution_contracts::ControlOutcome,
    ) {
        if let boss_execution_contracts::ControlOutcome::Rejected { reason, .. } = outcome
            && boss_tmux::BlockingDialogOnScreen::is_delivery_rejection(reason)
        {
            if let Err(error) = self.completion_handler.fail_blocking_dialog(run_id, reason).await {
                tracing::error!(run_id, %error, "could not finalize spoke blocking-dialog failure");
            }
            let _ = self.release_worker_pane(run_id).await;
        }
    }

    pub(super) async fn settle_pane_input_failure(&self, run_id: &str, result: &anyhow::Result<()>) {
        if let Err(error) = result
            && error.downcast_ref::<boss_tmux::BlockingDialogOnScreen>().is_some()
        {
            if let Err(failure) = self
                .completion_handler
                .fail_blocking_dialog(run_id, &error.to_string())
                .await
            {
                tracing::error!(run_id, %failure, %error, "could not finalize blocking-dialog failure");
            }
            let release = self.release_worker_pane(run_id).await;
            tracing::error!(run_id, ?release, %error, "blocked worker pane released");
        }
    }
}

#[async_trait]
impl boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper for ServerState {
    async fn resubmit_prompt(&self, execution_id: &str) -> anyhow::Result<()> {
        self.resubmit_prompt_if(execution_id, || true).await.map(|_| ())
    }

    /// Route the driver-start-timeout reap through the same
    /// `release_worker_pane` tmux teardown as the stale-worker sweep:
    /// verifies and kills the recorded tmux session, signals the
    /// recorded pane pid's process group, releases the pool slot, and
    /// drops the live-state entry.
    async fn reap_worker(&self, execution_id: &str) {
        let _ = ServerState::release_worker_pane(self, execution_id).await;
    }
}

/// On the driver's turn boundary, ask the completion handler whether
/// the worker has produced a PR for its workspace branch. If so, the
/// linked task/chore moves to `in_review`, the execution finalises,
/// and the cube workspace is released. If not, an `awaiting_input`
/// signal is published for the execution topic so the pane indicator
/// can reflect that the worker is idle without losing the active
/// kanban state.
///
/// This is the gate the whole completion subsystem hangs off — PR-URL
/// capture, the Doing→Review transition, nudge/probe routing,
/// effort-escalation parsing. It opens on
/// [`boss_engine_runtime::events_socket::IncomingHookEvent::is_turn_boundary`], the
/// signal the run's driver produced through
/// [`boss_engine_driver::AgentDriver::turn_boundary`], rather than on the
/// `WorkerEvent::Stop` variant that only exists because Claude Code fires
/// a `Stop` hook. For Claude the two coincide exactly, so behaviour is
/// unchanged; for a driver whose turn ends some other way, completion
/// now follows the driver instead of needing a Claude-shaped event to
/// impersonate.
///
/// Runs **before** `dispatch_probe_on_stop` in the event loop so that
/// probes the completion handler queues (e.g. `PROBE_NO_PR`) are
/// visible when probe dispatch fires on the same boundary — if
/// completion ran after, those probes would stall until the next
/// boundary (which never arrives for a worker that is already idle).
pub(super) async fn dispatch_completion_on_stop(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    defer_finalization: bool,
) {
    if !incoming.is_turn_boundary()
        || incoming
            .run_id
            .as_deref()
            .is_some_and(|run| !server_state.native_boundary_ready(run))
    {
        return;
    }
    let Some(run_id) = incoming.run_id.as_deref() else {
        return;
    };
    if defer_finalization {
        server_state.defer_completion_for_parked_probe(run_id);
    }
    let outcome = boss_engine_utils::heap_future::on_heap(|| {
        server_state.completion_handler.on_stop_with_turn_end_deferrable(
            run_id,
            incoming.turn_boundary(),
            defer_finalization,
        )
    })
    .await;
    // Info-level so non-success outcomes (DetectorFailed, AwaitingInput,
    // StalePr, EmptyDiffPr) appear in the engine log without enabling
    // debug. The 2026-05-13 three-concurrent-workers regression had
    // zero log evidence because this was at debug — operators saw
    // `activity=idle` workers but no record of what `on_stop` returned.
    tracing::info!(run_id, ?outcome, "completion handler stop result");
}
