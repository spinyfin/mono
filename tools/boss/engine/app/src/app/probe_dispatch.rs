//! Deliver a reserved probe through the shared pane transport and record evidence.

use super::*;

enum InterruptSpawn {
    Spawned(ProbeDispatchOutcome),
    Direct(Box<super::probes::PendingProbe>),
}

fn spawn_reserved_interrupt_if_needed(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    posture: PaneInputPosture,
    probe: super::probes::PendingProbe,
) -> InterruptSpawn {
    if probe.interrupt && posture != PaneInputPosture::Parked {
        server_state.mark_in_flight_probe_interrupting(run_id, &probe.probe_id);
        let server = server_state.clone();
        let run = run_id.to_owned();
        boss_task_scope::spawn(super::probe_interrupt::reserved_interrupt_task(
            server, run, slot_id, probe,
        ));
        return InterruptSpawn::Spawned(ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected));
    }
    InterruptSpawn::Direct(Box::new(probe))
}

pub(super) async fn write_claimed_probe(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    posture: PaneInputPosture,
    probe: super::probes::PendingProbe,
    success_message: &'static str,
) -> ProbeDispatchOutcome {
    let probe = match spawn_reserved_interrupt_if_needed(server_state, run_id, slot_id, posture, probe) {
        InterruptSpawn::Spawned(outcome) => return outcome,
        InterruptSpawn::Direct(probe) => *probe,
    };
    let probe_id = probe.probe_id.clone();
    // Out of the queue means out of `Queued` — before the first `.await`, so
    // the lifecycle table can never claim a delivery is still pending for a
    // probe that is no longer anywhere a dispatcher will find it. `Injected`
    // is corrected to the real outcome below, and reset to `Queued` on the
    // requeue path.
    server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Injected);
    let parked = !posture.is_mid_turn();
    // Register before writing, so prompt evidence racing the write is retained.
    server_state.mark_in_flight_probe_awaiting_turn_start(run_id, &probe_id, &probe.text);
    match server_state
        .send_pane_text_checked_for_probe(run_id, slot_id, &probe.text, Some(&probe_id))
        .await
    {
        Ok(()) => {
            // The claim is conditional on somebody being home: a pane write
            // returning Ok proves tmux accepted the keys, not that a process
            // read them.
            let intended = if parked {
                ProbeDeliveryState::Injected
            } else {
                ProbeDeliveryState::Buffered
            };
            let state =
                record_pane_write_outcome(server_state, run_id, slot_id, &probe_id, intended, success_message).await;
            if parked && !state.is_undeliverable() {
                server_state.mark_probe_written(&probe_id);
                super::parked_delivery::watch_parked_write(server_state, run_id, slot_id, &probe_id, probe.text);
            }
            ProbeDispatchOutcome::Dispatched(state)
        }
        Err(PaneSendFailure::Tmux(error)) if error.is::<super::pane_provider_limit::ProviderLimitDialogOnScreen>() => {
            if error
                .downcast_ref::<super::pane_provider_limit::ProviderLimitDialogOnScreen>()
                .is_some_and(super::pane_provider_limit::ProviderLimitDialogOnScreen::requeue_failed)
            {
                tracing::warn!(
                    run_id,
                    slot_id,
                    probe_id = %probe_id,
                    %error,
                    "provider-limit requeue failed; returning claimed probe to queue for retry",
                );
                server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
                return settle_released_probe_for_dispatch(
                    server_state,
                    run_id,
                    probe,
                    "the provider-limit requeue failed and the run had already been released, so there \
                     was nothing left to retry against",
                )
                .await;
            }
            let state = server_state
                .settle_provider_limited_probe(run_id, &probe_id, error.to_string())
                .await;
            ProbeDispatchOutcome::Dispatched(state)
        }
        Err(PaneSendFailure::Tmux(error)) if error.is::<boss_tmux::BlockingDialogOnScreen>() => {
            server_state
                .settle_blocked_probe(run_id, &probe_id, error.to_string())
                .await;
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Abandoned)
        }
        Err(PaneSendFailure::DriverExited {
            expected_driver_binary,
            observed_process,
        }) => {
            // `send_pane_text_checked` synchronously terminalized the run and
            // released its pane, which orphaned this in-flight probe with a
            // durable lifecycle record. Never requeue text for a process that
            // is gone: a later redispatch gets a new run and its own prompt.
            tracing::error!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                expected_driver_binary,
                observed_process,
                "probe refused because the foreground driver exited; run terminalized before any pane text was written",
            );
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Orphaned)
        }
        Err(PaneSendFailure::Tmux(error)) if error.is::<super::wait_resume::WaitResumePreflight>() => {
            server_state.release_wait_resume_preflight(run_id, probe, &format!("{error:#}"));
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Dropped)
        }
        Err(err) => {
            let confirmed_pre_write = matches!(
                &err,
                PaneSendFailure::Tmux(error) if error.is::<boss_tmux::PreWriteFailure>()
            );
            if !confirmed_pre_write && server_state.wait_resume_write_uncertain(&probe_id) {
                server_state.settle_uncertain_wait_resume_probe(
                    run_id,
                    &probe_id,
                    format!("wait resume write may have reached the pane; not redelivered: {err:?}"),
                );
                return ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed);
            }
            server_state.record_wait_resume_probe(
                &probe_id,
                "queued",
                &format!("delivery failed before pane write; retry on next observation: {err:?}"),
            );
            tracing::warn!(
                ?err,
                run_id,
                slot_id,
                probe_id = %probe_id,
                "probe injection failed; pushing text back onto queue",
            );
            // Back to the front of the queue with the same probe id — callers
            // waiting on the matching `ProbeReplied` must not see their id
            // silently reissued — and the run's delivery slot freed. If the
            // run's slot mapping is already gone, `release_probe_reservation`
            // settles the probe as `Abandoned` instead of requeuing it
            // against a dead run.
            server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
            settle_released_probe_for_dispatch(
                server_state,
                run_id,
                probe,
                "the pane write failed and the run had already been released, so there was \
                 nothing left to retry against",
            )
            .await
        }
    }
}

