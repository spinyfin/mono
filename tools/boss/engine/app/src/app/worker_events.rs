//! Worker hook-event dispatch functions.
//!
//! Split out of `app.rs`; all `dispatch_*` functions that react to worker
//! hook events live here. Pure structural move — no behavioural change.

use super::probe_reply_text::read_assistant_reply;
use super::transcript_persist::persist_transcript_and_capture_cost;
pub(super) use super::transcript_persist::transcript_offset_for_run;
use super::*;
use boss_engine_completion::driver_transcript::driver_for_spawned_execution;
use boss_engine_driver::{AgentDriver, Capability, ClaudeDriver};
use boss_engine_live_worker_state::{ApplyEventOutcome, DriverSignalKind, HookOrigin};
use boss_engine_utils::heap_future::on_heap;

impl ServerState {
    /// Stamp a driver-originated signal and, if this run is the in-flight
    /// spawn-capability recovery canary, auto-resume a Breaker-origin pause.
    pub(super) async fn record_driver_signal(&self, run_id: &str, kind: DriverSignalKind) -> Option<u8> {
        let slot = self.live_worker_states.record_driver_signal(run_id, kind);
        if slot.is_some() {
            boss_engine_runtime::spawn_health::maybe_resume_after_canary_driver_signal(
                &self.spawn_health,
                &self.work_db,
                &self.execution_coordinator,
                self.dispatch_events.as_ref(),
                run_id,
            )
            .await;
        }
        slot
    }

    /// First call for a given `execution_id` returns `true` (and remembers
    /// it); every subsequent call for the same id returns `false`. Used to
    /// downgrade the post-hoc-interception loss-of-guards warning from a
    /// per-`PostToolUse`-event `warn!` to a per-execution one, so a
    /// long-running hookless-driver worker logs the signal once instead of
    /// once per tool call.
    fn should_warn_post_hoc_interception_loss(&self, execution_id: &str) -> bool {
        self.post_hoc_interception_warned
            .lock()
            .expect("post_hoc_interception_warned mutex poisoned")
            .insert(execution_id.to_owned())
    }
}

/// Update the per-slot LiveWorkerState for the run this hook event
/// belongs to and push the new snapshot on the
/// `worker.live_states` topic if anything changed. Hook events that
/// arrive before the run has been registered (e.g., the spawn flow
/// hasn't recorded the slot yet) are silently dropped — once the
/// registration lands, subsequent events will hit the live entry.
pub(super) fn worker_event_kind(event: &boss_protocol::WorkerEvent) -> &'static str {
    use boss_protocol::WorkerEvent;
    match event {
        WorkerEvent::SessionStart { .. } => "session_start",
        WorkerEvent::UserPromptSubmit { .. } => "user_prompt_submit",
        WorkerEvent::PreToolUse { .. } => "pre_tool_use",
        WorkerEvent::PostToolUse { .. } => "post_tool_use",
        WorkerEvent::PostToolBatch { .. } => "post_tool_batch",
        WorkerEvent::Stop { .. } => "stop",
        WorkerEvent::Notification { .. } => "notification",
        WorkerEvent::ToolPoll { .. } => "tool_poll",
        WorkerEvent::ModelProgress { .. } => "model_progress",
        WorkerEvent::SessionEnd { .. } => "session_end",
    }
}

/// The engine's [`boss_engine_runtime::stdout_progress::WorkerEventSink`]: a
/// file-tail driver's progress (`AgentJsonlFile`) lands here and takes the
/// identical fan-out the events-socket accept loop takes for a
/// `ProgressIngress::HookCallback` driver. This impl is the whole of the
/// file-tail arm's engine-side behaviour — everything downstream is shared
/// with the hook path, by construction.
///
/// Newtype around `Arc<ServerState>` because the orphan rule forbids
/// implementing `WorkerEventSink` (defined in `boss_engine_runtime`) on
/// `Arc<ServerState>` from this crate: `Arc` is foreign and `ServerState` is
/// local, but the combination is not a local type. Keep the wrapper so nobody
/// later tries to impl the trait on `Arc<ServerState>` directly.
pub(super) struct ServerEventSink(pub(super) Arc<ServerState>);

#[async_trait::async_trait]
impl boss_engine_runtime::stdout_progress::WorkerEventSink for ServerEventSink {
    fn progress_identity_store(&self) -> Option<Arc<dyn boss_engine_driver::ProgressIdentityStore>> {
        Some(self.0.work_db.clone())
    }

    fn record_driver_attach(&self, run_id: &str) {
        // Same evidence class `record_driver_signal` already treats as
        // authoritative for a hook payload's `transcript_path` (see
        // `DriverSignalKind::TranscriptPath`): proof the driver created its
        // transcript. Reused here rather than adding a new kind, because
        // "the engine saw the rollout grow, or attached to it" is the same
        // fact, just observed earlier — before any record in it has been
        // parsed rather than alongside the first one.
        let slot = self
            .0
            .live_worker_states
            .record_driver_signal(run_id, DriverSignalKind::TranscriptPath);
        if slot.is_some() {
            let server = Arc::clone(&self.0);
            let run_id = run_id.to_owned();
            boss_task_scope::spawn(async move {
                boss_engine_runtime::spawn_health::maybe_resume_after_canary_driver_signal(
                    &server.spawn_health,
                    &server.work_db,
                    &server.execution_coordinator,
                    server.dispatch_events.as_ref(),
                    &run_id,
                )
                .await;
            });
        }
    }

    async fn dispatch_worker_event(&self, incoming: boss_engine_runtime::events_socket::IncomingHookEvent) {
        dispatch_worker_event_fanout(&self.0, &incoming).await;
    }

    /// Put the milestone on the run's dispatch timeline so `bossctl dispatch`
    /// can answer "did the engine ever attach to this worker's rollout, and
    /// how long did that take?" — the question the 2026-09-13 breaker
    /// incident's two prior investigations could not answer from the run
    /// row alone.
    async fn record_ingress_observation(
        &self,
        run_id: &str,
        observation: boss_engine_runtime::agent_jsonl_progress::IngressObservation,
    ) {
        use boss_dispatch_events::{DispatchEvent, Outcome, Stage};
        use boss_engine_runtime::agent_jsonl_progress::IngressObservation;

        let (stage, outcome, details) = match observation {
            IngressObservation::Attached {
                path,
                session_id,
                discovery_secs,
            } => (
                Stage::FileIngressAttached,
                Outcome::Ok,
                serde_json::json!({
                    "path": path.display().to_string(),
                    "session_id": session_id,
                    "discovery_secs": discovery_secs,
                }),
            ),
            IngressObservation::DiscoveryOverdue {
                root,
                waited_secs,
                rejected_candidates,
            } => (
                Stage::FileIngressDiscoveryOverdue,
                Outcome::Ok,
                serde_json::json!({
                    "root": root.display().to_string(),
                    "waited_secs": waited_secs,
                    "rejected_candidates": rejected_candidates,
                    "overdue_after_secs": boss_engine_runtime::agent_jsonl_progress::DISCOVERY_OVERDUE_AFTER.as_secs(),
                }),
            ),
            IngressObservation::DiscoveryFailed {
                root,
                waited_secs,
                rejected_candidates,
                reason,
            } => (
                Stage::FileIngressDiscoveryFailed,
                Outcome::Error,
                serde_json::json!({
                    "root": root.display().to_string(),
                    "waited_secs": waited_secs,
                    "rejected_candidates": rejected_candidates,
                    "reason": reason,
                }),
            ),
        };
        // `run_id` is the execution id (see `dispatch_live_worker_state`).
        // The work item is a convenience for readers filtering the timeline
        // by item; a lookup miss must not lose the event.
        let mut event = DispatchEvent::new(stage, outcome, run_id).with_details(details);
        if let Ok(execution) = self.0.work_db.get_execution(run_id) {
            event = event.with_work_item(execution.work_item_id);
        }
        self.0.dispatch_events.emit(event).await;
    }
}

/// Fan one normalised worker event out to every engine subsystem that reacts
/// to worker progress, in the order those subsystems require.
///
/// Stages the event's unobserved-command marker, then runs
/// [`dispatch_staged_worker_event_fanout`]. This is the entry point for the
/// stdout/rollout stream ([`boss_engine_runtime::stdout_progress`]) and the
/// spoke projection. Hook-callback drivers' events arrive through
/// [`boss_engine_runtime::events_socket`], whose `dispatch_hook_events` stages
/// markers while the hook decode turn is held and then calls
/// [`dispatch_staged_worker_event_fanout`] directly.
pub(super) async fn dispatch_worker_event_fanout(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    dispatch_codex_unobserved_command_on_notification(server_state, incoming);
    dispatch_staged_worker_event_fanout(server_state, incoming).await;
}

/// Fan one normalised worker event out to every engine subsystem that reacts
/// to worker progress, in the order those subsystems require. This is where
/// every progress ingress converges.
///
/// Transport-agnostic on purpose: by the time an event reaches this function
/// the driver has already normalised it, so which transport carried it is no
/// longer observable — which is exactly the property that makes live-status,
/// the staleness sweeps, and the kanban see the same shapes from either one.
///
/// **Every caller must stage the event's unobserved-command marker first**,
/// either through [`dispatch_worker_event_fanout`] or through
/// `dispatch_hook_events` while the decode turn is held; calling this
/// directly without staging silently skips marker staging, and a following
/// `Stop` could then be evaluated before the marker is visible.
///
/// Ordering here is load-bearing; see the per-call comments.
///
/// Each stage's future is built by [`on_heap`], so this function's stack frame
/// holds a pointer per stage and not a copy of every stage's state machine.
/// Everything a worker event triggers runs beneath this frame, so its size is
/// paid on every dispatch; see [`boss_engine_utils::heap_future`]. Await a new
/// stage the same way.
/// Erases the concrete future type to `Pin<Box<dyn Future<Output = ()> + Send>>`
/// so `#[async_trait]` callers (`ServerEventSink`, `ServerApplier`, test
/// fixtures) prove `Send` once for this fan-out instead of re-walking its
/// nested coroutine tree under each method's own where-clauses.
pub(super) fn dispatch_staged_worker_event_fanout<'a>(
    server_state: &'a Arc<ServerState>,
    incoming: &'a boss_engine_runtime::events_socket::IncomingHookEvent,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    on_heap(|| dispatch_staged_worker_event_fanout_inner(server_state, incoming))
}

async fn dispatch_staged_worker_event_fanout_inner(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    if server_state.reject_invalid_native_boundary(incoming).await {
        return;
    }
    if server_state.defer_native_boundary(incoming) {
        return;
    }
    // Restart the idle delivery budget for queued project-plan review probes
    // before activity leaves Working, so a decision recorded during a long
    // turn is not expired in the gap between going idle and dispatch.
    if incoming.is_turn_boundary()
        && let Some(run_id) = incoming.run_id.as_deref()
    {
        server_state.restart_queued_project_plan_review_probe_deadlines(run_id);
    }
    let fanout_seq = server_state.next_fanout_seq();
    // Audit *before* the live-state fan-out
    // so an engine-side mismatch in the
    // dispatch path can't drop the audit line
    // — the deny is enforced harness-side by
    // claude already, this is the independent
    // forensic record. See
    // [`worker_sandbox_audit`] for why.
    boss_engine_runtime::worker_sandbox_audit::record_if_sandbox_attempt(
        &server_state.dispatch_event_root,
        incoming.run_id.as_deref(),
        &incoming.event,
    );
    on_heap(|| server_state.publish_hook_derived_events(incoming)).await;
    let stale_boundary = dispatch_live_worker_state_outcome(server_state, incoming).await;
    if on_heap(|| server_state.requeue_on_grok_stop_failure_if_provider_limited(incoming)).await {
        return;
    }
    server_state.watch_approval_prompt(incoming);
    // Codex guard-trace observation: record whether this turn's PreToolUse
    // guards ran and what they decided — and, when tool calls ran with no
    // guard invocation at all, that Boss's command guardrails were not
    // enforced for it. Nothing in Codex's own stream carries either fact.
    dispatch_codex_guard_trace_on_notification(server_state, incoming);
    // Editorial PreToolUse audit: evaluate every
    // `gh pr|issue` Bash invocation against the
    // product's editorial rules and record the
    // decision in `editorial_actions`. Fire-and-
    // forget; never blocks the event dispatch.
    on_heap(|| dispatch_editorial_on_pretooluse(server_state, incoming)).await;
    // Post-hoc interception fallback: for any driver
    // that lacks real-time PreToolUse hooks (the
    // ToolUseInterception Degrade path), this is the
    // only place editorial/path/revision-PR/
    // checkleft loss ever gets surfaced. No-op for
    // Claude, which already ran those guards above.
    on_heap(|| dispatch_post_hoc_interception_on_post_tool_use(server_state, incoming)).await;
    // Probes fire on PostToolUse so the
    // coordinator can redirect a worker
    // mid-task without waiting for Stop —
    // which, for a long autonomous turn, is
    // effectively the worker's terminal one.
    // The tool call has already returned at
    // this point, so no in-flight work is lost.
    let _ = on_heap(|| dispatch_probe_on_post_tool_use(server_state, incoming)).await;
    // ProbeReplied runs first: emit the reply for the
    // prior probe before dispatching the next one so
    // a single Stop never fires both reply and dispatch
    // for the same probe (the reply text hasn't been
    // written yet at dispatch time).
    //
    // Durably record the boundary BEFORE anything reacts to it, so it
    // survives a completion handler that errors, an engine restart, or the
    // pane going away milliseconds later.
    record_turn_boundary_on_stop(server_state, incoming);
    let boundary_seq = incoming.connection.ingress_seq;
    let pre_probe_interrupt_boundary = incoming.is_turn_boundary()
        && incoming.run_id.as_deref().is_some_and(|run_id| {
            server_state.consume_pre_probe_interrupt_boundary(run_id, fanout_seq, stale_boundary, boundary_seq)
                || server_state
                    .acp_workers
                    .consume_socket_probe_boundary(run_id, boundary_seq)
        });
    on_heap(|| dispatch_probe_reply_on_stop_for_boundary(server_state, incoming, pre_probe_interrupt_boundary)).await;
    // Dispatch expired-wait fallback AFTER collecting the triggering Stop's
    // reply so the reply-before-dispatch invariant holds for every transport
    // (ACP, spoke, and local tmux).
    let wait_resume_outcome = if !stale_boundary
        && !incoming.connection.from_subagent
        && let Some(run_id) = incoming.run_id.as_deref()
        && server_state.live_worker_states.wait_resume_token(run_id).is_some()
    {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        on_heap(|| server_state.resume_expired_wait(run_id, now)).await
    } else {
        None
    };
    // **Probe dispatch runs on both sides of completion, and that is
    // load-bearing in each direction.**
    //
    // *Before* completion, for a probe that was already queued when this
    // boundary arrived. Such a probe was accepted with a `next_turn_boundary`
    // commitment, and this is that boundary. Completion is entitled to
    // conclude the run is finished and call `release_worker_pane`, whose
    // teardown drain settles every still-queued probe as `Abandoned` — so
    // with completion running first, the *only* delivery opportunity a
    // driver-that-takes-no-mid-turn-input ever gets was being consumed by the
    // teardown of the run it was promised against. For an autonomous worker
    // whose next turn boundary is also its last (it opens its PR and stops)
    // that made abandonment a certainty rather than a race, and the engine
    // broke a commitment it had already reported as accepted. The pre-pass is
    // inert when nothing is queued, which is almost every boundary.
    //
    // The pre-pass outcome is load-bearing, not discarded: a pane write alone
    // does not make good on the `next_turn_boundary` commitment, because a
    // worker whose pane is torn down microseconds later never gets a turn to
    // act on what was written — that's a written-but-inert instruction, not a
    // delivered one. So when the pre-pass actually delivered the probe (the
    // worker's CLI took it as a prompt, or a buffering driver queued it in its
    // composer), this boundary's completion handler still runs in full —
    // the stale-Stop guard, the `stop_seen` stamp, `StopReason::Other`
    // handling, and every kind-specific finalizer all execute exactly as
    // they would otherwise — but the generic PR-detection/nudge/park
    // decision inside it is withheld (`StopOutcome::DeferredForProbeTurn`):
    // the worker gets the turn it needs to act on the instruction, and that
    // one decision is re-evaluated fresh at the `Stop` that turn produces.
    // The existing nudge/stale sweeps are the backstop if that `Stop` never
    // comes. When the pre-pass did not deliver (nothing was queued, no
    // injectable posture, etc.) completion runs exactly as before, with
    // nothing withheld.
    //
    // *After* completion — regardless of whether the pre-pass delivered —
    // for a probe the completion handler queued during this same fan-out
    // (e.g. PROBE_NO_PR). Those must go out on the Stop that triggered them
    // rather than waiting for the next one, which for a now-idle worker never
    // comes.
    //
    // The two passes cannot both deliver: a probe claimed by the pre-pass
    // holds the run's single in-flight slot, so if completion still ran (the
    // pre-pass did not deliver) the post-pass reports `AlreadyInFlight` and
    // leaves the completion nudge queued — exactly what the single
    // post-completion pass did before, since a pre-existing probe already sat
    // ahead of the nudge in the queue.
    let pre_pass = on_heap(|| dispatch_probe_on_stop(server_state, incoming)).await;
    let stop_reason = match &incoming.event {
        boss_protocol::WorkerEvent::Stop { stop_reason, .. } => Some(*stop_reason),
        _ => None,
    };
    let acp_continuation_deferred = incoming.is_turn_boundary()
        && incoming.run_id.as_deref().is_some_and(|run_id| {
            let can_auto_continue =
                !server_state.execution_is_terminal(run_id) && !server_state.probe_delivery_slot_blocked(run_id);
            server_state
                .acp_workers
                .consume_continuation_boundary(run_id, boundary_seq, stop_reason, can_auto_continue)
        });
    if incoming.is_turn_boundary()
        && let Some(run_id) = incoming.run_id.as_deref()
    {
        server_state
            .acp_workers
            .note_stop_boundary_observed(run_id, boundary_seq);
    }
    // A boundary that lands while an interrupting delivery holds its claim
    // and has not written yet is the engine's own interrupt taking effect,
    // not the worker stopping, and the probe is about to be written. The
    // worker is owed the same turn, for the same reason.
    let defer_finalization = pre_pass_delivered_a_probe(pre_pass)
        || wait_resume_outcome.is_some_and(pre_pass_delivered_a_probe)
        || pre_probe_interrupt_boundary
        || acp_continuation_deferred
        || (incoming.is_turn_boundary()
            && incoming
                .run_id
                .as_deref()
                .is_some_and(|run_id| server_state.probe_claimed_ahead_of_its_write(run_id)));
    if defer_finalization {
        tracing::info!(
            run_id = incoming.run_id.as_deref(),
            "completion's PR-detection/nudge/park decision deferred for this boundary: a probe was \
             just delivered into the pane and the worker is entitled to a turn to act on it before \
             that decision re-evaluates; every other completion side effect still runs",
        );
    }
    on_heap(|| dispatch_completion_on_stop(server_state, incoming, defer_finalization)).await;
    let _ = on_heap(|| dispatch_probe_on_stop(server_state, incoming)).await;
}

