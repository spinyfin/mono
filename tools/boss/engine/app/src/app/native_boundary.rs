//! Native boundary validation and completion routing.
use super::*;

/// Consecutive 1-second watch ticks with no active native turn and an closed
/// admission fence before queued boundary-only probes fail terminally instead
/// of sitting `queued` with no turn running to emit a future boundary.
const UNSETTLED_IDLE_QUEUE_MAX_TICKS: u32 = 6;

struct NativeWatchGuard {
    weak: std::sync::Weak<ServerState>,
    run_id: String,
}

impl Drop for NativeWatchGuard {
    fn drop(&mut self) {
        if let Some(state) = self.weak.upgrade() {
            state
                .native_control_watches
                .lock()
                .expect("native_control_watches mutex poisoned")
                .remove(&self.run_id);
        }
    }
}

impl ServerState {
    pub(super) async fn fail_native_control(&self, run_id: &str, detail: &str) {
        if let Some(control) = self.boundary_control_for_run(run_id) {
            let _ = control.stop_delivery();
        }
        loop {
            let Ok(execution) = self.work_db.get_execution(run_id) else {
                return;
            };
            self.completion_handler
                .finalize_driver_terminal_error(&execution, detail)
                .await;
            if self.work_db.get_execution(run_id).is_ok_and(|e| e.status.is_terminal()) {
                let _ = self.release_worker_pane(run_id).await;
                return;
            }
            tracing::error!(
                run_id,
                "native control failure not yet durable; retrying before teardown"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    pub(super) fn start_native_control_watch(&self, run_id: &str) {
        if self.boundary_control_for_run(run_id).is_none() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !self
            .native_control_watches
            .lock()
            .expect("native_control_watches mutex poisoned")
            .insert(run_id.to_owned())
        {
            return;
        }
        let weak = self._self_weak.clone();
        let run_id = run_id.to_owned();
        handle.spawn(async move {
            let _guard = NativeWatchGuard {
                weak: weak.clone(),
                run_id: run_id.clone(),
            };
            let mut unsettled_idle_ticks: u32 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(state) = weak.upgrade() else { return };
                let Ok(execution) = state.work_db.get_execution(&run_id) else {
                    return;
                };
                if execution.status.is_terminal() {
                    state
                        .deferred_native_boundaries
                        .lock()
                        .expect("native boundaries mutex poisoned")
                        .remove(&run_id);
                    return;
                }
                let Some(control) = state.boundary_control_for_run(&run_id) else {
                    return;
                };
                if let Err(error) = control.check_health() {
                    state.fail_native_control(&run_id, &format!("{error:#}")).await;
                    return;
                }
                state.retry_native_boundary(&run_id).await;
                // Re-attempt queued delivery each tick after completion. A Stop
                // may race the final JSONL flush or an input fence, and no
                // further Stop is guaranteed from an already idle composer.
                if state.pending_probe_count(&run_id) > 0 {
                    if control.input_ready().unwrap_or(false) {
                        unsettled_idle_ticks = 0;
                        super::worker_events::dispatch_probe_now(&state, &run_id).await;
                    } else if state.kiro_probe_delivery_enabled()
                        && (control.delivery_stopped().unwrap_or(false)
                            || (!state.native_input_admission_pending(&run_id, control.as_ref())
                                && !state.has_in_flight_probe(&run_id)
                                && !control.interrupt_active().unwrap_or(false)
                                && control.interrupt_generation().ok().flatten().is_none()))
                    {
                        unsettled_idle_ticks = unsettled_idle_ticks.saturating_add(1);
                        let stopped = control.delivery_stopped().unwrap_or(false);
                        if stopped || unsettled_idle_ticks >= UNSETTLED_IDLE_QUEUE_MAX_TICKS {
                            let detail = format!(
                                "native turn ended without opening prompt admission ({})",
                                control
                                    .unsettled_detail()
                                    .unwrap_or_else(|err| format!("could not read native state: {err:#}"))
                            );
                            let drained = state.drain_pending_probes(&run_id, ProbeDeliveryState::Abandoned, &detail);
                            if !drained.is_empty() {
                                state
                                    .surface_undelivered_probes(
                                        &run_id,
                                        &drained,
                                        ProbeDeliveryState::Abandoned,
                                        &detail,
                                    )
                                    .await;
                            }
                            unsettled_idle_ticks = 0;
                        }
                    } else {
                        unsettled_idle_ticks = 0;
                    }
                } else {
                    unsettled_idle_ticks = 0;
                }
            }
        });
    }

    /// Hold the entire boundary fanout until native evidence is complete, so
    /// completion-generated probes retain their ordinary ordering.
    pub(super) fn defer_native_boundary(
        &self,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> bool {
        let Some(run) = incoming.run_id.as_deref().filter(|_| incoming.is_turn_boundary()) else {
            return false;
        };
        let Some(control) = self.boundary_control_for_run(run) else {
            return false;
        };
        if control.completion_ready().unwrap_or(false) {
            return false;
        }
        if let Ok(Some(generation)) = control.completion_generation() {
            self.deferred_native_boundaries
                .lock()
                .expect("native boundaries mutex poisoned")
                .insert(run.to_owned(), (generation, incoming.clone()));
        }
        true
    }

    pub(super) async fn retry_native_boundary(self: &Arc<Self>, run: &str) {
        let Some(control) = self.boundary_control_for_run(run) else {
            return;
        };
        let Ok(Some(current)) = control.completion_generation() else {
            return;
        };
        let ready = control.completion_ready().unwrap_or(false);
        let pending = {
            let mut pending = self
                .deferred_native_boundaries
                .lock()
                .expect("native boundaries mutex poisoned");
            if pending.get(run).is_some_and(|(generation, _)| *generation != current) {
                pending.remove(run);
            }
            if ready { pending.remove(run) } else { None }
        };
        if let Some((_, incoming)) = pending {
            super::worker_events::dispatch_worker_event_fanout(self, &incoming).await;
        }
    }

    pub(super) fn native_boundary_ready(&self, run_id: &str) -> bool {
        self.boundary_control_for_run(run_id)
            .is_none_or(|control| control.completion_ready().unwrap_or(false))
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

/// Stamp `work_runs.turn_boundary_at` for the run whose driver just reported a
/// turn boundary.
///
/// Keyed on [`boss_engine_runtime::events_socket::IncomingHookEvent::is_turn_boundary`] —
/// the driver-resolved signal — not on the `Stop` variant, so a driver whose
/// turn ends some other way records it too.
///
/// Best-effort by design: a failed write is logged and otherwise ignored.
pub(super) fn record_turn_boundary_on_stop(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    if !incoming.is_turn_boundary() {
        return;
    }
    let Some(run_id) = incoming.run_id.as_deref() else {
        return;
    };
    let at = boss_engine_live_worker_state::iso8601_utc(boss_engine_utils::epoch_time::now_epoch_secs());
    match server_state.work_db.record_run_turn_boundary_for_execution(run_id, &at) {
        Ok(true) => tracing::debug!(run_id, at = %at, "recorded turn boundary on run"),
        Ok(false) => tracing::debug!(
            run_id,
            "turn boundary observed before any run row existed; not recorded"
        ),
        Err(err) => tracing::warn!(
            run_id,
            ?err,
            "failed to record turn boundary on run; a one-shot worker's clean exit \
             will now be reaped as a death (fail-safe direction)",
        ),
    }
}