/// Record the outcome of a successful pane write, downgrading `intended` to
/// [`ProbeDeliveryState::Orphaned`] when the worker's own process has already
/// exited or the run's pane has already been released out from under this
/// write, and log the result. Returns the state actually recorded.
///
/// A pane write returning `Ok` only means tmux accepted the keys. A
/// pane whose foreground process has already exited (observed with `codex`)
/// accepts those bytes with nobody to read them, so a `consumed` status alone
/// is not evidence anyone read the text — the engine checks liveness before
/// making that claim.
///
/// **Async, and must be awaited before this run's pane can be torn down
/// again.** The claim (`try_reserve_probe_for_delivery`) and this recording
/// happen on opposite sides of the pane-write round trip, so a concurrent
/// teardown (`release_worker_pane`, reached from completion, `bossctl agents
/// stop`, or a dead-pid sweep) can run in between. `orphan_in_flight_probe_for_terminated_run`
/// only sees the reservation if it is still in the in-flight table *when
/// teardown runs* — for the `Injected` state that call is mid-flight in, it
/// declines to touch it (that write task owns the outcome), which is exactly
/// this function. So this function — not just teardown — must re-check
/// whether the run's pane is still the one that was written into before it
/// claims `Consumed`/`Buffered`: otherwise a probe written into a pane that
/// was released microseconds later would settle `Consumed` forever, with
/// nothing left to correct it. The recheck is the slot mapping, not
/// liveness: teardown clears `worker_registry`'s `run_id → slot_id` entry
/// before this function's caller could plausibly still be waiting on
/// `send_to_app`, so a mapping that no longer points at `slot_id` means the
/// pane this write went into is gone.
///
/// Every branch that settles `Orphaned` also surfaces it
/// ([`ServerState::surface_undelivered_probe`]) — the engine must not
/// silently record a terminal-as-far-as-we-know state and tell nobody, which
/// is the same defect the teardown-orphan path exists to avoid.
pub(super) async fn record_pane_write_outcome(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    probe_id: &str,
    intended: ProbeDeliveryState,
    success_message: &'static str,
) -> ProbeDeliveryState {
    if server_state.run_process_probes_dead(run_id) {
        tracing::warn!(
            run_id,
            slot_id,
            probe_id,
            would_have_recorded = intended.as_str(),
            "pane write succeeded but the worker's recorded process is gone (kill(pid,0)=ESRCH); \
             the bytes reached a pane nobody is reading — recording orphaned, not delivered",
        );
        server_state.set_probe_lifecycle_detail(
            probe_id,
            ProbeDeliveryState::Orphaned,
            Some(
                "the pane write succeeded but the worker's process had already exited, so nothing \
                 consumed the text; re-issue against a live worker"
                    .to_owned(),
            ),
        );
        server_state
            .surface_undelivered_probe(
                run_id,
                probe_id,
                ProbeDeliveryState::Orphaned,
                "the pane write succeeded but the worker's recorded process had already exited",
            )
            .await;
        return ProbeDeliveryState::Orphaned;
    }
    if server_state.worker_registry.slot_for_run(run_id) != Some(slot_id) {
        tracing::warn!(
            run_id,
            slot_id,
            probe_id,
            would_have_recorded = intended.as_str(),
            "pane write succeeded but the run's pane was released (or reassigned) before this \
             outcome was recorded; recording orphaned, not delivered",
        );
        server_state.set_probe_lifecycle_detail(
            probe_id,
            ProbeDeliveryState::Orphaned,
            Some(
                "the pane write succeeded but the run's pane was torn down before the outcome \
                 could be recorded, so nothing was left to act on the text; re-issue against a \
                 live worker"
                    .to_owned(),
            ),
        );
        server_state
            .surface_undelivered_probe(
                run_id,
                probe_id,
                ProbeDeliveryState::Orphaned,
                "the pane write succeeded but the run's pane was torn down before the outcome \
                 could be recorded",
            )
            .await;
        return ProbeDeliveryState::Orphaned;
    }
    // Only from `Injected`, which is what every caller set before its write:
    // the turn the write starts can begin, and even end, before this runs, and
    // a state that path already recorded must not be overwritten.
    let state = server_state
        .advance_probe_lifecycle(
            probe_id,
            ProbeDeliveryState::Injected,
            intended,
            Some(success_message.to_owned()),
        )
        .unwrap_or(intended);
    tracing::info!(run_id, slot_id, probe_id, state = state.as_str(), "{success_message}");
    state
}