/// True when the pre-completion probe pass in [`dispatch_worker_event_fanout`]
/// actually put a probe somewhere the worker can act on it this turn —
/// [`ProbeDeliveryState::is_delivered`], or written into the parked pane and
/// awaiting the turn it starts (`Injected`) — as opposed to merely writing
/// bytes into a pane that completion might release before anyone reads them.
/// `Dispatched(Orphaned)` and every other non-`Dispatched` outcome return
/// `false`: those did not hand the worker anything to act on, so completion
/// must still run this boundary.
fn pre_pass_delivered_a_probe(outcome: ProbeDispatchOutcome) -> bool {
    matches!(
        outcome,
        ProbeDispatchOutcome::Dispatched(state) if state.is_delivered() || state.is_in_progress()
    )
}

#[cfg(test)]
mod pre_pass_delivered_a_probe_tests {
    use super::*;

    #[test]
    fn a_consumed_or_buffered_dispatch_skips_completion() {
        assert!(pre_pass_delivered_a_probe(ProbeDispatchOutcome::Dispatched(
            ProbeDeliveryState::Consumed
        )));
        // Written into a parked pane: the turn it starts is the worker's.
        assert!(pre_pass_delivered_a_probe(ProbeDispatchOutcome::Dispatched(
            ProbeDeliveryState::Injected
        )));
        assert!(pre_pass_delivered_a_probe(ProbeDispatchOutcome::Dispatched(
            ProbeDeliveryState::Buffered
        )));
    }

    #[test]
    fn every_other_outcome_lets_completion_run() {
        let non_delivering = [
            ProbeDispatchOutcome::NotADeliveryBoundary,
            ProbeDispatchOutcome::NoRunId,
            ProbeDispatchOutcome::NothingQueued,
            ProbeDispatchOutcome::NoSlotMapping,
            ProbeDispatchOutcome::PostureRefused,
            ProbeDispatchOutcome::AlreadyInFlight,
            ProbeDispatchOutcome::RacedToEmpty,
            ProbeDispatchOutcome::RequeuedAfterFailure,
            // A pane write that happened but landed nowhere anyone will read
            // it — the exact case this predicate exists to distinguish from
            // a real delivery.
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Orphaned),
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Unconfirmed),
        ];
        for outcome in non_delivering {
            assert!(
                !pre_pass_delivered_a_probe(outcome),
                "{outcome:?} must not skip completion",
            );
        }
    }
}

pub(super) use super::native_boundary::record_turn_boundary_on_stop;

/// Stage an unobserved-tool signal: a Codex `command_execution` whose start
/// record was observed but never completed before its turn boundary, or an
/// Antigravity parent `PreToolUse` with no matching `PostToolUse` at idle Stop.
/// Progress sessions detect the gap structurally (they already correlate
/// start/complete pairs to emit `PreToolUse`/`PostToolUse`) and surface it as
/// a `WorkerEvent::Notification` carrying
/// [`boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER`], ordered ahead of
/// the `Stop` it precedes in the same normalised batch. Staging it here —
/// mirroring the `boss propose` failure capture in `proposal_channel_error` —
/// lets `WorkerCompletionHandler::on_stop` see it by the time that later
/// `Stop` event's own dispatch call reaches `dispatch_completion_on_stop`.
///
/// A no-op for every event that isn't a matching `Notification` — in
/// particular, native hooks without an internal marker.
pub(super) fn dispatch_codex_unobserved_command_on_notification(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    use boss_protocol::WorkerEvent;
    let WorkerEvent::Notification { message, .. } = &incoming.event else {
        return;
    };
    if let Some(resolved) = message.strip_prefix(boss_engine_driver::agy::COMMAND_RESOLVED_MARKER) {
        if let Some(run_id) = incoming.run_id.as_deref()
            && server_state
                .completion_handler
                .resolve_unobserved_active_command(run_id, resolved.trim())
        {
            tracing::info!(
                execution_id = run_id,
                command = resolved.trim(),
                "unobserved_command: active agy command completed; no-op block released",
            );
        }
        return;
    }
    let Some(command) = message.strip_prefix(boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER) else {
        return;
    };
    let Some(run_id) = incoming.run_id.as_deref() else {
        return;
    };
    use boss_engine_completion::codex_unobserved_command::RecordOutcome;
    let Some(outcome) = server_state
        .completion_handler
        .stage_unobserved_command(run_id, command.trim())
    else {
        return;
    };
    match outcome {
        RecordOutcome::Staged => {
            tracing::warn!(
                execution_id = run_id,
                command = command.trim(),
                "unobserved_command: staged a tool call without matching completion before the turn boundary",
            );
        }
        RecordOutcome::Duplicate => {}
        RecordOutcome::CapExceeded => {
            // Loud by design: the audit trail stopped growing, but the
            // no-changes-needed refusal gate (`consume_unresolved`) does not
            // depend on this cap and still fires — see
            // `codex_unobserved_command::MAX_COMMANDS_PER_EXECUTION`.
            boss_engine_completion::codex_unobserved_command::CODEX_UNOBSERVED_COMMAND_OVERFLOW
                .inc(&server_state.metrics);
            tracing::error!(
                execution_id = run_id,
                command = command.trim(),
                "codex_unobserved_command: audit trail exceeded MAX_COMMANDS_PER_EXECUTION distinct \
                 abandoned commands for this execution; this command was not added to the trail (the \
                 no-changes-needed refusal gate still fires)",
            );
        }
    }
}

/// Record a Codex guard-trace notification (see [`boss_engine_runtime::codex_guard_trace`]).
///
/// Unlike the unobserved-command handler this stages nothing: the question it
/// answers — "did this execution's PreToolUse guards run, and what did they
/// decide?" — is a forensic one, answered from the engine log and the run's
/// `guard-trace.jsonl`. The silent-guard case is logged at `error` because it
/// means the worker prompt's "pushes are blocked" assertion was not being
/// enforced for that turn.
///
/// A no-op for every event that isn't a matching `Notification` — in
/// particular every hook-shaped event Claude and every other driver emits.
pub(super) fn dispatch_codex_guard_trace_on_notification(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    use boss_protocol::WorkerEvent;
    let WorkerEvent::Notification { message, .. } = &incoming.event else {
        return;
    };
    let Some(signal) = boss_engine_runtime::codex_guard_trace::classify(message) else {
        return;
    };
    boss_engine_runtime::codex_guard_trace::record(&server_state.metrics, incoming.run_id.as_deref(), &signal);
}

/// Persist the semantic-progress checkpoint for one dispatched event.
///
/// `settled` is the registry's post-apply checkpoint, present only when the
/// live-state reducer accepted the event and the slot still belongs to this
/// run, captured under the dedicated persistence lock after the registry
/// mutex is released. The registry mutex is deliberately not held across the
/// DB write: DB-connection holders call `is_run_live`.
/// The reducer owns ingress ordering and the subagent rules, so a refused
/// stale event that did not repair aggregate state, or an ownership mismatch,
/// stamps the time alone. A late boundary that repairs the registry's
/// checkpoint is persisted as that checkpoint (callers remap `repaired` onto
/// [`ApplyEventOutcome::Applied`]). An accepted event writes what the reducer
/// settled on. Without a reducer outcome, main-session signals are used;
/// subagent tools only stamp liveness.
fn persist_semantic_progress(
    server_state: &Arc<ServerState>,
    run_id: &str,
    event: &boss_protocol::WorkerEvent,
    origin: HookOrigin,
    outcome: Option<&ApplyEventOutcome>,
    settled: Option<boss_engine_live_worker_state::semantic_progress::SemanticProgressCheckpoint>,
) -> Option<anyhow::Result<boss_engine_runtime::work::IngressReceipt<bool>>> {
    if matches!(event, boss_protocol::WorkerEvent::Notification { .. }) {
        return None;
    }
    let result = match (outcome, settled) {
        (Some(ApplyEventOutcome::ObservedDead), _) => return None,
        (Some(ApplyEventOutcome::Stale { .. }), _) | (Some(ApplyEventOutcome::Applied { .. }), None) => server_state
            .work_db
            .enqueue_record_semantic_progress_stamp_observed(run_id, origin.observed_at_ms),
        (Some(ApplyEventOutcome::Applied { .. }), Some(checkpoint)) => server_state
            .work_db
            .enqueue_record_semantic_checkpoint(run_id, &checkpoint),
        _ if origin.from_subagent
            && matches!(
                event,
                boss_protocol::WorkerEvent::PreToolUse { .. }
                    | boss_protocol::WorkerEvent::PostToolUse { .. }
                    | boss_protocol::WorkerEvent::PostToolBatch { .. }
            ) =>
        {
            server_state
                .work_db
                .enqueue_record_semantic_progress_stamp_observed(run_id, origin.observed_at_ms)
        }
        _ => server_state
            .work_db
            .enqueue_record_semantic_progress_observed(run_id, event, origin.observed_at_ms),
    };
    Some(result)
}

pub(super) fn finish_semantic_progress(
    run_id: &str,
    pending: Option<anyhow::Result<boss_engine_runtime::work::IngressReceipt<bool>>>,
) {
    let Some(result) = pending else { return };
    match result.and_then(|receipt| receipt.wait()) {
        Ok(true) => {}
        Ok(false) => tracing::debug!(
            run_id,
            "semantic-progress event observed before any run row existed; not recorded"
        ),
        Err(err) => {
            tracing::warn!(run_id, error = %format!("{err:#}"), "failed to persist semantic worker-progress checkpoint")
        }
    }
}

/// Persist accepted state without allowing a dispatch paused after apply to
/// write an obsolete snapshot. The checkpoint is captured under the dedicated
/// persistence lock, so writes are ordered by capture and an overtaken
/// dispatch writes the latest state. Reducer transitions are not serialized
/// with the write (the registry mutex is released before the DB is touched);
/// a slot re-leased to another run yields no checkpoint for this one.
pub(super) fn persist_applied_semantic_progress(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    outcome: &ApplyEventOutcome,
) {
    let origin = HookOrigin {
        ingress_seq: incoming.connection.ingress_seq,
        from_subagent: incoming.connection.from_subagent,
        observed_at_ms: incoming.connection.observed_at_ms,
    };
    let pending = server_state
        .live_worker_states
        .with_semantic_progress(slot_id, run_id, |settled| {
            persist_semantic_progress(server_state, run_id, &incoming.event, origin, Some(outcome), settled)
        });
    finish_semantic_progress(run_id, pending);
}

pub(super) async fn dispatch_live_worker_state(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    let _ = dispatch_live_worker_state_outcome(server_state, incoming).await;
}

/// Returns `true` when `live_worker_states` classified this event as a stale
/// out-of-order hook (`ApplyEventOutcome::Stale`).
///
/// Erases the concrete future type to `Pin<Box<dyn Future<Output = bool> + Send>>`
/// so `#[async_trait]` callers do not re-prove `Send` across every nested
/// coroutine inside live-state dispatch.
fn dispatch_live_worker_state_outcome<'a>(
    server_state: &'a Arc<ServerState>,
    incoming: &'a boss_engine_runtime::events_socket::IncomingHookEvent,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
    on_heap(|| dispatch_live_worker_state_outcome_inner(server_state, incoming))
}

async fn dispatch_live_worker_state_outcome_inner(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) -> bool {
    let event_kind = worker_event_kind(&incoming.event);
    server_state.dispatcher_stats.inc_hook_events_total();
    let origin = HookOrigin {
        ingress_seq: incoming.connection.ingress_seq,
        from_subagent: incoming.connection.from_subagent,
        observed_at_ms: incoming.connection.observed_at_ms,
    };
    tracing::info!(
        run_id = ?incoming.run_id,
        peer_pid = ?incoming.connection.peer_pid,
        kind = event_kind,
        has_transcript_path = incoming.transcript_path.is_some(),
        "live_status: hook payload arrived at dispatcher",
    );
    let Some(run_id) = incoming.run_id.as_deref() else {
        server_state.dispatcher_stats.inc_dropped_missing_run_id();
        tracing::warn!(
            kind = event_kind,
            peer_pid = ?incoming.connection.peer_pid,
            "live_status: dropping hook — neither _boss_run_id payload nor peer-pid ancestor walk produced a run_id",
        );
        return false;
    };
    server_state.dispatcher_stats.record_last_hook(run_id, event_kind);
    // **Driver-start verification.** A hook is the earliest
    // driver-ORIGINATED evidence Boss ever gets that the driver binary
    // actually executed — a login shell cannot emit one. Record it here,
    // at the top of the ingress, rather than down in the `apply_event`
    // fan-out: the slot lookup below can legitimately miss (a hook racing
    // `register_run_slot`, a released slot), and driver-start proof must
    // not be contingent on that. First signal wins; later hooks are a
    // cheap no-op.
    //
    // Until this existed, "the spawn is acked" meant only that the app
    // accepted a slot and a foreground pid appeared — both true of a pane
    // hosting nothing but an idle login shell. See
    // `LiveWorkerStateRegistry::unverified_driver_starts`.
    server_state
        .live_worker_states
        .record_hook_event_kind(run_id, event_kind);
    server_state
        .record_driver_signal(run_id, DriverSignalKind::HookEvent)
        .await;
    // A started driver is not yet a working one: only turn events prove
    // the prompt was accepted, which spawn confirmation waits for.
    server_state
        .live_worker_states
        .record_turn_evidence(run_id, &incoming.event);
    // Resolve any outstanding pane-injection delivery waiter for this
    // run. A `UserPromptSubmit` hook is the CLI's own confirmation
    // that it enqueued *something* as the next prompt; when a probe
    // or chore-update notice is mid-flight (see
    // `ServerState::inject_pane_text_verified`), this is what turns
    // "bytes reached the pty" into "the worker actually got it". A
    // no-op when nothing is waiting, which is the ordinary case for
    // the worker's own prompts.
    if let boss_protocol::WorkerEvent::UserPromptSubmit { prompt, .. } = &incoming.event {
        server_state.resolve_delivery_waiter(run_id, prompt, incoming.connection.ingress_seq);
    }
    // Persist the transcript path the moment we see it on a hook
    // payload. `start_execution_run` inserts the work_runs row with
    // `transcript_path = NULL` (the engine has no way to know the
    // path until the worker tells us via its first hook), so without
    // this write the live-status summarizer's `TranscriptPathResolver`
    // returns None forever and the per-slot loop early-outs every
    // tick on "no transcript path yet". The setter is idempotent
    // (first-writer-wins) so we don't clobber the path the tail
    // watcher has already opened across later sessions/resumes.
    //
    // The persist itself (`persist_transcript_and_capture_cost`) runs on
    // BOTH sides of the slot lookup below, so it survives the cases where
    // `slot_for_run` would otherwise drop the event: a first hook
    // racing ahead of `register_run_slot`, an engine restart that
    // wipes the in-memory `WorkerRegistry` while pre-existing workers
    // keep firing hooks, or a late hook arriving after the slot has
    // been released. The persist is keyed solely on `run_id` and does
    // not need the slot mapping — gating it under that lookup was the
    // gap that pinned `work_runs.transcript_path` at NULL across
    // engine restarts. On the slot-found path it runs *after* the
    // live-state transition: it is the slow half of ingress (a turn
    // boundary polls the transcript), and the activity the worker
    // reports must not queue behind it.
    //
    // **2026-05-12 follow-up:** PR #366's persist branch only fires
    // when the current hook's payload carries `transcript_path`. In
    // production that turned out to be insufficient — claude does
    // not include the field on every event kind, and the work_runs
    // row may not even exist yet at the moment a SessionStart fires
    // (the engine inserts it from a separate code path that races
    // the worker's startup hooks). The fix is to cache the path
    // engine-side keyed by run id, so a later PostToolUse / Stop /
    // whatever can persist the cached value even when its own
    // payload omits the field.
    let payload_path = incoming.transcript_path.as_deref();
    let (resolved_path, from_cache) = match payload_path {
        Some(path) => {
            server_state.dispatcher_stats.inc_with_transcript_path();
            // Codex/Grok stamp a path through a per-run `sessions` symlink
            // that reclaim deletes. Persist the durable target.
            let path = boss_engine_driver::transcript_store::persistable_transcript_path(Path::new(path))
                .to_string_lossy()
                .into_owned();
            let _ = server_state.transcript_path_cache.record_if_unset(run_id, &path);
            (Some(path), false)
        }
        None if incoming.skip_cached_transcript() => {
            server_state.dispatcher_stats.inc_without_transcript_path();
            (None, false)
        }
        None => {
            server_state.dispatcher_stats.inc_without_transcript_path();
            match server_state.transcript_path_cache.get(run_id) {
                Some(cached) => (Some(cached), true),
                None => (None, false),
            }
        }
    };
    let slot_id = match server_state.worker_registry.slot_for_run(run_id) {
        Some(slot_id) => slot_id,
        None => {
            // No slot mapping. A *remote* worker never gets a libghostty
            // pane (it holds no local slot), so the spawn flow never
            // called `register_run_slot` for it — yet its hooks tunnel
            // back here over the forwarded events socket. Lazily assign a
            // virtual slot so the live-status surface tracks the remote
            // worker's activity (Spawning/Working/Idle/…) just like a
            // local one. This is also how a worker reattached after an
            // engine restart re-acquires its live-status slot: the first
            // hook over the re-established forward lands here. Local runs
            // with no slot are genuinely gone or racing ahead of
            // registration (the historical drop case) and fall through.
            match register_remote_worker_slot(server_state, run_id).await {
                Some(slot_id) => slot_id,
                None => {
                    persist_transcript_and_capture_cost(
                        server_state,
                        incoming,
                        run_id,
                        resolved_path.as_deref(),
                        from_cache,
                    )
                    .await;
                    let pending = persist_semantic_progress(server_state, run_id, &incoming.event, origin, None, None);
                    finish_semantic_progress(run_id, pending);
                    // No slot, and not a live remote worker. Before we
                    // drop the event, check whether it belongs to an
                    // execution the engine already believes is terminal —
                    // the contradiction where a run we think is dead is
                    // demonstrably alive (its worker is still emitting
                    // hooks). If so, make it LOUD and countable instead
                    // of swallowing it silently.
                    //
                    // SessionEnd is the exception: it is the worker
                    // announcing its exit, including the echo of a reap
                    // the engine just started. The idle-park path marks
                    // teardown before it terminalizes, so a SessionEnd
                    // that arrives while that mark is live is our own
                    // teardown, not external proof of life.
                    if event_kind == boss_engine_runtime::worker_readoption::SESSION_END_TRIGGER
                        && matches!(
                            server_state.teardown_registry.state(run_id, std::time::Instant::now()),
                            boss_engine_completion::teardown_registry::TeardownState::InFlight { .. }
                        )
                    {
                        tracing::debug!(
                            run_id,
                            "session_end during engine-owned teardown is a process boundary, not liveness evidence",
                        );
                        return false;
                    }
                    if !converge_terminal_execution_contradiction(server_state, run_id, event_kind).await {
                        tracing::warn!(
                            run_id,
                            kind = event_kind,
                            "live_status: dropping hook fan-out — run_id is not registered against a slot (event ahead of register_run_slot or after take_slot_for_run, or a non-remote run); transcript_path already persisted",
                        );
                    }
                    return false;
                }
            }
        }
    };
    // Remote workers get a virtual slot but no per-slot live-status
    // summarizer task (the AI-summary loop tails a *local* transcript
    // file, which a remote run does not have — wiring it to the
    // over-SSH pull is a documented follow-up). The activity surface
    // (`apply_event` + broadcast below) is what drives the live dot and
    // works for remote runs; only the summarizer-trigger `notify` calls
    // are gated off so they don't emit a misleading "notify dropped — no
    // per-slot task" warn on every remote hook.
    let is_remote_slot = slot_id >= boss_engine_runtime::worker_registry::REMOTE_SLOT_BASE;
    // A remote slot has a summarizer only when one was started for it: a spoke
    // run's transcript is held on the hub, so it can be summarized like a local
    // one. An SSH run's cannot, and its triggers stay off.
    let summarizes = !is_remote_slot || server_state.live_status_manager.active_slot_ids().contains(&slot_id);
    // Driver-start verification, second attempt — deliberately AFTER slot
    // resolution as well as before it.
    //
    // The stamp at the top of this function is keyed by run id and only
    // lands if the registry already knows the run. For a REMOTE worker it
    // does not: `register_remote_worker_slot` above creates the live-state
    // entry lazily, driven by this very hook. So the first remote hook
    // would stamp nothing, and a remote run that then went quiet would be
    // judged as never having started a driver. Repeating the call here —
    // idempotent and first-write-wins — makes the record land for local and
    // remote runs alike, whichever side of registration the hook fell on.
    server_state
        .live_worker_states
        .record_hook_event_kind(run_id, event_kind);
    server_state
        .record_driver_signal(run_id, DriverSignalKind::HookEvent)
        .await;
    server_state
        .live_worker_states
        .record_turn_evidence(run_id, &incoming.event);
    // Refresh native tasks before classifying a parked turn or deciding its
    // completion nudge. A launch can have occurred since the periodic scan.
    if matches!(
        incoming.event,
        boss_protocol::WorkerEvent::Stop { .. } | boss_protocol::WorkerEvent::Notification { .. }
    ) && server_state
        .feature_flags
        .is_enabled(boss_engine_completion::parked_activity::FLAG)
    {
        let server = Arc::clone(server_state);
        let execution_id = run_id.to_owned();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            server.has_live_background_task(&execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
        })
        .await
        {
            tracing::warn!(%error, "native background task refresh failed");
        }
    }
    let prior_state = server_state.live_worker_states.get(slot_id);
    let prior_wait_idle = server_state.live_worker_states.wait_resume_token(run_id);
    let prior_activity = prior_state.as_ref().map(|s| s.activity);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let has_background_task = server_state.background_tasks.agy_live_runs().contains(run_id);
    let was_hung = prior_state
        .as_ref()
        .and_then(|state| server_state.worker_hung_since(state, has_background_task, now));
    // Applied in the worker's emission order (`ingress_seq`), so a `Stop`
    // whose ingress task was slower than the next turn's `PreToolUse`
    // cannot land second and rewind the slot to Idle mid-tool-call.
    let applied = server_state.live_worker_states.apply_tool_hook_event(
        slot_id,
        HookOrigin {
            ingress_seq: incoming.connection.ingress_seq,
            from_subagent: incoming.connection.from_subagent,
            observed_at_ms: incoming.connection.observed_at_ms,
        },
        &incoming.event,
        incoming.tool_call_id.as_deref(),
        incoming.agent_id.as_deref(),
    );
    // A late boundary can repair the aggregate condition without advancing
    // event order. Persist that aggregate under the same capture/write lock
    // as an accepted boundary, rather than only refreshing its timestamp.
    let persistence_outcome = if applied.repaired {
        ApplyEventOutcome::Applied { changed: true }
    } else {
        applied.outcome
    };
    persist_applied_semantic_progress(server_state, run_id, slot_id, incoming, &persistence_outcome);
    if applied.outcome == ApplyEventOutcome::ObservedDead {
        return false;
    }
    let stale_event = matches!(applied.outcome, ApplyEventOutcome::Stale { .. });
    if !stale_event
        && !incoming.connection.from_subagent
        && prior_wait_idle.is_some()
        && server_state
            .live_worker_states
            .get(slot_id)
            .is_some_and(|state| state.activity == boss_protocol::WorkerActivity::Working)
    {
        match server_state.work_db.record_expired_wait_resumed(run_id, now) {
            Ok(true) => tracing::info!(
                run_id,
                observed_at = now,
                "declared wait resume: main-session resumption observed"
            ),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(run_id, %error, "declared wait resume: could not persist observed main-session resumption")
            }
        }
    }
    // Codex announces task_started before its user message reaches the rollout.
    // Later main-session events (including Stop) must retry transcript evidence.
    if !stale_event && !incoming.connection.from_subagent {
        let prompt = match &incoming.event {
            boss_protocol::WorkerEvent::UserPromptSubmit { prompt, .. } => Some(prompt.as_str()),
            _ => None,
        };
        Box::pin(server_state.confirm_parked_write_turn_started(run_id, prompt, incoming.connection.ingress_seq)).await;
    }
    let changed = applied.repaired || matches!(applied.outcome, ApplyEventOutcome::Applied { changed: true });
    let new_state = server_state.live_worker_states.get(slot_id);
    let new_activity = new_state.as_ref().map(|s| s.activity);
    let is_hung = new_state
        .as_ref()
        .and_then(|state| server_state.worker_hung_since(state, has_background_task, now));
    // A main-session resume changes the published wait overlay (the snapshot
    // hides the wait caption during an active turn) even when activity is
    // unchanged, e.g. a late Stop that proves a resume or a subagent that
    // already made the slot read Working, so broadcast on `resumed_after` too.
    // The reducer intentionally deduplicates timestamp-only progress. Its
    // raw state has no hung overlay, though: a poll or model response can
    // clear the published warning while activity and current_tool stay the
    // same. Compare the same classifier the snapshot and sweeps use so that
    // fresh progress reaches the board without waiting for a timer transition.
    if changed || applied.resumed_after.is_some() || was_hung != is_hung {
        server_state.broadcast_live_worker_states().await;
    }
    // Fan out the matching trigger to the per-slot live-status loop.
    // The manager drops the trigger if no slot task is running, so a
    // hook arriving before `register_spawn` or after `release_slot`
    // is a benign no-op. A stale event (refused above) describes a turn
    // state the worker has already left, so it is not a boundary or a
    // tool result the loop should react to either.
    let is_pr_review = new_state.as_ref().and_then(|s| s.kind.as_deref()) == Some(ExecutionKind::PrReview.as_str());
    // Project the pane's awaiting-input state onto the durable row, so
    // `work_executions.status` and `bossctl agents`' `activity` cannot
    // disagree about whether this worker is blocked on a human. Runs
    // immediately after the live-state transition — ahead of the transcript
    // I/O below, which a later hook could otherwise overtake — and is a
    // cheap no-op for every event that doesn't cross the boundary. See
    // `boss_engine_runtime::awaiting_input_status`.
    boss_engine_runtime::awaiting_input_status::mirror_awaiting_input(
        &server_state.work_db,
        &server_state.publisher,
        &server_state.live_worker_states,
        slot_id,
        run_id,
        is_pr_review,
        boss_engine_runtime::awaiting_input_status::ActivityTransition {
            prior: prior_activity,
            new: new_activity,
        },
    )
    .await;
    persist_transcript_and_capture_cost(server_state, incoming, run_id, resolved_path.as_deref(), from_cache).await;
    // The end-of-turn trigger comes from the run's driver
    // (`Capability::TurnBoundary`), resolved once at ingress — not from this
    // dispatcher recognising a Claude-shaped `Stop`. Checked ahead of the
    // match because the two are disjoint: no event is both a turn boundary
    // and a tool result.
    if incoming.is_turn_boundary() && summarizes && !stale_event {
        server_state.live_status_manager.notify(slot_id, Trigger::Stop);
    }
    if let boss_protocol::WorkerEvent::PostToolUse {
        tool_name,
        tool_input,
        tool_response,
        ..
    } = &incoming.event
    {
        if summarizes && !stale_event {
            server_state.live_status_manager.notify(slot_id, Trigger::PostToolUse);
        }
        if !stale_event
            && let Some(outcome) =
                command_outcome_feed_for_execution(server_state, run_id, tool_name, tool_input, tool_response)
            && let Err(err) = server_state
                .work_db
                .observe_command_outcome(run_id, &outcome.command, outcome.exit_code)
        {
            tracing::warn!(
                execution_id = %run_id,
                error = %err,
                "failed to persist observed command outcome from PostToolUse"
            );
        }
        // Primary-path PR URL capture. Every worker that opens a
        // PR does it via a shell `gh pr create|view|list|edit` /
        // `cube pr create|update|ensure`; the PR URL is
        // printed on the command's output. The *driver* supplies
        // the free-text slice (and command string) via
        // `AgentDriver::pr_url_capture_feed` — Claude from the
        // PostToolUse `tool_response.{stdout,stderr}` object,
        // Codex from the correlated rollout
        // `response_item.payload.output` value. The engine then runs the *shared*
        // regex + command gates and stages against the
        // execution_id so the on-Stop handler picks it up without
        // shelling out to `jj log` or polling GitHub for the
        // branch's PR.
        //
        // Layer-1 gate: only bind URLs from deliberate `gh pr`
        // / `cube pr` invocations. Arbitrary shell output (file
        // reads, test runs, chore descriptions) can contain PR
        // URLs from unrelated executions; filtering by command
        // prevents those from staging the wrong PR.
        if let Some(feed) =
            pr_url_capture_feed_for_execution(server_state, run_id, tool_name, tool_input, tool_response)
        {
            pr_status::forget_superseded_publication(&server_state.work_db, run_id, &feed.command, &feed.output_text);
            // Direct pushes need not print a URL or a verified SHA. Invalidate
            // conservatively so uncertain push forms do not leave an old CI
            // observation live; forgetting the published head uses the strict
            // classifier above.
            if pr_status::may_be_push_command(&feed.command)
                && pr_status::parse_published_announcement(&feed.output_text).is_none()
                && let Ok(execution) = server_state.work_db.get_execution(run_id)
                && let Ok(task) = super::context::own_task(&server_state.work_db, &execution.work_item_id)
            {
                pr_status::invalidate_unverified_push(
                    &server_state.ci_observations,
                    &server_state.work_db,
                    &task,
                    &execution,
                );
            }
            // Check for any PR URL first so we can log a rejection
            // when the command isn't a gh/cube pr invocation.
            //
            // EVERY distinct URL the command printed is a candidate, in
            // output order. Nothing here picks one: a `cube pr create`
            // whose output echoes the PR body (a follow-up body cites its
            // origin PR) prints the origin URL before the URL of the PR it
            // just opened, and binding the first one is exactly how
            // follow-ups got bound to their origin PR. The branch check
            // (`verified_staged_pr_url`) selects the candidate whose PR
            // head is this execution's branch and evicts the rest.
            let observed_urls =
                boss_engine_completion::pr_url_capture::extract_all_pr_urls_from_text(&feed.output_text);
            if !observed_urls.is_empty() {
                if !boss_engine_completion::pr_url_capture::is_pr_url_binding_command_str(&feed.command) {
                    tracing::info!(
                        execution_id = run_id,
                        rejected_urls = ?observed_urls,
                        reason = "not_a_pr_url_binding_command",
                        "pr_url_capture_rejected: URL in Bash stdout rejected — command is not a gh pr invocation",
                    );
                } else {
                    // Gate every URL against the product's repo before
                    // staging. Workers running tests can emit fixture
                    // URLs (e.g. `https://github.com/foo/bar/pull/42`)
                    // in tool output; without this gate those bind
                    // to the work_item as if they were real PRs.
                    let execution_id = run_id;
                    let repo_url_result = server_state
                        .work_db
                        .get_execution(execution_id)
                        .map(|e| e.repo_remote_url);
                    let candidates: Vec<String> = match repo_url_result {
                        Ok(ref repo_url) => observed_urls
                            .iter()
                            .filter(|pr_url| {
                                match boss_engine_completion::pr_url_capture::validate_pr_url(pr_url, repo_url) {
                                    Ok(()) => true,
                                    Err(reason) => {
                                        tracing::info!(
                                            execution_id,
                                            rejected_url = %pr_url,
                                            %reason,
                                            "pr_url_capture: dropping URL — failed product-repo gate",
                                        );
                                        false
                                    }
                                }
                            })
                            .cloned()
                            .collect(),
                        Err(err) => {
                            tracing::warn!(
                                execution_id,
                                rejected_urls = ?observed_urls,
                                ?err,
                                "pr_url_capture: could not load execution to validate URL; dropping for safety",
                            );
                            Vec::new()
                        }
                    };
                    if !candidates.is_empty() {
                        let published = pr_status::announce_from_publication_output(
                            &server_state.ci_observations,
                            &feed.command,
                            &feed.output_text,
                            &candidates,
                        );
                        pr_status::record_draft_creation(
                            &server_state.work_db,
                            run_id,
                            &feed.command,
                            &feed.output_text,
                            &candidates,
                            server_state.settings.is_enabled("default_pr_draft_mode"),
                        );
                        if let Some(sha) = published
                            .as_deref()
                            .filter(|_| !pr_status::publication_pushed_nothing(&feed.output_text))
                        {
                            pr_status::first_ci_watch::record_publication(
                                server_state,
                                execution_id,
                                sha,
                                pr_status::published_pr_url(&feed.output_text, &candidates).as_deref(),
                            );
                        }
                        let finalization_armed =
                            boss_engine_completion::pr_url_capture::is_pr_url_finalization_command_str(&feed.command);
                        let outcome = server_state.background.staged_pr_urls.record_command_observations(
                            run_id,
                            &candidates,
                            finalization_armed,
                        );
                        // Count a recovery-only discovery attempt only when this
                        // observation newly binds a URL. Re-observations,
                        // unarmed repeats, and flag-off runs are not recovery
                        // attempts, so they must not increment
                        // `completion_recovery.hook.pr_discovered.attempted`.
                        if server_state
                            .feature_flags
                            .worker_terminal_policy()
                            .inference_recovery_only
                            && matches!(
                                outcome,
                                boss_engine_completion::pr_url_capture::RecordCommandObservationOutcome::Bound
                            )
                            && let Some(pr_url) = candidates.first()
                        {
                            boss_engine_completion::recovery::record_discovery(
                                &server_state.metrics,
                                boss_engine_completion::recovery::RecoverySource::Hook,
                                run_id,
                                pr_url,
                            );
                        }
                        match outcome {
                            boss_engine_completion::pr_url_capture::RecordCommandObservationOutcome::Bound
                            | boss_engine_completion::pr_url_capture::RecordCommandObservationOutcome::Armed
                            | boss_engine_completion::pr_url_capture::RecordCommandObservationOutcome::CandidateAdded =>
                            {
                                tracing::info!(
                                    execution_id = run_id,
                                    pr_urls = ?candidates,
                                    finalization_armed,
                                    ?outcome,
                                    "pr_url_capture: staged PR URL candidate(s) from worker progress stream; \
                                     binding is decided by the PR head branch, not by text position",
                                );
                                // Resolve the binding now, off the hook path:
                                // verify which candidate's PR head is this
                                // execution's branch, evict the rest, and —
                                // for a publishing command — capture
                                // review-guide source material for the
                                // verified PR immediately, before Stop or the
                                // next merge-poller pass. Doing this here
                                // means the `run_done` declaration path
                                // usually finds an already-verified entry and
                                // needs no GitHub call of its own.
                                let handler = Arc::clone(&server_state.completion_handler);
                                let execution_id = run_id.to_owned();
                                let server = Arc::clone(server_state);
                                boss_task_scope::spawn(async move {
                                    handler
                                        .verify_staged_pr_url_after_capture(&execution_id, finalization_armed)
                                        .await;
                                    server.broadcast_live_worker_states().await;
                                });
                            }
                            boss_engine_completion::pr_url_capture::RecordCommandObservationOutcome::Unchanged => {
                                tracing::debug!(
                                    execution_id = run_id,
                                    pr_urls = ?candidates,
                                    finalization_armed,
                                    "pr_url_capture: re-observation left staged PR URL candidates unchanged",
                                );
                            }
                        }
                    }
                } // else (is_pr_url_binding_command)
            }

            let push_succeeded = !tool_response
                .get("is_error")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let url_observed_binding = !observed_urls.is_empty()
                && boss_engine_completion::pr_url_capture::is_pr_url_binding_command_str(&feed.command);
            let record_url_less = !url_observed_binding
                && server_state
                    .feature_flags
                    .is_enabled(&boss_engine_completion::flags::RETAIN_REPAIR_PUSH_EVIDENCE)
                && url_less_push_output_confirms_update(&feed.output_text);
            if push_succeeded
                && (url_observed_binding || record_url_less)
                && boss_engine_completion::pr_url_capture::is_revision_push_command_str(&feed.command)
            {
                let execution_id = run_id;
                let pushed_head = pushed_ref_sha_from_push_output(&feed.output_text);
                match server_state.work_db.get_execution(execution_id) {
                    Ok(execution) if execution.kind == boss_work_db::ExecutionKind::RevisionImplementation => {
                        if let Some(head) = pushed_head.as_deref() {
                            server_state
                                .background
                                .staged_revision_pushes
                                .record_head(execution_id, head);
                            tracing::info!(
                                execution_id,
                                pushed_head = %head,
                                "revision_push_capture: staged pushed head evidence for revision",
                            );
                        } else {
                            server_state.background.staged_revision_pushes.record(execution_id);
                            tracing::info!(execution_id, "revision_push_capture: staged push evidence for revision",);
                        }
                    }
                    _ => {}
                }
            }
        }

        // proposal_channel_error detection: a `boss propose <kind>`
        // Bash invocation that failed. Staged in-memory against the
        // execution id; `on_stop` files an attention and increments
        // `worker_proposals.channel_error`. See
        // `boss_engine_completion::proposal_channel_error`.
        // Still Claude-shaped (`tool_input.command` object): proposal
        // channel capture is out of scope for this seam.
        if tool_name == "Bash"
            && boss_engine_completion::proposal_channel_error::is_boss_propose_submit_command(tool_input)
            && let Some(error_text) =
                boss_engine_completion::proposal_channel_error::extract_channel_error(tool_response)
        {
            let command = tool_input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("boss propose")
                .to_owned();
            if server_state
                .background
                .staged_proposal_channel_errors
                .record_if_unset(run_id, &command, &error_text)
            {
                tracing::warn!(
                    execution_id = run_id,
                    command = %command,
                    error_text = %error_text,
                    "proposal_channel_error: staged a failed `boss propose` submission",
                );
            }
        }
    }
    if summarizes {
        if let (Some(prior), Some(new)) = (prior_activity, new_activity) {
            if prior != new {
                server_state
                    .live_status_manager
                    .notify(slot_id, Trigger::ActivityChanged(new));
            }
        } else if let Some(new) = new_activity {
            // First event lands on a freshly spawned slot — the trigger
            // gives the loop the activity it should base its initial
            // policy on (in particular, Working → starts the timer
            // floor).
            server_state
                .live_status_manager
                .notify(slot_id, Trigger::ActivityChanged(new));
        }
    }
    stale_event
}