async fn settle_released_probe_for_dispatch(
    server_state: &ServerState,
    run_id: &str,
    probe: super::probes::PendingProbe,
    abandoned_detail: &str,
) -> ProbeDispatchOutcome {
    let probe_id = probe.probe_id.clone();
    match server_state.release_probe_reservation(run_id, probe).outcome {
        super::probes::ProbeRequeueOutcome::Requeued => ProbeDispatchOutcome::RequeuedAfterFailure,
        super::probes::ProbeRequeueOutcome::Withdrawn => ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Dropped),
        super::probes::ProbeRequeueOutcome::Abandoned => {
            server_state
                .surface_undelivered_probe(run_id, &probe_id, ProbeDeliveryState::Abandoned, abandoned_detail)
                .await;
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Abandoned)
        }
    }
}

/// How long a mid-turn probe's pane write waits for a `UserPromptSubmit`
/// hook to confirm the CLI actually enqueued it, before treating the
/// write as unverified and escalating to Stop-boundary delivery. This
/// is the exact injection point implicated in the probe-6 incident:
/// text written into the pane while the worker was mid-turn, which
/// the CLI's TUI never enqueued as a pending prompt.
const MID_TURN_PROBE_VERIFY_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) async fn inject_claimed_probe(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    posture: PaneInputPosture,
    probe: super::probes::PendingProbe,
) -> ProbeDispatchOutcome {
    if matches!(probe.origin, super::probes::ProbeOrigin::WaitResume(_)) {
        return write_claimed_probe(
            server_state,
            run_id,
            slot_id,
            PaneInputPosture::Parked,
            probe,
            "idle wait fallback written; awaiting turn evidence",
        )
        .await;
    }
    let (transcript_path, offset_bytes) = server_state.in_flight_probe_snapshot(run_id, &probe.probe_id);
    let probe = match spawn_reserved_interrupt_if_needed(server_state, run_id, slot_id, posture, probe) {
        InterruptSpawn::Spawned(outcome) => return outcome,
        InterruptSpawn::Direct(probe) => *probe,
    };
    let marked_text = format!("{} {}", super::probe_interrupt::NUDGE_NOTICE, probe.text);
    let probe_id = probe.probe_id.clone();
    // Lifecycle `Injected` only after the posture guard has passed and the
    // probe has been claimed (we are about to write). A short-circuit before
    // the claim leaves the probe at `Queued`.
    server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Injected);
    server_state.mark_in_flight_probe_awaiting_turn_start(run_id, &probe_id, &probe.text);
    match server_state
        .inject_pane_text_verified(
            PaneInjectRequest::builder()
                .run_id(run_id)
                .slot_id(slot_id)
                .text(marked_text)
                .maybe_transcript_path(transcript_path.as_deref())
                .offset_bytes(offset_bytes)
                .verify_timeout(MID_TURN_PROBE_VERIFY_TIMEOUT)
                .posture(posture)
                .build(),
        )
        .await
    {
        PaneInjectOutcome::Confirmed => {
            tracing::info!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                "probe injected mid-turn (delivery confirmed)",
            );
            // No liveness downgrade here: `Confirmed` means the worker's own
            // `UserPromptSubmit` hook fired, or the text was found in its
            // transcript. That is direct evidence of consumption by a live
            // process — strictly stronger than a `kill(pid, 0)` probe.
            server_state.settle_awaiting_probe(
                run_id,
                &probe_id,
                true,
                "matching prompt evidence confirmed delivery".to_owned(),
            );
            server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Consumed);
            server_state.set_probe_submission(&probe_id, true, Some(ProbeResumeEvidence::Confirmed));
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Consumed)
        }
        outcome
            if matches!(outcome, PaneInjectOutcome::PaneEcho)
                || (matches!(outcome, PaneInjectOutcome::Unconfirmed) && !posture.is_mid_turn()) =>
        {
            // The worker parked before the write. Verify submission with
            // the same bounded watch as any other parked pane write.
            server_state.mark_in_flight_probe_awaiting_turn_start(run_id, &probe_id, &probe.text);
            let state = record_pane_write_outcome(
                server_state,
                run_id,
                slot_id,
                &probe_id,
                ProbeDeliveryState::Injected,
                "probe written into parked pane; awaiting submission evidence",
            )
            .await;
            if !state.is_undeliverable() {
                server_state.mark_probe_written(&probe_id);
                super::parked_delivery::watch_parked_write(server_state, run_id, slot_id, &probe_id, probe.text);
            }
            ProbeDispatchOutcome::Dispatched(state)
        }
        PaneInjectOutcome::Buffered => {
            // Queued input is not model receipt. Keep the claim until a
            // matching prompt or transcript confirms it, or delivery expires.
            tracing::info!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                "probe injected and buffered by the mid-turn agent; \
                 it will be picked up as a prompt when the composer drains",
            );
            let state = server_state
                .advance_probe_lifecycle(
                    &probe_id,
                    ProbeDeliveryState::Injected,
                    ProbeDeliveryState::Buffered,
                    None,
                )
                .unwrap_or(ProbeDeliveryState::Undeliverable);
            ProbeDispatchOutcome::Dispatched(state)
        }
        PaneInjectOutcome::Unconfirmed | PaneInjectOutcome::PaneEcho => {
            tracing::warn!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                timeout = ?MID_TURN_PROBE_VERIFY_TIMEOUT,
                "probe write reached the pane but delivery could not be confirmed within the \
                 verification window; NOT auto-redelivering (the corrected probe-6 understanding is that \
                 the text likely still reached the worker) — recording Unconfirmed and leaving \
                 redelivery to whoever is watching the probe topic",
            );
            server_state.set_probe_lifecycle_detail(
                &probe_id,
                ProbeDeliveryState::Unconfirmed,
                Some(format!(
                    "pane write succeeded but no UserPromptSubmit hook or transcript match appeared within \
                     {MID_TURN_PROBE_VERIFY_TIMEOUT:?}; not auto-redelivered (redelivery risks a duplicate \
                     instruction) — re-issue deliberately if the worker shows no sign of it"
                )),
            );
            // The claim is deliberately *kept*: the text may well have been
            // consumed even though we couldn't confirm it, so a reply at the
            // next turn boundary should still be captured rather than
            // silently dropped.
            server_state
                .topic_broker
                .publish(
                    &probe_topic(run_id),
                    FrontendEventEnvelope::push(FrontendEvent::ProbeDeliveryEscalated {
                        run_id: run_id.to_owned(),
                        probe_id,
                        reason: "delivery unconfirmed after mid-turn pane injection (not re-delivered)".to_owned(),
                    }),
                )
                .await;
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed)
        }
        PaneInjectOutcome::NotAcceptingInput { activity } => {
            // Race: activity flipped after the guard. Leave the probe queued
            // for a later boundary; this is still expected mid-turn deferral,
            // not a delivery escalation.
            tracing::debug!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                activity = activity.map(boss_protocol::WorkerActivity::as_str),
                "probe refused after claim (activity race); re-queuing for a later boundary",
            );
            server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
            settle_released_probe_for_dispatch(
                server_state,
                run_id,
                probe,
                "the worker's posture flipped after the claim and the run had already been \
                 released, so there was no later boundary to re-queue against",
            )
            .await
        }
        PaneInjectOutcome::SendFailed(PaneSendFailure::Tmux(error))
            if error.is::<super::pane_provider_limit::ProviderLimitDialogOnScreen>() =>
        {
            if error
                .downcast_ref::<super::pane_provider_limit::ProviderLimitDialogOnScreen>()
                .is_some_and(super::pane_provider_limit::ProviderLimitDialogOnScreen::requeue_failed)
            {
                tracing::warn!(
                    run_id,
                    slot_id,
                    probe_id = %probe_id,
                    %error,
                    "provider-limit requeue failed during mid-turn probe; returning claimed probe to queue for retry",
                );
                server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
                return settle_released_probe_for_dispatch(
                    server_state,
                    run_id,
                    probe,
                    "the provider-limit requeue failed and the run had already been released, so there \
                     was nothing left to retry against",
                )
                .await;
            }
            let state = server_state
                .settle_provider_limited_probe(run_id, &probe_id, error.to_string())
                .await;
            ProbeDispatchOutcome::Dispatched(state)
        }
        PaneInjectOutcome::SendFailed(PaneSendFailure::Tmux(error))
            if error.is::<boss_tmux::BlockingDialogOnScreen>() =>
        {
            server_state
                .settle_blocked_probe(run_id, &probe_id, error.to_string())
                .await;
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Abandoned)
        }
        PaneInjectOutcome::SendFailed(PaneSendFailure::DriverExited {
            expected_driver_binary,
            observed_process,
        }) => {
            // The shared write layer already terminalized and released this
            // run. `release_worker_pane` records the in-flight probe as
            // orphaned, so do not requeue arbitrary prose for a shell that
            // no longer belongs to a live agent.
            tracing::error!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                expected_driver_binary,
                observed_process,
                "mid-turn probe refused because the driver exited before input; run terminalized",
            );
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Orphaned)
        }
        PaneInjectOutcome::SendFailed(failure) => {
            tracing::warn!(
                ?failure,
                run_id,
                slot_id,
                probe_id = %probe_id,
                "mid-turn probe injection failed; pushing back onto queue",
            );
            server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
            settle_released_probe_for_dispatch(
                server_state,
                run_id,
                probe,
                "the mid-turn pane write failed and the run had already been released, so \
                 there was nothing left to retry against",
            )
            .await
        }
    }
}

/// Queue non-interrupting conflict notices through a weak server handle,
/// avoiding a ServerState -> CoreSweepHost -> notifier reference cycle.
pub(super) struct WeakServerStateWorkerNotifier(pub(super) Weak<ServerState>);

#[async_trait]
impl boss_engine_runtime::conflict_watch::LiveWorkerNotifier for WeakServerStateWorkerNotifier {
    async fn notify_live_worker(&self, execution_id: &str, text: String) {
        if let Some(state) = self.0.upgrade() {
            let probe_id = state.queue_engine_probe(execution_id.to_owned(), text, probes::ProbeOrigin::AutoNudge);
            if !state.run_can_take_queued_probes(execution_id) {
                state.abandon_pending_probes_for_terminated_run(execution_id, "worker released during conflict notice");
                return;
            }
            state.deliver_task_update_notice(execution_id, &probe_id).await;
        }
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

    async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        self.resume_kiro_turn_verified(run_id, text, skip_interrupt).await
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
        self.resume_kiro_turn_verified(run_id, text, true).await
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