/// Assign a virtual live-status slot to a slotless run when it is a
/// live **remote** worker, returning the slot to fan the hook out to.
///
/// `run_id` is the worker's `BOSS_RUN_ID`, which is the execution id.
/// A remote worker holds no libghostty pane, so the local spawn flow
/// never registered a slot for it — but the live-status surface is
/// slot-keyed, so we allocate a synthetic slot from the reserved remote
/// range (see [`boss_engine_runtime::worker_registry::REMOTE_SLOT_BASE`]) and seed the
/// initial `LiveWorkerState` the first time we see the run. Returns
/// `None` (so the caller drops the event) when the run is not a live
/// remote worker: a local run, a run with no recorded host, a run on a
/// settled execution (late/duplicate hook for a finished worker), or
/// when the remote slot range is exhausted.
async fn register_remote_worker_slot(server_state: &Arc<ServerState>, run_id: &str) -> Option<u8> {
    let host = server_state
        .work_db
        .latest_run_host_for_execution(run_id)
        .ok()
        .flatten()?;
    if host == "local" {
        return None;
    }
    // Don't resurrect a finished run from a late or duplicate hook.
    let execution = server_state.work_db.get_execution(run_id).ok()?;
    if execution.status.is_terminal() {
        return None;
    }
    let (slot_id, freshly_allocated) = server_state.worker_registry.get_or_allocate_remote_slot(run_id)?;
    if freshly_allocated {
        // Resolve the work item once for both the binding (name) and
        // the model label. `model_override` is the user's explicit
        // choice when set; otherwise fall back to a generic label (the
        // effort-resolved model lives in the spawn-time config, which is
        // not persisted, so it is not recoverable here).
        let work_item = server_state.work_db.get_work_item(&execution.work_item_id).ok();
        let binding = work_item.as_ref().map(|item| boss_protocol::WorkItemBinding {
            work_item_id: execution.work_item_id.clone(),
            work_item_name: boss_execution_runner::work_item_name(item).to_owned(),
            execution_id: run_id.to_owned(),
        });
        let model = remote_registration_model(work_item.as_ref());
        // Attributed pool + execution kind, same stamps the local spawn
        // path writes via `StartWorkerInput` — remote workers never go
        // through `start_worker`, so this registration is the only
        // chance to surface them on `LiveWorkerState`.
        let has_source_automation = matches!(
            server_state
                .work_db
                .source_automation_id_for_work_item(&execution.work_item_id),
            Ok(Some(_))
        );
        let pool = boss_engine_live_worker_state::attributed_pool_label(execution.kind.clone(), has_source_automation);
        // shell_pid is a local-process concept; a remote worker has no
        // local pid, so 0 (the live state stores it but the value is
        // only meaningful for the local ancestor-walk correlation that
        // remote runs bypass via the `_boss_run_id` token).
        // Remote workers are Claude-only today. The launch model stays
        // empty unless the work item recorded an override; a hook later
        // fills `observed_model`. The driver slug still falls back to
        // `"claude"` so the header can name the driver.
        server_state.live_worker_states.register_spawn_with_capabilities(
            slot_id,
            run_id,
            model,
            0,
            binding,
            ClaudeDriver.capabilities().provides(Capability::AwaitingInputSignal),
            boss_engine_live_worker_state::LiveSpawnRouting::new(pool, execution.kind.as_str())
                .with_driver(Some(
                    execution
                        .driver
                        .clone()
                        .filter(|slug| !slug.trim().is_empty())
                        .unwrap_or_else(|| "claude".to_owned()),
                ))
                .with_metadata(boss_engine_runtime::live_worker_metadata::resolve_with_automation(
                    &server_state.work_db,
                    &execution,
                    &host,
                    has_source_automation,
                )),
        );
        tracing::info!(
            run_id,
            slot_id,
            host = %host,
            "live_status: assigned virtual slot to remote worker (no local pane); activity tracks the forwarded hook stream",
        );
        // A spoke run's transcript is materialized on the hub, so it gets the
        // live summary a local worker has. Other remote runs have no file the
        // summarizer could read.
        if matches!(server_state.work_db.spoke_assignment_for_execution(run_id), Ok(Some(_)))
            && let Some(driver) = driver_for_spawned_execution(&server_state.work_db, run_id)
        {
            super::spoke_projection::start_summary_slot(server_state, slot_id, run_id, driver);
        }
        server_state.broadcast_live_worker_states().await;
    }
    Some(slot_id)
}

/// Resolve a hook event that arrived for a run the engine has already
/// terminalized.
///
/// A terminal execution that is *still emitting worker hook events* is a
/// contradiction: the engine believed the run dead — because an ack-timeout
/// was mis-handled as a spawn failure, or a sweep reaped it — yet its worker
/// is demonstrably alive. A mid-turn hook (`Stop` / `PreToolUse` /
/// `Notification`) is the strongest liveness evidence the engine ever gets:
/// it is produced by the worker's own process, in-band, and cannot be forged
/// by stale bookkeeping the way a pool claim or a registry entry can.
/// `session_end` is the opposite: the worker announcing its exit, including
/// the echo of a reap the engine just provoked. It is never liveness.
///
/// Convergence happens here rather than being left to the sweeps. Every
/// sweep's only verb is reap, and each correctly refuses to reap a live
/// worker, so the case where the engine — not the worker — is wrong has no
/// other resolution: left to them the contradiction is re-detected on every
/// hook, filed as a diagnostic, and stands indefinitely while the row goes on
/// being re-dispatched. See [`boss_engine_runtime::worker_readoption`] for the full
/// argument; this is the call site that acts on it.
///
/// Returns `true` when the event belonged to a terminal execution (so the
/// caller skips the ordinary "dropping hook" warning — this path is the more
/// specific signal). Returns `false` for a healthy not-yet-terminal run whose
/// hook merely raced ahead of `register_run_slot`, or for a run id with no
/// matching execution row (a non-worker token); those fall through to the
/// ordinary drop path.
pub(super) async fn converge_terminal_execution_contradiction(
    server_state: &Arc<ServerState>,
    run_id: &str,
    event_kind: &str,
) -> bool {
    let execution = match server_state.work_db.get_execution(run_id) {
        Ok(execution) => execution,
        Err(_) => return false,
    };
    if !execution.status.is_terminal() {
        return false;
    }
    server_state.dispatcher_stats.inc_hook_events_for_terminal_execution();
    tracing::warn!(
        run_id,
        kind = event_kind,
        status = %execution.status,
        work_item_id = %execution.work_item_id,
        "[engine-reconcile] live hook event arrived for a TERMINAL execution — the engine believes \
         this run is dead but its worker is still emitting hooks. This is the ack-timeout / \
         stale-reap contradiction (a run that should have stayed tracked was terminalized). \
         Converging: the run will be re-adopted or reaped.",
    );

    let outcome = server_state.converge_terminal_execution(&execution, event_kind).await;
    tracing::info!(
        run_id,
        work_item_id = %execution.work_item_id,
        verdict = outcome,
        "[engine-reconcile] terminal-execution contradiction resolved",
    );
    true
}

/// The work item's explicit model override, if it carries one (only
/// tasks/chores do). Used to label a remote worker's live state.
fn remote_worker_model_override(item: &boss_protocol::WorkItem) -> Option<String> {
    use boss_protocol::WorkItem;
    match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.model_override.clone(),
        WorkItem::Product(_) | WorkItem::Project(_) => None,
    }
}

/// Launch model stamped on a remote worker. Empty when none is recorded so
/// the header shows only the driver until a hook confirms an observed model.
fn remote_registration_model(item: Option<&boss_protocol::WorkItem>) -> String {
    item.and_then(remote_worker_model_override).unwrap_or_default()
}

#[cfg(test)]
mod remote_registration_model_tests {
    use super::remote_registration_model;

    #[test]
    fn remote_worker_with_no_model_leaves_launch_model_empty() {
        assert_eq!(remote_registration_model(None), "");
    }
}

/// DB-free gate for [`dispatch_editorial_on_pretooluse`]: decides whether a
/// `PreToolUse` event should proceed to editorial evaluation, and if so
/// returns the `(command, execution_id)` pair to evaluate. Split out so the
/// `editorial_controls` flag gate can be pinned by a unit test without
/// standing up a full `ServerState`/DB.
fn editorial_pretooluse_candidate<'a>(
    flag_enabled: bool,
    event: &'a boss_protocol::WorkerEvent,
    run_id: Option<&'a str>,
) -> Option<(&'a str, &'a str)> {
    use boss_protocol::WorkerEvent;

    if !flag_enabled {
        return None;
    }

    let WorkerEvent::PreToolUse {
        tool_name, tool_input, ..
    } = event
    else {
        return None;
    };
    if tool_name != "Bash" {
        return None;
    }
    let command = tool_input.get("command").and_then(|v| v.as_str())?;

    // Fast path: only evaluate commands that match the editorial hook's scope.
    if !boss_engine_gh_invocation::is_editorial_candidate(command) {
        return None;
    }

    let execution_id = run_id?;
    Some((command, execution_id))
}

/// On every `PreToolUse` event whose tool is `Bash` and whose command
/// matches `gh pr|issue {create,edit,comment,review}` (or `cube pr ensure`),
/// evaluate the command against the product's editorial rules and write the
/// decision to `editorial_actions`. Emits a `work_editorial_action` topic
/// event so subscribers (bossctl, kanban) can observe decisions live.
///
/// Gated on the `editorial_controls` feature flag: this is the single
/// choke-point call site [`boss_engine_runtime::editorial_hook::evaluate_gh_pretooluse`]'s
/// docs describe, so when the flag is off this function returns immediately
/// and no `editorial_actions` row is written for the event.
///
/// Fails open on every error: a DB failure, a missing execution row, or an
/// unresolvable product are all logged and dropped. The editorial controls are
/// advisory-in-a-partition — never a hard block on the event loop.
pub(super) async fn dispatch_editorial_on_pretooluse(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    use boss_editorial::CompiledRules;
    use std::path::Path;

    let Some((command, execution_id)) = editorial_pretooluse_candidate(
        server_state.feature_flags.is_enabled("editorial_controls"),
        &incoming.event,
        incoming.run_id.as_deref(),
    ) else {
        return;
    };

    // Load the product_id and editorial_rules in one synchronous query.
    let (product_id, editorial_rules, workspace_path_opt) =
        match server_state.work_db.get_editorial_context(execution_id) {
            Ok(ctx) => ctx,
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "editorial_pretooluse: could not load editorial context; skipping",
                );
                return;
            }
        };

    if product_id.is_empty() {
        tracing::debug!(execution_id, "editorial_pretooluse: execution has no product; skipping",);
        return;
    }

    // Compile the user-supplied rules (baked-ins always apply inside evaluate_gh_pretooluse).
    let compiled = match CompiledRules::compile(editorial_rules) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                execution_id,
                ?err,
                "editorial_pretooluse: could not compile editorial rules; skipping",
            );
            return;
        }
    };

    // Use the workspace path as cwd for --body-file resolution; fall back to
    // an empty path (evaluate_gh_pretooluse fails-open when the file is unreadable).
    let cwd_path: std::path::PathBuf = workspace_path_opt
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(".").to_path_buf());

    let outcome = boss_engine_runtime::editorial_hook::evaluate_gh_pretooluse(
        command,
        &cwd_path,
        &compiled,
        None, // PR template support is a follow-up (chore #9)
        execution_id,
        &server_state.editorial_deny_tracker,
    );

    let action_str = outcome.action.as_str();
    let reason_str: Option<String> = if outcome.findings.is_empty() {
        None
    } else {
        Some(
            outcome
                .findings
                .iter()
                .map(|f| f.description.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        )
    };

    // Best-effort PR URL from the staged cache.
    let pr_url = server_state.background.staged_pr_urls.get(execution_id);

    // Write to DB.
    let insert_result = server_state.work_db.insert_editorial_action(
        &product_id,
        execution_id,
        pr_url.as_deref(),
        command,
        action_str,
        reason_str.as_deref(),
    );
    let row_id = match insert_result {
        Ok(id) => id,
        Err(err) => {
            tracing::warn!(
                execution_id,
                %product_id,
                ?err,
                "editorial_pretooluse: DB insert failed",
            );
            return;
        }
    };

    tracing::info!(
        execution_id,
        %product_id,
        action = action_str,
        row_id,
        "editorial_pretooluse: recorded action",
    );

    // Build the EditorialAction for the topic event.
    use boss_work_db::now_string;
    let editorial_action = boss_protocol::EditorialAction::builder()
        .id(row_id.to_string())
        .product_id(&product_id)
        .execution_id(execution_id)
        .maybe_pr_url(pr_url)
        .tool_command(command)
        .action(action_str)
        .reason(reason_str.unwrap_or_default())
        .created_at(now_string())
        .build();

    // Emit topic event so subscribers can observe decisions live.
    let revision = server_state
        .work_revision
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    let topic = editorial_actions_topic(&product_id);
    let event = FrontendEvent::TopicEvent {
        topic: topic.clone(),
        revision,
        origin_session_id: String::new(),
        origin_request_id: None,
        event: TopicEventPayload::WorkEditorialAction {
            action: editorial_action,
        },
    };
    server_state
        .topic_broker
        .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
        .await;
}

/// Whether stdout/stderr from a URL-less direct push (`jj git push` /
/// `git push`) positively shows a published ref update.
///
/// A zero exit status alone is not proof: piped commands (`jj git push 2>&1 | tail`),
/// `|| true`, `Nothing changed.`, `Everything up-to-date`, and missing output
/// all carry no `is_error` flag while publishing nothing.
pub(super) fn url_less_push_output_confirms_update(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty() || pr_status::publication_pushed_nothing(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const REJECT_OR_NOOP_MARKERS: &[&str] = &[
        "nothing changed",
        "everything up-to-date",
        "everything up to date",
        "nothing pushed",
        "no changes to push",
        "[rejected]",
        "remote rejected",
        "was rejected",
        "push rejected",
        "rejected (",
        "rejected:",
        "failed to push",
        "non-fast-forward",
        "fetch first",
        "stale info",
        "pre-receive hook declined",
        "permission denied",
        "cannot lock ref",
        "warning: ref",
        "remote: error",
        "error:",
        "fatal:",
    ];
    if REJECT_OR_NOOP_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return false;
    }
    trimmed.lines().any(|raw_line| {
        let line = raw_line.trim();
        let line_lower = line.to_ascii_lowercase();
        if line_lower.starts_with("changes pushed to ")
            || line_lower.starts_with("move forward bookmark ")
            || line_lower.starts_with("move sideways bookmark ")
            || line_lower.starts_with("move backward bookmark ")
            || line_lower.starts_with("add bookmark ")
            || line_lower.starts_with("move forward branch ")
            || line_lower.starts_with("move sideways branch ")
            || line_lower.starts_with("add branch ")
        {
            return true;
        }
        line.contains(" -> ")
            && !line.starts_with('!')
            && !line_lower.contains("[deleted]")
            && !line_lower.contains("(deleted)")
            && (line.contains("..") || line_lower.contains("[new branch]"))
    })
}

/// The new ref SHA named by a push command's output, when one is readable.
///
/// `cube pr create|update` prints the GitHub-verified head (`head <sha>` or
/// the JSON `head` field). Direct `git push` prints the updated ref as
/// `<old>..<new>  <ref> -> <ref>`, and `jj git push` prints
/// `Move forward bookmark <name> from <old> to <new>`. The pushed SHA is the
/// publication evidence a finishing head is compared against; when the
/// output names no commit the caller records only that a push was observed.
fn pushed_ref_sha_from_push_output(output: &str) -> Option<String> {
    if let Some(published) = pr_status::parse_published_announcement(output) {
        return Some(published.sha);
    }
    let as_sha = |value: &str| -> Option<String> {
        let sha = value.trim();
        (6..=64)
            .contains(&sha.len())
            .then_some(sha)
            .filter(|sha| sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
    };
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let lower = line.to_ascii_lowercase();
        if (lower.starts_with("move forward bookmark ")
            || lower.starts_with("move sideways bookmark ")
            || lower.starts_with("move backward bookmark "))
            && let Some((_, new_ref)) = line.rsplit_once(" to ")
            && let Some(sha) = as_sha(new_ref)
        {
            return Some(sha);
        }
        if line.contains(" -> ")
            && let Some((_, rest)) = line.split_once("...").or_else(|| line.split_once(".."))
            && let Some(sha) = rest.split_whitespace().next().and_then(as_sha)
        {
            return Some(sha);
        }
    }
    None
}

/// Resolve the driver's PR-URL capture feed for a completed tool observation.
///
/// Looks up the execution's driver slug and asks
/// [`boss_engine_driver::AgentDriver::pr_url_capture_feed`]. When the slug is
/// unknown, unregistered, or the DB lookup fails, falls back to
/// [`boss_engine_driver::default_pr_url_capture_feed`] so Claude's historical
/// object shape (and the Codex bare-string shape the default also
/// understands) still capture — never poll GitHub for the branch's PR as
/// a substitute.
///
/// Non-`Bash` tools never feed PR-URL capture under any current driver
/// (the default feed and every override map command execution onto the
/// Bash tool name). Return `None` before the DB/registry work so ordinary
/// Read/Edit/etc. PostToolUse events do not pay a SQLite round-trip.
fn pr_url_capture_feed_for_execution(
    server_state: &ServerState,
    execution_id: &str,
    tool_name: &str,
    tool_input: &serde_json::Value,
    tool_response: &serde_json::Value,
) -> Option<boss_engine_driver::PrUrlCaptureFeed> {
    use boss_engine_driver::default_pr_url_capture_feed;

    // Hot-path filter: match `default_pr_url_capture_feed`'s Bash gate
    // before any execution-row lookup. Capture outcomes are unchanged.
    if tool_name != "Bash" {
        return None;
    }

    match driver_for_spawned_execution(&server_state.work_db, execution_id) {
        Some(driver) => driver.pr_url_capture_feed(tool_name, tool_input, tool_response),
        None => default_pr_url_capture_feed(tool_name, tool_input, tool_response),
    }
}

/// Resolve the driver's typed command-outcome feed for a completed tool
/// observation, gated on [`boss_engine_driver::Capability::CommandOutcomeObservation`].
///
/// Returns `None` early for non-`"Bash"` tools before any DB or registry
/// lookup, and returns `None` when the execution's driver does not declare
/// `CommandOutcomeObservation` (degrade, never synthesize).
fn command_outcome_feed_for_execution(
    server_state: &ServerState,
    execution_id: &str,
    tool_name: &str,
    tool_input: &serde_json::Value,
    tool_response: &serde_json::Value,
) -> Option<boss_engine_driver::CommandOutcomeFeed> {
    use boss_engine_driver::Capability;

    if tool_name != "Bash" {
        return None;
    }

    let driver = driver_for_spawned_execution(&server_state.work_db, execution_id)?;
    if !driver.capabilities().provides(Capability::CommandOutcomeObservation) {
        return None;
    }
    driver.command_outcome_feed(tool_name, tool_input, tool_response)
}

/// Given a driver already resolved for an execution, decide whether the
/// degrade path applies and, if so, what its registered
/// [`boss_engine_driver::PostHocInterceptionFn`] (or the implicit `Accept` when
/// none is registered) decided. Split out so this decision logic is
/// unit-testable against [`boss_engine_driver::test_support::StubDriver`]
/// without a DB or a `ServerState`.
///
/// Returns `None` when `driver`'s declared
/// [`boss_engine_driver::AbsenceDisposition`] for
/// [`boss_engine_driver::Capability::ToolUseInterception`] is not `Degrade` —
/// i.e. the driver either provides real-time interception itself (Claude
/// today) or has explicitly opted into `Refuse`/`Synthesize` for this
/// capability via [`boss_engine_driver::CapabilitySet::with_absence_override`].
/// Either way this is not the degrade path and the caller must not log or
/// act.
fn post_hoc_interception_decision(
    driver: &dyn boss_engine_driver::AgentDriver,
    tool_name: &str,
    tool_input: &serde_json::Value,
    tool_response: &serde_json::Value,
) -> Option<boss_engine_driver::PostHocInterceptionAction> {
    use boss_engine_driver::{AbsenceDisposition, Capability, PostHocInterceptionAction};

    let caps = driver.capabilities();
    if caps.provides(Capability::ToolUseInterception) {
        return None;
    }
    if caps.absence_disposition(Capability::ToolUseInterception) != AbsenceDisposition::Degrade {
        return None;
    }
    Some(match driver.post_hoc_interception() {
        Some(f) => f(tool_name, tool_input, tool_response),
        None => PostHocInterceptionAction::Accept,
    })
}

/// On the `PostToolUse` boundary, apply the post-hoc fallback for any driver
/// that landed on [`boss_engine_driver::AbsenceDisposition::Degrade`] for
/// [`boss_engine_driver::Capability::ToolUseInterception`] — i.e. a driver with no
/// real-time PreToolUse hook surface, so [`dispatch_editorial_on_pretooluse`]
/// (which only ever fires on a `PreToolUse` event) and the Claude-only path
/// guard, revision-PR guard, and checkleft push guard never ran for this
/// tool call.
///
/// **This is not equivalent to pre-hoc interception.** The tool has already
/// executed by the time this fires — a driver-registered
/// [`boss_engine_driver::PostHocInterceptionFn`] can only flag the artefact for
/// follow-up, never prevent the call. Every degrade-path call logs a visible
/// warning naming exactly what was skipped, whether or not the driver
/// registers a fn, so "this worker ran without editorial/path/revision-PR/
/// checkleft guards" is never silent (design: agent-driver absence-policy
/// model).
///
/// A driver that *does* declare `ToolUseInterception` (Claude today) is
/// untouched — this returns immediately for it, before any logging, so
/// Claude's behaviour and log volume are unchanged.
pub(super) async fn dispatch_post_hoc_interception_on_post_tool_use(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    use boss_engine_driver::PostHocInterceptionAction;
    use boss_protocol::WorkerEvent;

    let WorkerEvent::PostToolUse {
        tool_name,
        tool_input,
        tool_response,
        ..
    } = &incoming.event
    else {
        return;
    };
    let Some(execution_id) = incoming.run_id.as_deref() else {
        return;
    };

    let driver = driver_for_spawned_execution(&server_state.work_db, execution_id);
    let driver_slug = driver
        .as_ref()
        .map(|driver| driver.descriptor().name.to_owned())
        .or_else(|| {
            server_state
                .work_db
                .get_execution_driver_slug(execution_id)
                .ok()
                .flatten()
        });
    let Some(driver_slug) = driver_slug else { return };
    let Some(driver) = driver else {
        // An unregistered slug (e.g. a task/product configured with a
        // `driver` that has no `DriverRegistry` entry yet) is exactly the
        // hookless-driver situation this dispatch exists to make non-silent:
        // there is no driver instance to consult a PostHocInterceptionFn on,
        // so the outcome is the implicit Accept, but the loss of guards is
        // real and must be logged the same as the registered-but-hookless
        // case below.
        let message = "post_hoc_interception: driver slug is not registered in the DriverRegistry — this tool call \
             ran WITHOUT editorial enforcement, the path guard, the revision-PR guard, and the checkleft \
             push guard. No driver instance is available to run a post-hoc review, so the outcome is the \
             implicit Accept. See PostHocInterceptionFn / PostHocInterceptionAction in the agent-driver \
             crate.";
        if server_state.should_warn_post_hoc_interception_loss(execution_id) {
            tracing::warn!(execution_id, driver = %driver_slug, tool_name = %tool_name, "{message}");
        } else {
            tracing::debug!(execution_id, driver = %driver_slug, tool_name = %tool_name, "{message}");
        }
        return;
    };

    let Some(action) = post_hoc_interception_decision(driver.as_ref(), tool_name, tool_input, tool_response) else {
        // Driver declares real-time ToolUseInterception (Claude today):
        // the path/revision-PR/checkleft guards and the editorial audit
        // already ran for this exact call via the PreToolUse boundary — do
        // not double-process it here, and do not change its behaviour.
        return;
    };

    let loss_of_guards_message = "post_hoc_interception: driver has no real-time PreToolUse hook surface — this tool call ran \
         WITHOUT editorial enforcement, the path guard, the revision-PR guard, and the checkleft push \
         guard. Post-hoc review can only detect problems after the tool already ran; it cannot prevent \
         the call. See PostHocInterceptionFn / PostHocInterceptionAction in the agent-driver crate.";
    if server_state.should_warn_post_hoc_interception_loss(execution_id) {
        tracing::warn!(execution_id, driver = %driver_slug, tool_name = %tool_name, "{loss_of_guards_message}");
    } else {
        tracing::debug!(execution_id, driver = %driver_slug, tool_name = %tool_name, "{loss_of_guards_message}");
    }

    match action {
        PostHocInterceptionAction::Accept => {
            tracing::debug!(
                execution_id,
                driver = %driver_slug,
                tool_name = %tool_name,
                "post_hoc_interception: driver's post-hoc adapter accepted the tool output",
            );
        }
        PostHocInterceptionAction::RequestEdit { reason } => {
            tracing::warn!(
                execution_id,
                driver = %driver_slug,
                tool_name = %tool_name,
                reason = %reason,
                "post_hoc_interception: driver's post-hoc adapter flagged this tool output for \
                 revision — the underlying command has already run and cannot be undone; this is a \
                 detect-after-the-fact signal, not an enforced block",
            );
        }
    }
}

/// Whether the current `(activity, driver)` posture blocks dispatching the next
/// queued probe. A non-interrupting probe requires a write-permitting posture;
/// an interrupting probe can still proceed against a `Working` pane by running
/// the driver's interrupt plan first.
fn posture_blocks_probe(server_state: &ServerState, run_id: &str, slot_id: u8, posture: PaneInputPosture) -> bool {
    !posture.permits_write()
        && !(server_state.next_probe_interrupts(run_id)
            && server_state.pane_typed_input_activity(slot_id) == Some(boss_protocol::WorkerActivity::Working))
}

/// On the driver's turn boundary, pop a pending probe for the run (if
/// any) and type the text into the worker's pane via tmux `send-keys`.
/// The injection arrives at the pane just as the worker becomes idle, so
/// the agent treats it as the next user prompt. After a successful dispatch,
/// records an in-flight entry (with the transcript path and current
/// byte offset) so `dispatch_probe_reply_on_stop` can emit the
/// matching `FrontendEvent::ProbeReplied` when the next boundary lands.
///
/// **Posture guard (fail closed):** the shared
/// [`ServerState::pane_input_posture_for_run`]. After a production Stop
/// fan-out the live activity is normally Idle / WaitingForInput, so the
/// write proceeds. Missing live state, a pre-session/terminal slot, or a
/// mid-turn slot on a driver that does not read mid-turn stdin refuses the
/// write and leaves the probe queued — never fail-open into a non-consuming
/// foreground process.
///
/// **Called twice per turn boundary**, once on each side of
/// `dispatch_completion_on_stop` — see the ordering comment in
/// [`dispatch_worker_event_fanout`]. The pre-completion call is what makes
/// the `next_turn_boundary` commitment real for a driver that takes no
/// mid-turn input: without it, completion could conclude the run was finished
/// and release the pane, and the teardown drain would settle the probe
/// `Abandoned` on the very boundary it had been promised. Both calls are
/// no-ops on the overwhelming majority of boundaries (nothing queued), and
/// the run's single in-flight slot stops the two from both delivering.
///
/// **Every exit is logged and returned.** This function is the drain path a
/// probe accepted with a `next_turn_boundary` commitment depends on, so every
/// exit — including the routine "nothing queued" case and the "queue emptied
/// out from under the peek" race — is named and logged, so a trace can
/// distinguish "no probe was queued" from "the slot vanished" from "something
/// was queued and could not be delivered", which are different bugs. The
/// returned [`ProbeDispatchOutcome`] names the branch taken so tests can
/// assert on it without scraping log output.
pub(super) async fn dispatch_probe_on_stop(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) -> ProbeDispatchOutcome {
    if !incoming.is_turn_boundary() {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }
    let Some(run_id) = incoming.run_id.as_deref() else {
        tracing::debug!("probe on Stop: hook event carried no run_id; nothing to dispatch against");
        return ProbeDispatchOutcome::NoRunId;
    };
    // Peek before doing anything else so the branches below can be honest
    // about *why* they exited. This does not weaken the fail-closed ordering:
    // the claim still happens only after the posture guard passes. It only
    // separates "there was nothing to deliver" from "there was something and
    // we could not deliver it", which the previous shape conflated into the
    // same silent `return`.
    let queued = server_state.pending_probe_count(run_id);
    if queued == 0 {
        tracing::debug!(run_id, "probe on Stop: no probe queued for this run");
        return ProbeDispatchOutcome::NothingQueued;
    }
    // A probe claimed by the pre-completion pass (or any other dispatch path
    // earlier in this same fan-out) holds the run's single in-flight slot.
    // Without this guard the peek above sees the still-nonempty queue and
    // falls through to `deliver_probe_via_pane_write`, whose claim then
    // fails and reports `RacedToEmpty` — an anomaly-shaped outcome for what
    // is, on this path, the routine case.
    if server_state.probe_delivery_slot_blocked(run_id) {
        tracing::debug!(
            run_id,
            queued,
            "probe on Stop deferred: a probe is already in flight for this run and its reply is \
             still outstanding; the queue drains after the next turn boundary",
        );
        return ProbeDispatchOutcome::AlreadyInFlight;
    }
    if let Some(outcome) = super::spoke_probes::dispatch(server_state, run_id).await {
        return outcome;
    }
    let Some(slot_id) = server_state.worker_registry.slot_for_run(run_id) else {
        // Leave queued probes alone — no slot means we cannot deliver
        // and must not drop them by claiming them. If the run is genuinely
        // gone, `release_worker_pane` settles them as `Abandoned`; it is not
        // this path's job to decide that a missing mapping is permanent.
        tracing::warn!(run_id, queued, "probe ready but no slot mapping; leaving probe queued",);
        return ProbeDispatchOutcome::NoSlotMapping;
    };
    if server_state.acp_probe_declared(run_id) {
        return server_state
            .deliver_queued_probe_via_acp(run_id, "probe delivered via ACP session/prompt")
            .await;
    }
    // Fail closed before the claim: no injectable posture must not write
    // bytes to the pane. Captured once so the recorded delivery state below
    // can tell a parked write from a mid-turn buffered one.
    let posture = server_state.pane_input_posture_for_run(run_id, slot_id);
    if posture_blocks_probe(server_state, run_id, slot_id, posture) {
        tracing::warn!(
            run_id,
            slot_id,
            queued,
            activity = server_state
                .pane_typed_input_activity(slot_id)
                .map(boss_protocol::WorkerActivity::as_str),
            "probe on Stop refused: no injectable posture for this worker/driver; leaving probe queued",
        );
        return ProbeDispatchOutcome::PostureRefused;
    }
    deliver_probe_via_pane_write(server_state, run_id, slot_id, posture, "probe injected into pane").await
}

/// Claim the next queued probe for `run_id` and write it into the pane with
/// tmux `send-keys`.
///
/// The delivery mechanism for a pane the worker is *parked* at. A write that
/// succeeds proves tmux accepted the keys, not that the driver took them as a
/// prompt, so the probe stays `Injected` until the driver is seen to start a
/// turn; [`super::parked_delivery`] confirms that, presses Return again when
/// it does not happen, and settles the delivery as failed when it never
/// does. Shared by the `Stop` boundary ([`dispatch_probe_on_stop`]) and the
/// write issued during the `ProbeRun` call ([`dispatch_probe_now`]), which
/// face the identical situation — a worker sitting at its prompt with no
/// boundary of its own coming.
///
/// `posture` may still come through as mid-turn on the `Stop` path (in
/// production the fan-out has set `Idle` by then, so it is a narrow race);
/// that records `Buffered` rather than claiming the worker consumed the text.
/// A mid-turn worker reached deliberately goes through
/// [`inject_probe_mid_turn`] instead, which verifies.
///
/// Like every dispatch path, each exit logs and is named by the returned
/// [`ProbeDispatchOutcome`].
async fn deliver_probe_via_pane_write(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    posture: PaneInputPosture,
    success_message: &'static str,
) -> ProbeDispatchOutcome {
    let queued = server_state.pending_probe_count(run_id);
    if queued == 0 {
        tracing::debug!(run_id, slot_id, "pane write: nothing queued for this run");
        return ProbeDispatchOutcome::NothingQueued;
    }
    // Capture the transcript path + current byte length *before* claiming the
    // probe, so the in-flight entry is complete the moment it exists and no
    // assistant content the worker flushed while we were in this code path is
    // mistaken for the reply.
    let (transcript_path, offset_bytes) = transcript_offset_for_run(server_state, run_id).await;
    let Some(probe) = server_state.try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes) else {
        // We peeked a non-empty queue moments ago, so either another dispatch
        // path claimed the probe or it claimed the run's single delivery slot
        // first. Whoever won owns the probe and records its outcome, so
        // nothing is lost here; it is logged because an unexplained gap
        // between the peek and the claim is exactly the shape of the bug this
        // function was missing instrumentation for.
        tracing::warn!(
            run_id,
            slot_id,
            queued_at_peek = queued,
            "pane write: could not claim a probe after peeking a non-empty queue; another dispatch \
             path holds the probe or the run's delivery slot",
        );
        return ProbeDispatchOutcome::RacedToEmpty;
    };
    let probe_id = probe.probe_id.clone();
    let deadline = probe.deadline;
    match tokio::time::timeout_at(
        deadline,
        super::probe_dispatch::write_claimed_probe(server_state, run_id, slot_id, posture, probe, success_message),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => ProbeDispatchOutcome::Dispatched(server_state.expire_probe_after_operation(run_id, &probe_id).await),
    }
}

/// Claim the next probe after a tool call, preserving its delivery policy.
/// Interrupting probes use the driver plan and confirm a turn boundary before
/// writing. Noninterrupting probes write only when the driver accepts input;
/// otherwise they remain queued for a later boundary or their deadline.
///
/// One claim spans submission and the reply cycle. A buffered write needs
/// matching prompt or transcript evidence before a Stop can settle its reply.
/// This also supports drivers that fold a prompt into the current turn.
/// Engine-originated messages wait for an existing probe reply; requested
/// interrupting probes may displace it through the interrupt delivery path.
pub(super) async fn dispatch_probe_on_post_tool_use(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) -> ProbeDispatchOutcome {
    use boss_protocol::WorkerEvent;
    if !matches!(
        incoming.event,
        WorkerEvent::PostToolUse { .. } | WorkerEvent::PostToolBatch { .. }
    ) {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }
    let Some(run_id) = incoming.run_id.as_deref() else {
        tracing::debug!("probe on PostToolUse: hook event carried no run_id");
        return ProbeDispatchOutcome::NoRunId;
    };

    if !server_state.has_pending_probe(run_id) {
        return ProbeDispatchOutcome::NothingQueued;
    }
    if server_state.next_probe_requires_turn_boundary(run_id) && !server_state.has_non_boundary_pending_probe(run_id) {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }
    if !server_state.project_plan_review_probe_is_deliverable(run_id)
        && !server_state.has_mid_turn_deliverable_pending_probe(run_id)
    {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }

    let queued = server_state.pending_probe_count(run_id);

    // One probe in flight per run: the previous delivery still owes a
    // `ProbeReplied` at the next turn boundary, and the in-flight slot that
    // carries it is single-valued. Delivering now would overwrite it.
    if server_state.has_in_flight_probe(run_id) {
        tracing::debug!(
            run_id,
            queued,
            "probe deferred: a probe is already in flight for this run and its reply is still \
             outstanding; the queue drains after the next turn boundary",
        );
        return ProbeDispatchOutcome::AlreadyInFlight;
    }

    // Spoke hosts do not report mid-turn activity yet; PostToolUse must
    // not type into a busy pane. Stop remains the delivery boundary.
    let Some(slot_id) = server_state.worker_registry.slot_for_run(run_id) else {
        // Leave the probe queued — a later PostToolUse / Stop after slot
        // registration can still deliver it.
        tracing::debug!(run_id, queued, "probe ready but no slot mapping; leaving queued");
        return ProbeDispatchOutcome::NoSlotMapping;
    };

    // Short-circuit *before* pop when there is no injectable posture for
    // this (activity, driver) pair. The fan-out has already applied
    // PostToolUse → Working, so this is `MidTurnBuffered` for an
    // interactive-TUI driver and `Refused` for one that does not read
    // mid-turn stdin. A refusal defers silently to Stop rather than
    // escalating once per tool call.
    if server_state.acp_probe_declared(run_id) {
        return server_state
            .deliver_queued_probe_via_acp(run_id, "probe queued via ACP session/prompt")
            .await;
    }
    let posture = server_state.pane_input_posture_for_run(run_id, slot_id);
    if posture_blocks_probe(server_state, run_id, slot_id, posture) {
        tracing::debug!(
            run_id,
            slot_id,
            activity = server_state
                .pane_typed_input_activity(slot_id)
                .map(boss_protocol::WorkerActivity::as_str),
            "probe deferred: no injectable posture for this worker/driver; remains queued for Stop",
        );
        return ProbeDispatchOutcome::PostureRefused;
    }

    // Guard passed — now claim a probe and the run's delivery slot.
    inject_probe_mid_turn(server_state, run_id, slot_id, posture).await
}

/// Claim the next queued probe for `run_id` and write it into a mid-turn
/// worker's composer, recording what became of it.
///
/// Shared by the two mid-turn delivery opportunities — the `PostToolUse`
/// boundary ([`dispatch_probe_on_post_tool_use`]) and the write issued while
/// the `ProbeRun` RPC is still in hand ([`dispatch_probe_now`]) — so both
/// record the same lifecycle states and the same `[nudge]`
/// marking. `posture` must already have been resolved as write-permitting by
/// the caller; a probe whose write does not happen is put back on the front
/// of the queue with its id intact.
///
/// Like every dispatch path, each exit logs and is named by the returned
/// [`ProbeDispatchOutcome`].
async fn inject_probe_mid_turn(
    server_state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    posture: PaneInputPosture,
) -> ProbeDispatchOutcome {
    let queued = server_state.pending_probe_count(run_id);
    if queued == 0 {
        tracing::debug!(run_id, slot_id, "mid-turn injection: nothing queued for this run");
        return ProbeDispatchOutcome::NothingQueued;
    }
    // Snapshot before claiming — see `deliver_probe_via_pane_write`.
    let (transcript_path, offset_bytes) = transcript_offset_for_run(server_state, run_id).await;
    let Some(probe) = server_state.try_reserve_probe_for_delivery(run_id, transcript_path.clone(), offset_bytes) else {
        tracing::warn!(
            run_id,
            slot_id,
            queued_at_peek = queued,
            "mid-turn injection: could not claim a probe after peeking a non-empty queue; another \
             dispatch path holds the probe or the run's delivery slot",
        );
        return ProbeDispatchOutcome::RacedToEmpty;
    };
    let probe_id = probe.probe_id.clone();
    let deadline = probe.deadline;
    match tokio::time::timeout_at(
        deadline,
        super::probe_dispatch::inject_claimed_probe(server_state, run_id, slot_id, posture, probe),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => ProbeDispatchOutcome::Dispatched(server_state.expire_probe_after_operation(run_id, &probe_id).await),
    }
}

/// Deliver a queued probe to `run_id`'s worker pane during the `ProbeRun`
/// call itself, whenever the worker's pane posture permits a write.
///
/// This is the **first and preferred** delivery opportunity, and the one that
/// makes a probe steer rather than merely arrive:
///
/// * [`PaneInputPosture::Parked`] — the worker is between turns with no
///   further `Stop`/`PostToolUse` coming on its own, so waiting for a
///   boundary would wait forever. The text is written straight in and becomes
///   the worker's next prompt. "Parked" covers `Idle` (Stop with no pending
///   notification) and `WaitingForInput` (Stop while a notification was
///   pending, e.g. a permission prompt the human already dismissed). This is
///   the path the `[effort-escalation-ack]` protocol depends on.
/// * [`PaneInputPosture::MidTurnBuffered`] — the worker is mid-turn on a
///   driver that buffers pane input, so the write lands in the agent's
///   composer and it picks the text up as it works. This is the same
///   transport an explicit input request already uses via
///   [`ServerState::send_input_to_worker`], and it is why a probe no longer
///   has to wait out a long autonomous turn — or even a single long tool
///   call, which a `PostToolUse`-only design would still stall behind.
/// * [`PaneInputPosture::Refused`] — no write may be issued (no live state,
///   pre-session/terminal, or mid-turn on a driver whose foreground process
///   does not read stdin). The probe stays queued and a later `PostToolUse`
///   or `Stop` retries it.
///
/// Deferring on an already-in-flight probe is the same one-reply-cycle rule
/// [`dispatch_probe_on_post_tool_use`] applies; see
/// [`ServerState::has_in_flight_probe`].
///
/// Like [`dispatch_probe_on_stop`], every exit logs and is named by the
/// returned [`ProbeDispatchOutcome`]. This path runs on a detached
/// `tokio::spawn` from the `ProbeRun` handler, so a caller that never sees a
/// probe arrive has no other way to find out what it decided.
pub(super) async fn dispatch_probe_now(server_state: &Arc<ServerState>, run_id: &str) -> ProbeDispatchOutcome {
    if !server_state.has_pending_probe(run_id) {
        return ProbeDispatchOutcome::NothingQueued;
    }
    if server_state.next_probe_requires_turn_boundary(run_id)
        && !server_state
            .live_worker_states
            .declaration_activity_for_run(run_id)
            .is_some_and(|activity| activity.at_turn_boundary)
        && !server_state.has_non_boundary_pending_probe(run_id)
    {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }
    if !server_state.project_plan_review_probe_is_deliverable(run_id)
        && !server_state.has_mid_turn_deliverable_pending_probe(run_id)
    {
        return ProbeDispatchOutcome::NotADeliveryBoundary;
    }
    let queued = server_state.pending_probe_count(run_id);
    if queued == 0 {
        tracing::debug!(run_id, "probe-now: nothing queued for this run");
        return ProbeDispatchOutcome::NothingQueued;
    }
    if server_state.spoke_probe_owner_remains(run_id) {
        if !super::spoke_probes::spoke_parked_for_delivery(server_state, run_id) {
            tracing::debug!(
                run_id,
                queued,
                "probe-now: spoke worker is not parked; probe waits for Stop"
            );
            return ProbeDispatchOutcome::PostureRefused;
        }
        if let Some(outcome) = super::spoke_probes::dispatch(server_state, run_id).await {
            return outcome;
        }
    }
    let Some(slot_id) = server_state.worker_registry.slot_for_run(run_id) else {
        // Worker not yet mapped to a slot (spawning) — probe stays queued.
        tracing::debug!(
            run_id,
            queued,
            "probe-now: no slot mapping; probe waits for a later boundary"
        );
        return ProbeDispatchOutcome::NoSlotMapping;
    };
    if server_state.probe_delivery_slot_blocked(run_id) {
        tracing::debug!(
            run_id,
            queued,
            "probe-now: a probe is already in flight for this run; the queue drains after the \
             next turn boundary",
        );
        return ProbeDispatchOutcome::AlreadyInFlight;
    }
    if server_state.acp_probe_declared(run_id) {
        return server_state
            .deliver_queued_probe_via_acp(run_id, "probe delivered via ACP session/prompt (immediate dispatch)")
            .await;
    }
    let posture = server_state.pane_input_posture_for_run(run_id, slot_id);
    if posture_blocks_probe(server_state, run_id, slot_id, posture) {
        tracing::debug!(
            run_id,
            slot_id,
            queued,
            activity = server_state
                .pane_typed_input_activity(slot_id)
                .map(boss_protocol::WorkerActivity::as_str),
            "probe-now: no injectable posture for this worker/driver; probe waits for a later boundary",
        );
        return ProbeDispatchOutcome::PostureRefused;
    }

    if posture.is_mid_turn() {
        // Mid-turn writes go through the verified injection so the recorded
        // state distinguishes "sitting in the composer" from "we have no
        // idea" — the same treatment they get at a tool boundary.
        return inject_probe_mid_turn(server_state, run_id, slot_id, posture).await;
    }
    // Parked (Idle/WaitingForInput): the text is typed straight in, and is
    // delivered once the driver is seen to start a turn on it.
    deliver_probe_via_pane_write(
        server_state,
        run_id,
        slot_id,
        posture,
        "probe injected into parked worker pane (immediate dispatch)",
    )
    .await
}

/// On the driver's turn boundary that follows a probe dispatch, take
/// the in-flight entry for `run_id`, read transcript bytes written since
/// dispatch, and emit `FrontendEvent::ProbeReplied` on the per-run
/// probe topic. Idempotent: a duplicate boundary with no in-flight
/// probe is a no-op, so observers never see the same `probe_id`
/// reported twice.
///
/// **This is the one path that waits for a turn boundary after a prompt was
/// delivered mid-turn**, so it is the path a folded turn can break. A driver
/// that folds a buffered prompt into the *running* turn — Codex's bare TUI,
/// measured — answers the probe inside that turn and emits exactly one
/// boundary for the two prompts. Taking the in-flight entry at the *first*
/// boundary after dispatch is therefore still right: for a folding driver
/// that boundary already carries the reply, and for a non-folding one it is
/// the boundary at which the buffered text becomes the next prompt. What must
/// not happen — and is why this is called out here — is any attempt to wait
/// for a *second* boundary "for the probe's own turn": a folding driver never
/// produces one, and the probe would sit in flight forever, blocking every
/// later probe for the run behind [`ServerState::has_in_flight_probe`].
///
/// The read itself goes through the run's driver
/// ([`boss_engine_completion::driver_transcript`]). The transcript at
/// `in_flight.transcript_path` is written in the agent's own dialect, and
/// this used to parse it with a hand-rolled Claude-shaped scan — which
/// returned nothing for every Codex rollout record, so a Codex probe could be
/// delivered, answered, and still never produce a `ProbeReplied`. Reaching a
/// folding driver's reply at the right boundary is worth nothing if the
/// reader cannot read the dialect it is written in.
pub(super) async fn dispatch_probe_reply_on_stop(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
) {
    dispatch_probe_reply_on_stop_for_boundary(server_state, incoming, false).await;
}

async fn dispatch_probe_reply_on_stop_for_boundary(
    server_state: &Arc<ServerState>,
    incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    pre_probe_interrupt_boundary: bool,
) {
    if !incoming.is_turn_boundary() {
        return;
    }
    let Some(run_id) = incoming.run_id.as_deref() else {
        return;
    };
    if pre_probe_interrupt_boundary {
        // Retain predecessors until the interrupt outcome settles displacement.
        return;
    }
    if server_state
        .in_flight_probe_id(run_id)
        .is_some_and(|id| server_state.probe_lifecycle_state(&id) == Some(ProbeDeliveryState::Buffered))
    {
        server_state.confirm_parked_write_turn_started(run_id, None, None).await;
    }
    // Remember a genuine boundary until write verification can extract its reply.
    server_state.note_boundary_for_awaiting_probe(run_id);
    let mut previous_replies = Vec::new();
    while let Some(previous) = server_state.take_previous_probe_reply(run_id) {
        previous_replies.push(previous);
    }
    // Compare both identity and lifecycle while holding the ownership lock.
    let current = server_state
        .in_flight_probe_id(run_id)
        .and_then(|probe_id| server_state.take_submitted_probe_reply(run_id, &probe_id));
    // Decide which claim this boundary can consume before awaiting transcript
    // reads: the replacement may be submitted while an older reply is read.
    for previous in previous_replies {
        let replied = dispatch_one_probe_reply(server_state, run_id, &previous, true).await;
        server_state.finish_previous_probe_reply(run_id, &previous.probe_id, replied);
    }
    if let Some(current) = current {
        dispatch_one_probe_reply(server_state, run_id, &current, false).await;
    }
}

pub(super) async fn dispatch_one_probe_reply(
    server_state: &Arc<ServerState>,
    run_id: &str,
    in_flight: &super::probes::InFlightProbe,
    leased: bool,
) -> bool {
    // Guard against extracting a reply for a probe id whose lifecycle
    // was never actually advanced past being queued (e.g. a stale
    // in-flight entry surviving some other bug) — only a probe that
    // was actually written into the pane (Injected/Consumed/Buffered/
    // Unconfirmed/Orphaned) can plausibly have produced a reply.
    //
    // `Orphaned` is included deliberately: that state means the recorded
    // shell pid probed dead at write time, and the engine treats a bare
    // `ESRCH` on that pid as a fragile identity elsewhere too (a wrapper
    // shell that exec'd or exited leaves the real agent alive). A reply
    // arriving is direct evidence the write did land, and it corrects the
    // record to `Replied` — which is strictly better than discarding a real
    // answer to defend a guess.
    match server_state.probe_lifecycle_state(&in_flight.probe_id) {
        Some(
            ProbeDeliveryState::Injected
            | ProbeDeliveryState::Consumed
            | ProbeDeliveryState::Buffered
            | ProbeDeliveryState::Unconfirmed
            | ProbeDeliveryState::Orphaned,
        ) => {}
        other => {
            tracing::warn!(
                run_id,
                probe_id = %in_flight.probe_id,
                ?other,
                "probe reply skipped: lifecycle state was not a dispatched state",
            );
            return false;
        }
    }
    let Some(transcript_path) = in_flight.transcript_path.as_deref() else {
        tracing::warn!(
            run_id,
            probe_id = %in_flight.probe_id,
            "probe reply skipped: no transcript path was recorded at dispatch",
        );
        return false;
    };
    let driver = boss_engine_completion::driver_transcript::driver_for_spawned_execution(&server_state.work_db, run_id);
    let text = match read_assistant_reply(
        driver.as_deref(),
        transcript_path,
        in_flight.offset_bytes,
        in_flight.end_offset,
    )
    .await
    {
        Ok(Some(text)) => text,
        Ok(None) => {
            tracing::warn!(
                run_id,
                probe_id = %in_flight.probe_id,
                transcript_path,
                "probe reply skipped: transcript had no assistant turn after dispatch offset",
            );
            return false;
        }
        Err(err) => {
            tracing::warn!(
                run_id,
                probe_id = %in_flight.probe_id,
                transcript_path,
                ?err,
                "probe reply skipped: transcript read failed",
            );
            return false;
        }
    };
    if leased {
        if !server_state.commit_previous_probe_reply(run_id, &in_flight.probe_id) {
            return false;
        }
    } else {
        server_state.set_probe_lifecycle(&in_flight.probe_id, ProbeDeliveryState::Replied);
    }
    let envelope = FrontendEventEnvelope::push(FrontendEvent::ProbeReplied {
        run_id: run_id.to_owned(),
        probe_id: in_flight.probe_id.clone(),
        text,
    });
    server_state.topic_broker.publish(&probe_topic(run_id), envelope).await;
    tracing::info!(
        run_id,
        probe_id = %in_flight.probe_id,
        "probe reply emitted",
    );
    true
}

pub(super) use super::native_boundary::dispatch_completion_on_stop;

#[cfg(test)]
mod editorial_gate_tests {
    use super::editorial_pretooluse_candidate;
    use boss_protocol::WorkerEvent;
    use serde_json::json;

    fn gh_pretooluse_event() -> WorkerEvent {
        WorkerEvent::PreToolUse {
            session_id: "sess-1".to_string(),
            tool_name: "Bash".to_string(),
            tool_input: json!({ "command": "gh pr create --title t --body b" }),
        }
    }

    #[test]
    fn flag_off_skips_even_a_matching_gh_command() {
        let event = gh_pretooluse_event();
        assert_eq!(editorial_pretooluse_candidate(false, &event, Some("exec_1")), None);
    }

    #[test]
    fn flag_on_matching_bash_gh_command_is_a_candidate() {
        let event = gh_pretooluse_event();
        assert_eq!(
            editorial_pretooluse_candidate(true, &event, Some("exec_1")),
            Some(("gh pr create --title t --body b", "exec_1"))
        );
    }

    #[test]
    fn flag_on_non_bash_tool_is_skipped() {
        let event = WorkerEvent::PreToolUse {
            session_id: "sess-1".to_string(),
            tool_name: "Read".to_string(),
            tool_input: json!({ "command": "gh pr create --title t --body b" }),
        };
        assert_eq!(editorial_pretooluse_candidate(true, &event, Some("exec_1")), None);
    }

    #[test]
    fn flag_on_non_editorial_command_is_skipped() {
        let event = WorkerEvent::PreToolUse {
            session_id: "sess-1".to_string(),
            tool_name: "Bash".to_string(),
            tool_input: json!({ "command": "ls -la" }),
        };
        assert_eq!(editorial_pretooluse_candidate(true, &event, Some("exec_1")), None);
    }

    #[test]
    fn flag_on_missing_run_id_is_skipped() {
        let event = gh_pretooluse_event();
        assert_eq!(editorial_pretooluse_candidate(true, &event, None), None);
    }

    #[test]
    fn flag_on_non_pretooluse_event_is_skipped() {
        let event = WorkerEvent::Stop {
            session_id: "sess-1".to_string(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        };
        assert_eq!(editorial_pretooluse_candidate(true, &event, Some("exec_1")), None);
    }
}

/// How many consecutive `max_tokens` turns the engine will auto-continue
/// before failing closed into normal unfinished-run handling.
pub(crate) const MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS: u8 = 3;

/// The continuation prompt sent after a truncated ACP turn. It is a normal
/// in-session prompt through the same single-flight queue as any other probe,
/// not a fresh worker or a new terminal session.
pub(crate) const ACP_MAX_TOKENS_CONTINUATION_PROMPT: &str = "[engine] Your previous turn ended because it reached the model's maximum output-token limit (stopReason=max_tokens), so it may be incomplete. Continue exactly where you stopped: finish the interrupted action, verify any partial work, and then carry on with the task. Do not restart from the beginning.";

impl ServerState {
    /// Subscribe to an ACP worker's ordered lifecycle events and drive the
    /// engine-side reactions that must not depend on terminal scraping:
    /// max-token continuation and controller-loss cleanup.
    pub(crate) fn start_acp_event_pump(
        &self,
        run_id: &str,
        controller: boss_engine_acp_worker::AcpWorkerController,
        mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    ) {
        let server_weak = self._self_weak.clone();
        if server_weak.upgrade().is_none() {
            tracing::debug!(run_id, "ACP event pump not started: ServerState already dropped");
            return;
        }
        let run_id = run_id.to_owned();
        let mut events = controller.subscribe();
        boss_task_scope::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    recv = events.recv() => match recv {
                        Ok(event) => {
                            let Some(server) = server_weak.upgrade() else {
                                break;
                            };
                            if server.handle_acp_worker_event(&run_id, &controller, event).await {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                run_id = %run_id,
                                skipped,
                                "ACP event pump lagged; continuing from the newest event",
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            tracing::debug!(run_id = %run_id, "ACP event pump stopped");
        });
    }

    async fn handle_acp_worker_event(
        &self,
        run_id: &str,
        controller: &boss_engine_acp_worker::AcpWorkerController,
        event: boss_engine_acp_worker::AcpWorkerEvent,
    ) -> bool {
        use boss_engine_acp_worker::AcpWorkerEvent;
        match event {
            AcpWorkerEvent::TurnCompleted(outcome) => {
                self.handle_acp_turn_completed(run_id, controller, outcome).await;
                false
            }
            AcpWorkerEvent::TurnFailed { error, .. } => {
                tracing::warn!(run_id, %error, "ACP worker turn failed");
                false
            }
            AcpWorkerEvent::CancelSent { session_id } => {
                tracing::info!(run_id, session_id, "ACP session/cancel sent");
                false
            }
            AcpWorkerEvent::Disconnected { reason } => {
                tracing::warn!(run_id, %reason, "ACP worker controller disconnected");
                self.acp_workers.remove(run_id);
                true
            }
            AcpWorkerEvent::SessionClosed(outcome) => {
                tracing::info!(run_id, ?outcome, "ACP worker session closed");
                self.acp_workers.remove(run_id);
                true
            }
            AcpWorkerEvent::PromptDispatched { .. } | AcpWorkerEvent::SessionUpdate { .. } => false,
        }
    }

    /// Detect output-token truncation on an unfinished ACP turn and queue a
    /// bounded in-session continuation.
    ///
    /// Truncation is signalled either directly via ACP `stopReason == max_tokens`
    /// (runtimes such as Goose) or via a newly recorded root-session
    /// `usage.jsonl` step-finish with `finish_reason == "length"` when the
    /// ACP result reports `end_turn` (opencode 1.19.6 on Bedrock).
    ///
    /// The counter belongs to the run's controller entry. A non-truncated turn
    /// resets it, and once the third continuation has been queued no further
    /// continuation is issued until such a reset: the worker is left to the
    /// ordinary unfinished-run path instead of looping forever and burning
    /// provider quota.
    pub(crate) async fn handle_acp_turn_completed(
        &self,
        run_id: &str,
        controller: &boss_engine_acp_worker::AcpWorkerController,
        outcome: boss_engine_acp_worker::AcpTurnOutcome,
    ) {
        let Some(decision) = self.acp_workers.record_turn_completed(
            run_id,
            &controller.session_info().session_id,
            outcome.seq,
            &outcome.stop_reason,
        ) else {
            return;
        };
        if decision.truncated {
            tracing::warn!(
                run_id,
                request_id = ?outcome.request_id,
                prompt_id = ?outcome.prompt_id,
                journal_seq = outcome.seq,
                stop_reason = ?outcome.stop_reason,
                truncation_source = decision.truncation_source,
                consecutive_max_tokens = decision.consecutive,
                "ACP worker turn truncated at max_tokens",
            );
            if self.execution_is_terminal(run_id) {
                self.acp_workers.clear_continuation_turn(run_id);
                tracing::info!(
                    run_id,
                    "ACP max_tokens continuation skipped: execution is already terminal"
                );
                return;
            }
            if self.probe_delivery_slot_blocked(run_id) {
                self.acp_workers.clear_continuation_turn(run_id);
                tracing::info!(
                    run_id,
                    "ACP max_tokens continuation skipped: a probe currently holds the delivery slot"
                );
                return;
            }
            if decision.consecutive <= MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS {
                self.acp_workers.claim_continuation_turn(run_id, outcome.seq);
                match controller
                    .enqueue_prompt(
                        ACP_MAX_TOKENS_CONTINUATION_PROMPT,
                        boss_engine_acp_worker::PromptPriority::Normal,
                    )
                    .await
                {
                    Ok(handle) => {
                        tracing::info!(
                            run_id,
                            prompt_id = handle.prompt_id(),
                            truncation_source = decision.truncation_source,
                            continuation = decision.consecutive,
                            "queued bounded ACP max_tokens continuation",
                        );
                        return;
                    }
                    Err(error) => {
                        self.acp_workers.clear_continuation_turn(run_id);
                        tracing::warn!(run_id, %error, "could not queue ACP max_tokens continuation");
                    }
                }
            } else {
                self.acp_workers.clear_continuation_turn(run_id);
                tracing::warn!(
                    run_id,
                    consecutive_max_tokens = decision.consecutive,
                    cap = MAX_CONSECUTIVE_MAX_TOKENS_CONTINUATIONS,
                    truncation_source = decision.truncation_source,
                    "ACP max_tokens continuation cap reached; leaving the run to normal unfinished-run handling",
                );
            }
        }
        // If a non-interrupting probe waited while this turn was active, flush
        // it at the turn boundary now that the ACP session is idle.
        if !controller.is_busy()
            && self.has_pending_probe(run_id)
            && !self.probe_delivery_slot_blocked(run_id)
            && let Some(server) = self._self_weak.upgrade()
        {
            self.acp_workers.arm_socket_probe_boundary(run_id, outcome.seq);
            let dispatched = dispatch_probe_now(&server, run_id).await;
            if !matches!(dispatched, ProbeDispatchOutcome::Dispatched(_)) {
                self.acp_workers.clear_socket_probe_boundary(run_id);
            }
        }
    }
}

#[cfg(test)]
#[path = "worker_events_post_hoc_interception_tests.rs"]
mod post_hoc_interception_decision_tests;
