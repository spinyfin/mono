//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use std::ops::ControlFlow;

use super::*;

use crate::nudge_breaker::NUDGE_DELIVERY_DEADLINE;

/// Why a nudge given up at [`NUDGE_DELIVERY_DEADLINE`] was not delivered, as
/// recorded on the withdrawn probe and in the failure reason.
const OVERDUE_NUDGE_DETAIL: &str = "the nudge could not be written into the worker's pane within the delivery \
     deadline after it was issued, and was withdrawn; each refused or failed attempt is in the engine log";

pub(super) const PROPOSAL_OBSERVATION_FINGERPRINT: &str = "codex-unobserved-proposal";

/// Result of comparing a retained produce-a-PR intent against current
/// engine state. `Handled` means the caller must not replay the captured
/// intent: `Some` is the outcome to surface, `None` means the intent was
/// retired and finalization belongs to another path.
enum StaleNoPr {
    StillNoPr,
    Handled(Option<StopOutcome>),
}

impl WorkerCompletionHandler {
    /// Generic auto-nudge gate. Records the intent to nudge `execution`
    /// against the circuit breaker (keyed by `fingerprint`, which must
    /// encode the work state so an unchanged state counts as
    /// unproductive) and either:
    ///
    /// - queues `probe_text`, publishes the awaiting-PR signal, and
    ///   returns `proceed_outcome` (the nudge fired); or
    /// - fails the execution via [`Self::fail_for_unproductive_nudges`]
    ///   and returns [`StopOutcome::NudgeBreakerParked`] (the breaker
    ///   tripped — `max_unproductive_nudges` consecutive nudges fired
    ///   with no state change).
    ///
    /// Before any of that it settles the previous nudge
    /// ([`ProbeQueuer::nudge_delivery`]): one that has not reached the worker
    /// yet holds the ladder where it is, one that never arrived comes back
    /// off the count, and a run of failed deliveries ends the attempt through
    /// [`Self::fail_for_undeliverable_nudges`].
    ///
    /// Declaration questions instead park for human direction without
    /// entering worker-failure teardown.
    ///
    /// This is the single choke point for the nudge loop: bounding it
    /// here makes the breaker generic to *every* auto-nudge, not just
    /// the "produce a PR" one. It is also the suppression point for
    /// worker-declared escalations/blockers (below): before touching the
    /// circuit breaker at all, refuse to nudge an execution that has an
    /// unresolved blocker/escalation attention item from a proposal. Legacy effort markers only get
    /// corrective guidance and never create this attention hold —
    /// dogging a worker that just told the coordinator it's stuck awaiting
    /// direction is exactly the failure this exists to prevent (incident
    /// 2026-07-02, exec_18b5243e65ff188_2d).
    pub(super) async fn nudge_or_park(
        &self,
        execution: &crate::work::WorkExecution,
        probe_text: &str,
        fingerprint: &str,
        bound_pr_url: Option<&str>,
        proceed_outcome: StopOutcome,
    ) -> StopOutcome {
        let proposal_observation = fingerprint == PROPOSAL_OBSERVATION_FINGERPRINT;
        // A refused done report the worker has not received yet replaces
        // whatever this caller would have said, and neither build-wait wording
        // nor background processes hold it back.
        let refusal = if proposal_observation {
            // Not replaced, but retire a delivered one before this nudge takes
            // over what the queuer reports on.
            self.settle_owed_nudge(&execution.id);
            None
        } else {
            self.owed_refusal(&execution.id, fingerprint)
        };
        let (probe_text, fingerprint, bound_pr_url, proceed_outcome) = match &refusal {
            Some(owed) => (
                owed.probe_text.as_str(),
                owed.fingerprint.as_str(),
                owed.bound_pr_url.as_deref(),
                StopOutcome::AwaitingInput,
            ),
            None => (probe_text, fingerprint, bound_pr_url, proceed_outcome),
        };
        // Retain concrete recovery before any explicit hold can return. The
        // recurring sweep retries it after the hold clears, even without a Stop.
        if proposal_observation {
            self.background_children_tracker.record_intent(
                &execution.id,
                BackgroundNudgeIntent {
                    probe_text: probe_text.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    bound_pr_url: bound_pr_url.map(str::to_owned),
                    proceed_outcome: proceed_outcome.clone(),
                    activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                    hold: NudgeHold::Debounced,
                    recovery: false,
                },
            );
        }
        // Operator hold (`bossctl agents hold`): the most explicit
        // suppression signal there is — a human deliberately exempted this
        // run from the idle-park sweep. Checked before every other signal
        // so a held run never even reaches the breaker, matching
        // `crate::hold_registry`'s "sweeps must respect it" contract.
        if let Some(record) = self.hold_registry.get(&execution.id) {
            tracing::info!(
                execution_id = %execution.id,
                reason = record.reason.as_deref().unwrap_or("(none given)"),
                "auto-nudge: suppressed — execution is held by an operator",
            );
            self.publisher
                .publish(
                    &execution.id,
                    &execution.work_item_id,
                    execution.status.as_str(),
                    "worker_held",
                )
                .await;
            return StopOutcome::Held { reason: record.reason };
        }
        // Unresolved blocker, attention-only effort, or baseline-missing
        // signals hold the slot and the circuit breaker is not consulted.
        // Worker-blocker and escalation holds are bounded by
        // [`Self::settle_worker_signal`]; the baseline-missing hold lasts
        // until a person resolves its attention item.
        if let Some(reason) = self.unresolved_worker_signal_reason(execution) {
            tracing::debug!(
                execution_id = %execution.id,
                %reason,
                "auto-nudge: suppressed — worker has an unresolved escalation/blocker",
            );
            self.publisher
                .publish(
                    &execution.id,
                    &execution.work_item_id,
                    execution.status.as_str(),
                    "worker_escalation_pending",
                )
                .await;
            return StopOutcome::EscalationPending { reason };
        }
        if let Some(reason) = self.awaiting_project_plan_decision_reason(execution) {
            tracing::info!(
                execution_id = %execution.id,
                %reason,
                "auto-nudge: suppressed — design worker is awaiting a project-plan review or owner \
                 decision; execution keeps its lease and pane until the decision is delivered",
            );
            self.publisher
                .publish(
                    &execution.id,
                    &execution.work_item_id,
                    execution.status.as_str(),
                    "project_plan_decision_pending",
                )
                .await;
            return StopOutcome::EscalationPending { reason };
        }
        if let Some(outcome) = self.hold_for_expired_wait(&execution.id) {
            return outcome;
        }
        // Worker-declared wait (`boss propose wait`): a structured, bounded
        // "I am deliberately waiting" signal. Holds the produce-a-PR nudge
        // and the circuit breaker until expiry. Does not pause the stale
        // worker reap or other safety checks. Checked before the breaker so
        // a suppressed Stop never burns the cap. The recurring recheck
        // (NudgeHold::WorkerWait) is what resumes the ladder after expiry
        // without requiring another unsolicited Stop.
        let wait = match self.active_completion_wait(&execution.id) {
            Ok(wait) => wait,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "could not read durable nudge wait");
                return StopOutcome::DbError;
            }
        };
        if let Some(wait) = wait {
            self.background_children_tracker.record_intent(
                &execution.id,
                BackgroundNudgeIntent {
                    probe_text: probe_text.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    bound_pr_url: bound_pr_url.map(str::to_owned),
                    proceed_outcome: proceed_outcome.clone(),
                    activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                    hold: NudgeHold::WorkerWait,
                    recovery: refusal.is_some(),
                },
            );
            tracing::info!(
                execution_id = %execution.id,
                reason = %wait.reason,
                expires_at_epoch = wait.expires_at_epoch,
                "auto-nudge: suppressed — worker declared an unexpired wait (breaker not consulted, no probe queued)"
            );
            self.publisher
                .publish(
                    &execution.id,
                    &execution.work_item_id,
                    execution.status.as_str(),
                    "worker_wait_pending",
                )
                .await;
            return StopOutcome::WorkerWaitPending {
                reason: wait.reason,
                expires_at_epoch: wait.expires_at_epoch,
            };
        }
        // Build-wait suppression (2026-07-14 log-volume incident): a
        // worker narrating that it is legitimately waiting on a
        // backgrounded build/test gate must not be nudged — each nudge
        // wakes it, gets an unproductive-but-honest "still building,
        // waiting" reply, and manufactures the very Stop cadence that
        // exhausts the breaker below. Check this BEFORE touching
        // `nudge_breaker` so a suppressed Stop never burns the cap; once
        // the worker's own armed monitor wakes it with real news (a push,
        // a different reply), the next Stop simply won't match the
        // heuristic and falls through to the normal flow. Bounded by
        // `build_wait_tracker`'s horizon so a worker that keeps saying
        // "waiting" forever without ever finishing still eventually
        // reaches the normal nudge/park path (requirement: genuine wedge
        // detection must keep working).
        // Concrete proposal recovery takes precedence over prose about a build wait.
        if !proposal_observation
            && refusal.is_none()
            && let Some(text) = self.build_wait_narration(&execution.id).await
            && let Some(signal) = detect_build_wait_signal(&text)
        {
            self.restore_build_wait(&execution.id);
            let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();
            match self
                .build_wait_tracker
                .record(&execution.id, now_epoch_secs, self.build_wait_horizon_secs)
            {
                BuildWaitDecision::Suppress { waited_secs } => {
                    tracing::info!(
                        execution_id = %execution.id,
                        matched_phrase = signal.matched_phrase,
                        waited_secs,
                        horizon_secs = self.build_wait_horizon_secs,
                        "auto-nudge: suppressed — worker is narrating a legitimate backgrounded \
                         build/test wait (breaker not consulted, no probe queued)"
                    );
                    self.publisher
                        .publish(
                            &execution.id,
                            &execution.work_item_id,
                            execution.status.as_str(),
                            "worker_build_wait_pending",
                        )
                        .await;
                    if self.stranded_nudge_recovery() {
                        self.hold_for_build_wait(
                            execution,
                            probe_text,
                            fingerprint,
                            bound_pr_url,
                            proceed_outcome,
                            waited_secs,
                        );
                    }
                    return StopOutcome::BuildWaitPending { waited_secs };
                }
                BuildWaitDecision::Expired { waited_secs } => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        matched_phrase = signal.matched_phrase,
                        waited_secs,
                        horizon_secs = self.build_wait_horizon_secs,
                        "auto-nudge: build-wait horizon elapsed — no longer suppressing, falling \
                         back to the normal nudge/park flow"
                    );
                    // Fall through to the normal nudge/park flow below.
                }
            }
        }
        self.retire_superseded_build_wait(&execution.id, probe_text, fingerprint);
        // Background-children suppression (observed live 2026-07-17): the
        // worker's own turn genuinely ended (Stop fired, hooks go quiet), but its
        // process tree still has live descendants outside the foreground
        // driver process group — a backgrounded subagent spawned via the
        // harness Agent tool that
        // has not yet reported back with a task-notification. That is
        // WAITING, not stalled: nudging it just manufactures the next
        // Stop and burns the breaker cap below, exactly like the
        // build-wait case above. Checked before `nudge_breaker` for the
        // same reason — a suppressed Stop must never burn the cap.
        // Bounded by `background_children_tracker`'s horizon so a
        // genuinely wedged subagent (one that never exits) still
        // eventually reaches the normal nudge/park path.
        // NOTE: none of the arms below clear the tracked *intent* on their
        // own anymore — only the wait-duration horizon. Whether the intent
        // itself survives this call is decided once, after the breaker
        // verdict is known, below. Clearing it here (the previous shape)
        // meant `NudgeDecision::TooSoon` always found the intent already
        // gone, so `pending_background_nudge_execution_ids()` silently
        // dropped the execution on the very first debounced recheck —
        // exactly the stranding this suppression exists to prevent.
        let delegated_descendant_count = if refusal.is_some() {
            Ok(0)
        } else {
            self.background_activity_probe
                .live_delegated_descendant_count(&execution.id)
        };
        match delegated_descendant_count {
            Ok(0) => {
                // A previously delegated child exited between recurring sweeps.
                // Clear its wait baseline before the normal nudge proceeds.
                self.background_children_tracker.forget_horizon(&execution.id);
            }
            Ok(descendant_count) => {
                let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();
                match self.background_children_tracker.record(
                    &execution.id,
                    now_epoch_secs,
                    self.background_children_horizon_secs,
                ) {
                    BuildWaitDecision::Suppress { waited_secs } => {
                        self.background_children_tracker.record_intent(
                            &execution.id,
                            BackgroundNudgeIntent {
                                probe_text: probe_text.to_owned(),
                                fingerprint: fingerprint.to_owned(),
                                bound_pr_url: bound_pr_url.map(str::to_owned),
                                proceed_outcome: proceed_outcome.clone(),
                                activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                                hold: if proposal_observation {
                                    NudgeHold::Debounced
                                } else {
                                    NudgeHold::BackgroundChildren
                                },
                                recovery: refusal.is_some(),
                            },
                        );
                        tracing::info!(
                            execution_id = %execution.id,
                            descendant_count,
                            waited_secs,
                            horizon_secs = self.background_children_horizon_secs,
                            "auto-nudge: suppressed — worker has live background children; holding \
                             (breaker not consulted, no probe queued)"
                        );
                        self.publisher
                            .publish(
                                &execution.id,
                                &execution.work_item_id,
                                execution.status.as_str(),
                                "worker_background_children_pending",
                            )
                            .await;
                        return StopOutcome::BackgroundChildrenPending {
                            descendant_count,
                            waited_secs,
                        };
                    }
                    BuildWaitDecision::Expired { waited_secs } => {
                        self.background_children_tracker.forget_horizon(&execution.id);
                        tracing::warn!(
                            execution_id = %execution.id,
                            descendant_count,
                            waited_secs,
                            horizon_secs = self.background_children_horizon_secs,
                            "auto-nudge: background-children horizon elapsed — no longer suppressing, \
                             falling back to the normal nudge/park flow"
                        );
                        // Fall through to the normal nudge/park flow below.
                    }
                }
            }
            Err(reason) => {
                self.background_children_tracker.forget_horizon(&execution.id);
                tracing::debug!(
                    execution_id = %execution.id,
                    %reason,
                    "auto-nudge: background-child probe indeterminate — proceeding to nudge; \
                     suppression precondition could not be evaluated"
                );
            }
        }
        // Settle the prior delivery before charging another nudge.
        let outcome = if let Some(outcome) = self.nudge_delivery_gate(execution, bound_pr_url).await {
            outcome
        } else {
            self.record_nudge(execution, probe_text, fingerprint, bound_pr_url, &proceed_outcome)
                .await
        };
        // A debounced Stop carries no evidence the worker resumed — the
        // nudge simply didn't fire this round because of the fingerprint
        // debounce window — so the intent must stay observable for the
        // recurring background-nudge recheck sweep
        // (`pending_background_nudge_execution_ids`) to re-evaluate later.
        // Re-record with fresh context (a new watermark, in particular) so
        // the recheck compares against current state, not stale state from
        // whenever this intent was first captured. Every other outcome
        // means the nudge/park path actually concluded (or an early
        // `BackgroundChildrenPending`/similar suppression above already
        // returned), so any tracked intent is stale and safe to drop.
        //
        // Tagged `Debounced`, and that tag is load-bearing: this record is
        // the ONLY thing that can ever move this execution again. Its
        // worker's turn just ended, and the sole producer of the "next
        // Stop" this arm is waiting for is a probe — which is exactly what
        // the debounce declined to send. Retiring it on hook activity (the
        // `BackgroundChildren` rule) leaves nothing scheduled to look at the
        // execution again; see [`NudgeHold::Debounced`].
        //
        // A nudge that was just issued is tracked too, as `AwaitingDelivery`.
        // The boundary path relies on the worker's reply to produce the next
        // Stop, and that only holds for a nudge the worker receives: one left
        // queued, or written into a pane that starts no turn, produces no
        // Stop at all. The recheck retires this hold once the nudge is known
        // to have arrived, and otherwise is what re-delivers it, re-issues it
        // or ends the attempt as a delivery failure.
        let hold = if matches!(outcome, StopOutcome::NudgeDebounced) {
            Some(NudgeHold::Debounced)
        } else if Self::nudge_queued_a_probe(&outcome) {
            Some(NudgeHold::AwaitingDelivery)
        } else {
            None
        };
        self.drop_owed_nudge_after(&execution.id, &outcome);
        match hold {
            Some(hold) => self.background_children_tracker.record_intent(
                &execution.id,
                BackgroundNudgeIntent {
                    probe_text: probe_text.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    bound_pr_url: bound_pr_url.map(str::to_owned),
                    proceed_outcome,
                    activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                    hold,
                    recovery: refusal.is_some(),
                },
            ),
            None => self.background_children_tracker.forget_intent(&execution.id),
        }
        if proposal_observation && Self::nudge_queued_a_probe(&outcome) {
            self.staged_unobserved_commands.take_unobserved_proposal(&execution.id);
        }
        outcome
    }

    /// Hold pending delivery and hand failed deliveries back before any
    /// auto-nudge path consults the shared breaker.
    pub(super) async fn nudge_delivery_gate(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: Option<&str>,
    ) -> Option<StopOutcome> {
        match self.probe_queuer.nudge_delivery(&execution.id) {
            NudgeDelivery::Settled => self.nudge_breaker.delivery_confirmed(&execution.id),
            NudgeDelivery::Pending { .. } => {
                tracing::info!(
                    execution_id = %execution.id,
                    "auto-nudge: held — the previous nudge has not reached the worker yet (still \
                     queued, or written and awaiting a driver turn); not issuing another and not \
                     counting one",
                );
                return Some(StopOutcome::NudgeDebounced);
            }
            NudgeDelivery::Withdrawn { nudge_id } => {
                self.nudge_breaker.settle_undelivered(&execution.id, &nudge_id, false);
            }
            NudgeDelivery::Displaced {
                nudge_id,
                by_probe_id,
                was_submitted,
            } => {
                if was_submitted {
                    self.nudge_breaker.delivery_confirmed(&execution.id);
                }
                let failures = self.nudge_breaker.settle_undelivered(&execution.id, &nudge_id, false);
                tracing::info!(
                    execution_id = %execution.id,
                    nudge_id,
                    by_probe_id,
                    consecutive_delivery_failures = failures,
                    "auto-nudge: previous nudge turn was interrupted by an engine probe; \
                     refunding strike without counting a delivery failure so it re-delivers \
                     after the probe turn completes",
                );
            }
            NudgeDelivery::Failed { nudge_id, detail } => {
                if !self.worker_is_alive_and_making_progress(&execution.id)
                    && let Some(outcome) = self
                        .try_requeue_undeliverable_nudge_for_provider_limit(execution, &detail)
                        .await
                {
                    return Some(outcome);
                }
                let failures = self.nudge_breaker.settle_undelivered(&execution.id, &nudge_id, true);
                tracing::warn!(
                    execution_id = %execution.id,
                    nudge_id,
                    consecutive_delivery_failures = failures,
                    max = self.max_unproductive_nudges,
                    detail,
                    "auto-nudge: the previous nudge was not delivered; it is not counted against \
                     the worker",
                );
                if failures >= self.max_unproductive_nudges {
                    if self.worker_is_alive_and_making_progress(&execution.id) {
                        return Some(
                            self.surface_undeliverable_nudges_without_failing(execution, failures, &detail)
                                .await,
                        );
                    }
                    return Some(
                        self.fail_for_undeliverable_nudges(execution, failures, bound_pr_url, &detail)
                            .await,
                    );
                }
            }
        }
        None
    }

    /// Consult the breaker for a nudge whose predecessor has been settled,
    /// and queue the probe when it allows one. The second half of
    /// [`Self::nudge_or_park`].
    async fn record_nudge(
        &self,
        execution: &crate::work::WorkExecution,
        probe_text: &str,
        fingerprint: &str,
        bound_pr_url: Option<&str>,
        proceed_outcome: &StopOutcome,
    ) -> StopOutcome {
        if matches!(proceed_outcome, StopOutcome::AwaitingRunDoneDeclaration { .. })
            && !self.probe_queuer.can_queue_turn_boundary_probe(&execution.id)
        {
            return proceed_outcome.clone();
        }
        match self.nudge_breaker.record(
            &execution.id,
            fingerprint,
            self.max_unproductive_nudges,
            (self.now_fn)(),
        ) {
            NudgeDecision::Proceed { count } => {
                tracing::info!(
                    execution_id = %execution.id,
                    nudge_count = count,
                    max = self.max_unproductive_nudges,
                    "auto-nudge: queueing probe (under circuit-breaker cap)"
                );
                self.nudge_breaker.note_nudge_activity_watermark(
                    &execution.id,
                    self.background_activity_probe.activity_watermark(&execution.id),
                );
                self.publish_awaiting_pr(execution).await;
                if matches!(proceed_outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }) {
                    if !self
                        .probe_queuer
                        .queue_probe_at_turn_boundary(&execution.id, probe_text)
                    {
                        self.nudge_breaker.revert_undelivered(&execution.id);
                        return StopOutcome::NudgeDebounced;
                    }
                    RUN_DONE_BACKSTOP_ASKED.inc(&self.metrics);
                } else {
                    self.probe_queuer.queue_probe(&execution.id, probe_text);
                }
                self.note_owed_nudge_queued(&execution.id, fingerprint);
                proceed_outcome.clone()
            }
            NudgeDecision::TooSoon { since_last } => {
                // The identical fingerprint was just nudged; a Stop this
                // close on its heels can't carry new information (see
                // `nudge_breaker` module docs — this is the fix for the
                // 2026-07-14 exec_18c21b03972f3920_49 incident: three
                // identical "push to the existing PR" probes fired 8-9s
                // apart against a revision that had already pushed).
                // Wait quietly rather than re-sending the same probe text;
                // the next Stop (or the merge poller) re-evaluates from
                // scratch and can still finalize or nudge once state
                // actually moves.
                tracing::debug!(
                    execution_id = %execution.id,
                    fingerprint,
                    since_last_ms = since_last.as_millis(),
                    "auto-nudge: suppressed — identical fingerprint re-fired inside the debounce \
                     window; waiting for external state to change before re-nudging",
                );
                StopOutcome::NudgeDebounced
            }
            NudgeDecision::Trip { count } => {
                if matches!(proceed_outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }) {
                    self.park_undeclared_run(execution, count).await
                } else {
                    self.fail_for_unproductive_nudges(
                        execution,
                        count,
                        bound_pr_url,
                        "no new commit, PR, or state change",
                    )
                    .await
                }
            }
        }
    }

    /// Retain delivery and recurring eligibility checks. An awaiting declaration
    /// is retained even when no probe was queued: an idle worker emits no new
    /// Stop, so forgetting its intent would strand the completion ladder.
    pub(super) fn nudge_queued_a_probe(outcome: &StopOutcome) -> bool {
        match outcome {
            StopOutcome::AwaitingInput
            | StopOutcome::AwaitingRunDoneDeclaration { .. }
            | StopOutcome::StalePr { .. }
            | StopOutcome::EmptyDiffPr { .. } => true,
            StopOutcome::RemoteCollectionFailed { .. }
            | StopOutcome::UnknownExecution
            | StopOutcome::AlreadyTerminal
            | StopOutcome::SupersededInWorkspace
            | StopOutcome::NoWorkspace
            | StopOutcome::DetectorFailed
            | StopOutcome::RunningNoStagedPr
            | StopOutcome::PrDetected { .. }
            | StopOutcome::PrMerged { .. }
            | StopOutcome::NudgeBreakerParked { .. }
            | StopOutcome::NudgeDebounced
            | StopOutcome::EscalationPending { .. }
            | StopOutcome::BuildWaitPending { .. }
            | StopOutcome::BackgroundChildrenPending { .. }
            | StopOutcome::Held { .. }
            | StopOutcome::WorkerWaitPending { .. }
            | StopOutcome::SignalAlreadyCleared { .. }
            | StopOutcome::DeliverableSatisfied { .. }
            | StopOutcome::RunUndeclaredParked { .. }
            | StopOutcome::FlakyRetriggered { .. }
            | StopOutcome::AutomationTriage { .. }
            | StopOutcome::AnswerAgent { .. }
            | StopOutcome::Progression
            | StopOutcome::ReviewGuide { .. }
            | StopOutcome::ReviewerEnqueued { .. }
            | StopOutcome::ReviewPassCompleted { .. }
            | StopOutcome::ReviewPassAwaitingResult
            | StopOutcome::ReviewPassRevisionCreated { .. }
            | StopOutcome::NoChangesNeeded { .. }
            | StopOutcome::DriverTerminalError { .. }
            | StopOutcome::ProviderLimitRequeued { .. }
            | StopOutcome::DbError
            | StopOutcome::DeferredForProbeTurn
            | StopOutcome::RunDoneDeclaredWithoutDelivery { .. }
            | StopOutcome::WaitingPrerequisites
            | StopOutcome::ConflictDeliveryUnverified { .. }
            | StopOutcome::ForeignPrRefused { .. }
            | StopOutcome::MergedUnsupportedBaseRefused { .. }
            | StopOutcome::PrBaseRefused { .. } => false,
        }
    }

    /// Execution ids whose Stop-boundary nudge is currently suppressed by
    /// delegated background work. The merge poller includes these in every
    /// recurring pass so the horizon is enforced without another Stop.
    pub(crate) fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        self.drop_disabled_recovery_intents();
        let mut ids = self.background_children_tracker.execution_ids();
        for id in self.owed_nudge_execution_ids() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        // Read from the database so the limit on a signal hold is enforced
        // with no further Stop, including after an engine restart.
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG)
        {
            match self.work_db.executions_held_by_worker_signal() {
                Ok(held) => {
                    for id in held {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                }
                Err(err) => tracing::warn!(?err, "signal hold: could not list held executions"),
            }
        }
        ids
    }

    /// Re-evaluate one previously suppressed nudge from the recurring merge
    /// poller. Replays the exact probe/fingerprint/bound-PR context captured at
    /// Stop, so revision nudges remain revision nudges and no-PR nudges remain
    /// no-PR nudges. Returns `None` when the execution has moved on.
    pub(crate) async fn recheck_background_nudge(&self, execution_id: &str) -> Option<StopOutcome> {
        self.drop_disabled_recovery_intents();
        if let Some(outcome) = self.hold_for_expired_wait(execution_id) {
            return Some(outcome);
        }
        if let Ok(execution) = self.work_db.get_execution(execution_id)
            && let Some(outcome) = self.settle_worker_signal(&execution, false).await
        {
            return Some(outcome);
        }
        if let ControlFlow::Break(outcome) = self.recheck_owed_nudge(execution_id) {
            return outcome;
        }
        let intent = self.background_children_tracker.intent(execution_id)?;
        // Declaration questions must re-enter their silence and Stop gate;
        // replaying a held generic nudge would bypass both and interrupt.
        if matches!(intent.proceed_outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }) {
            let execution = self.work_db.get_execution(execution_id).ok()?;
            if !execution.status.is_live() {
                self.background_children_tracker.forget(execution_id);
                return None;
            }
            if self
                .work_db
                .execution_run_done_outcome(execution_id)
                .ok()
                .flatten()
                .is_some()
            {
                self.background_children_tracker.forget(execution_id);
                return Some(Box::pin(self.recheck_for_pr(execution_id)).await);
            }
            return Some(
                self.await_run_done_declaration(&execution, intent.bound_pr_url.as_deref()?, false)
                    .await,
            );
        }
        // Did the worker run a tool since this intent was recorded? Only a
        // POSITIVE answer counts: both the recorded and the current
        // watermark must be present and differ. A current watermark of
        // `None` is "no hook-only evidence available right now" (e.g. the
        // registry entry momentarily turned terminal or was re-registered) —
        // not proof the worker resumed — so it must never on its own be read
        // as activity. Treating a `None` as activity is the fail-closed bug
        // this check exists to avoid: it would strand a worker that never
        // resumed by discarding the one record that lets it be rechecked
        // again.
        let current_watermark = self.background_activity_probe.activity_watermark(execution_id);
        let worker_ran_a_tool_since_hold = match (intent.activity_watermark.as_deref(), current_watermark.as_deref()) {
            (Some(recorded), Some(current)) => recorded != current,
            _ => false,
        };
        if worker_ran_a_tool_since_hold {
            match intent.hold {
                // The suppression was a bet that the worker would resume on
                // its own once its delegated children reported back. It did.
                // The bet paid off, so the held nudge is moot: retire it.
                NudgeHold::BackgroundChildren => {
                    tracing::debug!(
                        execution_id,
                        "auto-nudge: recurring background-child recheck retired after worker hook activity resumed"
                    );
                    self.background_children_tracker.forget(execution_id);
                    return None;
                }
                // A debounce is NOT a bet on resumption — it is a pacing
                // delay on a decision already taken at a real turn boundary.
                // Tool activity means the worker is doing something right
                // now, which is a good reason to hold the nudge one more
                // interval rather than talk over live work, but it is not a
                // reason to destroy the record: if the worker goes quiet
                // again (the exact stall this exists to break) the intent is
                // the only thing left that can re-drive it. So re-record
                // against the CURRENT watermark and defer — activity defers,
                // quiescence advances.
                //
                // A nudge still awaiting delivery defers the same way: the
                // worker is busy, so the boundary that carries a queued nudge
                // is coming, and the record must survive until the nudge is
                // known to have arrived.
                NudgeHold::Debounced | NudgeHold::WorkerWait | NudgeHold::AwaitingDelivery | NudgeHold::BuildWait => {
                    tracing::debug!(
                        execution_id,
                        hold = ?intent.hold,
                        "auto-nudge: held nudge deferred another interval — worker ran a tool \
                         since the hold; re-recording the intent against the new watermark rather \
                         than retiring it",
                    );
                    self.background_children_tracker.record_intent(
                        execution_id,
                        BackgroundNudgeIntent {
                            activity_watermark: current_watermark,
                            ..intent
                        },
                    );
                    return Some(StopOutcome::NudgeDebounced);
                }
            }
        }
        // Accept any live post-Stop status. Pane-spawned workers park in
        // `Running` (`RunWaitState::WorkerPaneAlive`), not `WaitingHuman`;
        // restricting recheck to `WaitingHuman` alone dropped every intent
        // on the first recurring sweep (CI: `engine_lib_test` shards 1/9).
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) if execution.status.is_live() => execution,
            Ok(_) => {
                self.background_children_tracker.forget(execution_id);
                return None;
            }
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "auto-nudge: recurring background-child recheck could not load execution; \
                     will retry on the next sweep"
                );
                return None;
            }
        };

        // A retained produce-a-PR intent is a snapshot of the moment it was
        // recorded. If a PR has since been staged or bound, replaying that
        // snapshot would act on a "no PR" premise current state contradicts
        // (incident-009: a quiet merge-poller sweep tripped the breaker
        // after the worker had already opened a verified PR). Re-derive
        // from current state before any delivery/nudge_or_park work.
        if intent.fingerprint == NO_PR_FINGERPRINT {
            match self.redirect_stale_no_pr_intent(&execution).await {
                StaleNoPr::StillNoPr => {}
                StaleNoPr::Handled(outcome) => return outcome,
            }
        } else if Self::is_pre_push_unpublished_fingerprint(&intent.fingerprint)
            && self.execution_has_published_push_evidence(&execution)
        {
            return self.redirect_stale_pre_push_revision_intent(&execution).await;
        }

        // Consult the probe and horizon directly first. When the outcome is
        // unchanged from the last pass (still delegated descendants, still
        // inside the horizon), return the same `BackgroundChildrenPending`
        // without re-reading the transcript or re-publishing the
        // invalidation event — a long-running delegated subagent would
        // otherwise produce a steady stream of duplicate publishes and log
        // lines every sweep for the entire horizon. Only fall through to
        // the full `nudge_or_park` path (which does that IO) once the
        // outcome actually might have changed: the child exited or the
        // horizon elapsed. An owed refusal is not held by background
        // processes, so it skips this check.
        let replaying_refusal = self
            .owed_refusal(execution_id, &intent.fingerprint)
            .is_some_and(|owed| owed.fingerprint == intent.fingerprint);
        if !replaying_refusal
            && let Ok(descendant_count) = self
                .background_activity_probe
                .live_delegated_descendant_count(execution_id)
            && descendant_count > 0
            && let BuildWaitDecision::Suppress { waited_secs } = self.background_children_tracker.record(
                execution_id,
                boss_engine_utils::epoch_time::now_epoch_secs(),
                self.background_children_horizon_secs,
            )
        {
            tracing::debug!(
                execution_id,
                descendant_count,
                waited_secs,
                "auto-nudge: recurring background-child recheck unchanged — still suppressed, \
                 no republish"
            );
            return Some(StopOutcome::BackgroundChildrenPending {
                descendant_count,
                waited_secs,
            });
        }

        let hold = intent.hold;
        let wait = if hold == NudgeHold::WorkerWait {
            match self.active_completion_wait(execution_id) {
                Ok(wait) => wait,
                Err(err) => {
                    tracing::error!(execution_id, ?err, "could not recheck durable wait");
                    return Some(StopOutcome::DbError);
                }
            }
        } else {
            None
        };
        if let Some(wait) = wait {
            tracing::debug!(
                execution_id,
                expires_at_epoch = wait.expires_at_epoch,
                "auto-nudge: recurring wait recheck unchanged — still suppressed, no republish"
            );
            return Some(StopOutcome::WorkerWaitPending {
                reason: wait.reason,
                expires_at_epoch: wait.expires_at_epoch,
            });
        }
        // A `Debounced` hold re-driven while the worker is mid-turn (e.g. a
        // single long tool call such as `bazel test`) must not advance the
        // ladder. `activity_watermark` only moves on PostToolUse, so it is
        // frozen for the whole in-flight call — without this guard the
        // retention path would treat that freeze as quiescence, advance the
        // breaker on every sweep, and eventually park/terminalize a worker
        // that is still genuinely working. Same signal the staged-PR reap
        // path uses; returns false when no registry is wired, so unit tests
        // that do not model live activity are unaffected.
        let mid_turn = self.observed_mid_turn(execution_id);
        if mid_turn
            && matches!(
                hold,
                NudgeHold::Debounced | NudgeHold::WorkerWait | NudgeHold::AwaitingDelivery | NudgeHold::BuildWait
            )
        {
            tracing::debug!(
                execution_id,
                "auto-nudge: debounced nudge deferred another interval — worker is mid-turn \
                 (in-flight tool); re-recording the intent rather than advancing the ladder",
            );
            self.background_children_tracker.record_intent(
                execution_id,
                BackgroundNudgeIntent {
                    activity_watermark: current_watermark,
                    ..intent
                },
            );
            return Some(StopOutcome::NudgeDebounced);
        }
        // What became of the previous nudge decides what this pass may do.
        match (hold, self.probe_queuer.nudge_delivery(execution_id)) {
            // Not shown to the worker yet, and past the point where it could
            // still be on its way: every attempt to write it is failing. Give
            // it up as a failed delivery, so a pane that cannot be written to
            // still ends the attempt instead of holding the ladder forever.
            (_, NudgeDelivery::Pending { nudge_id }) if !mid_turn && self.give_up_overdue_nudge(execution_id) => {
                if !self.worker_is_alive_and_making_progress(execution_id)
                    && let Some(outcome) = self
                        .try_requeue_undeliverable_nudge_for_provider_limit(&execution, OVERDUE_NUDGE_DETAIL)
                        .await
                {
                    return Some(outcome);
                }
                let failures = self.nudge_breaker.settle_undelivered(execution_id, &nudge_id, true);
                tracing::warn!(
                    execution_id,
                    nudge_id,
                    consecutive_delivery_failures = failures,
                    max = self.max_unproductive_nudges,
                    "auto-nudge: the previous nudge could not be written within the delivery deadline; \
                     withdrawn and counted as a delivery failure",
                );
                if failures >= self.max_unproductive_nudges {
                    if self.worker_is_alive_and_making_progress(execution_id) {
                        return Some(
                            self.surface_undeliverable_nudges_without_failing(
                                &execution,
                                failures,
                                OVERDUE_NUDGE_DETAIL,
                            )
                            .await,
                        );
                    }
                    return Some(
                        self.fail_for_undeliverable_nudges(
                            &execution,
                            failures,
                            intent.bound_pr_url.as_deref(),
                            OVERDUE_NUDGE_DETAIL,
                        )
                        .await,
                    );
                }
                // Under the bound: `nudge_or_park` issues the replacement.
            }
            // Not shown to the worker yet. Issuing another would stack it
            // behind the first and count a nudge nobody received, so hold
            // the ladder where it is. An idle worker emits no hook to carry
            // a queued probe, so ask for delivery again; a busy one reaches
            // a boundary on its own.
            (_, NudgeDelivery::Pending { .. }) => {
                if !mid_turn {
                    self.probe_queuer.deliver_queued_probes_now(execution_id);
                }
                tracing::debug!(
                    execution_id,
                    ?hold,
                    mid_turn,
                    "auto-nudge: held — the previous nudge has not reached the worker yet; ladder not \
                     advanced, delivery requested again",
                );
                self.background_children_tracker.record_intent(
                    execution_id,
                    BackgroundNudgeIntent {
                        activity_watermark: current_watermark,
                        ..intent
                    },
                );
                return Some(StopOutcome::NudgeDebounced);
            }
            // The boundary-path nudge arrived, so the worker's reply produces
            // the Stop that re-evaluates from scratch. Nothing left to watch.
            (NudgeHold::AwaitingDelivery, NudgeDelivery::Settled) => {
                self.background_children_tracker.forget_intent(execution_id);
                return None;
            }
            // Arrived on a sweep-driven ladder, or never arrived at all:
            // `nudge_or_park` settles it and decides the next step.
            _ => {}
        }
        let replay = intent.clone();
        let recovery = intent.recovery;
        // Re-check immediately before replay: a PR can land between the
        // live-row load above and this call. A produce-a-PR replay must
        // never act on a stale "no PR" premise.
        if replay.fingerprint == NO_PR_FINGERPRINT {
            match self.redirect_stale_no_pr_intent(&execution).await {
                StaleNoPr::StillNoPr => {}
                StaleNoPr::Handled(outcome) => return outcome,
            }
        } else if Self::is_pre_push_unpublished_fingerprint(&replay.fingerprint)
            && self.execution_has_published_push_evidence(&execution)
        {
            return self.redirect_stale_pre_push_revision_intent(&execution).await;
        }
        let outcome = self
            .nudge_or_park(
                &execution,
                &intent.probe_text,
                &intent.fingerprint,
                intent.bound_pr_url.as_deref(),
                intent.proceed_outcome,
            )
            .await;
        // `nudge_or_park` has already recorded or dropped the intent for its
        // own outcome; a nudge it issued is tracked as `AwaitingDelivery`.
        //
        // A `Debounced` hold re-driven from here must survive its own
        // successful nudge with its tag intact. `AwaitingDelivery` is retired
        // once the nudge arrives, which is correct on the Stop path — the
        // worker was handed a probe on a live boundary and its reply
        // produces the next Stop. It is wrong here: this execution reached
        // this path precisely because it emits no further Stops, so dropping
        // the record after one sweep-driven nudge puts the ladder straight
        // back into the absorbing state, one rung higher. Re-record so each
        // subsequent pass can advance it, all the way to the breaker's own
        // terminal.
        //
        // Gated on `nudge_queued_a_probe`, not merely "not parked":
        // suppression outcomes (BackgroundChildrenPending, BuildWaitPending,
        // …) may themselves have recorded a different hold tag, and
        // re-writing `..replay` (which still carries `Debounced`) would
        // clobber that tag. `NudgeDebounced` is already re-recorded by
        // `nudge_or_park` itself. Only a probe that actually advanced the
        // ladder needs the retention re-record.
        // An expired `WorkerWait` hold reaches here by the same route (the
        // wait lapsed while the worker sat idle, so no further Stop is
        // coming) and needs the same retention; the retained intent keeps its
        // `WorkerWait` tag, so a fresh declaration still suppresses it.
        // An expired `BuildWait` hold is in the same position; it carries on as
        // an ordinary debounced ladder.
        let retained_hold = matches!(
            hold,
            NudgeHold::Debounced | NudgeHold::WorkerWait | NudgeHold::BuildWait
        );
        if retained_hold && Self::nudge_queued_a_probe(&outcome) {
            self.background_children_tracker.record_intent(
                execution_id,
                BackgroundNudgeIntent {
                    activity_watermark: self.background_activity_probe.activity_watermark(execution_id),
                    hold: if hold == NudgeHold::BuildWait {
                        NudgeHold::Debounced
                    } else {
                        hold
                    },
                    ..replay
                },
            );
        }
        // Whatever replaced a recovery intent is still this feature's retry.
        if recovery {
            self.background_children_tracker.mark_recovery(execution_id);
        }
        if Self::nudge_queued_a_probe(&outcome) {
            // A probe queued from here has no Stop fan-out to ride out on:
            // `dispatch_probe_on_stop` / `dispatch_probe_on_post_tool_use`
            // only run on a worker hook event, and this whole path exists
            // precisely because no further hook is coming. Without an
            // explicit delivery the probe sits in the FIFO forever. The
            // delivery gate keeps such a probe from being counted, and asks
            // again on every pass until it lands or is settled as failed.
            self.probe_queuer.deliver_queued_probes_now(execution_id);
            if retained_hold {
                NUDGE_LADDER_SWEEP_ADVANCED.inc(&self.metrics);
                tracing::warn!(
                    execution_id,
                    work_item_id = %execution.work_item_id,
                    kind = %execution.kind,
                    fingerprint = %intent.fingerprint,
                    "auto-nudge: recurring sweep advanced a DEBOUNCED nudge ladder — the worker \
                     went quiet at a boundary whose decision was withheld for pacing, so no Stop \
                     was ever going to advance it. Out-of-band delivery to the pane has been \
                     requested; the bounded nudge/park ladder now proceeds to its terminal.",
                );
            }
        }
        Some(outcome)
    }

    /// Whether the nudge outstanding for `execution_id` has gone unshown past
    /// [`NUDGE_DELIVERY_DEADLINE`], and was taken back. `false` leaves
    /// everything as it was, including for a nudge the queuer would not
    /// withdraw because its write is already under way.
    fn give_up_overdue_nudge(&self, execution_id: &str) -> bool {
        let withdrawn = self
            .nudge_breaker
            .since_last_nudge(execution_id, (self.now_fn)())
            .is_some_and(|waited| waited >= NUDGE_DELIVERY_DEADLINE)
            && self.probe_queuer.withdraw_nudge(execution_id, OVERDUE_NUDGE_DETAIL);
        if withdrawn {
            self.requeue_owed_nudge(execution_id);
        }
        withdrawn
    }

    /// Fail an unproductive attempt, releasing its slot and recording a visible
    /// task failure before any terminal event can trigger orphan recovery.
    pub(crate) async fn fail_for_unproductive_nudges(
        &self,
        execution: &crate::work::WorkExecution,
        nudge_count: u32,
        bound_pr_url: Option<&str>,
        detail: &str,
    ) -> StopOutcome {
        let reason = format!(
            "Execution `{}` failed: auto-nudge circuit breaker stopped the attempt after \
             {nudge_count} nudges: {detail}. {} No automatic replacement will be started.",
            execution.id,
            Self::pr_clause(self.pr_url_for_failure_clause(execution, bound_pr_url).as_deref()),
        );
        self.fail_nudge_ladder(execution, reason, "Worker failed: auto-nudge loop bounded")
            .await
    }

    /// Whether `execution_id` is currently mid-turn (`Working`) or has executed
    /// tools since the most recent nudge was queued — positive evidence that the
    /// worker is alive and making progress, so delivery bookkeeping must never
    /// tear down its execution or workspace.
    fn worker_is_alive_and_making_progress(&self, execution_id: &str) -> bool {
        if self.observed_mid_turn(execution_id) {
            return true;
        }
        let recorded = self.nudge_breaker.activity_watermark_at_nudge(execution_id);
        let current = self.background_activity_probe.activity_watermark(execution_id);
        matches!((recorded.as_deref(), current.as_deref()), (Some(r), Some(c)) if r != c)
    }

    fn driver_slug_for_provider_limit(&self, execution: &crate::work::WorkExecution) -> Option<String> {
        if let Ok(Some(slug)) = self.work_db.launched_driver_slug(&execution.id)
            && !slug.trim().is_empty()
        {
            return Some(slug);
        }
        if let Some(slug) = execution.driver.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(slug.to_owned());
        }
        crate::driver_transcript::driver_for_spawned_execution(&self.work_db, &execution.id)
            .map(|driver| driver.descriptor().name.to_owned())
    }

    /// When auto-nudge delivery fails on a parked, non-progressing worker whose
    /// driver is already held for quota exhaustion (or whose delivery failure
    /// detail itself carries a quota-exhausted provider signal), classify the
    /// stopped run as provider-limited and requeue it rather than charging
    /// undeliverable nudges against the attempt.
    async fn try_requeue_undeliverable_nudge_for_provider_limit(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
    ) -> Option<StopOutcome> {
        if !self
            .feature_flags
            .is_enabled(crate::feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
        {
            return None;
        }
        let driver_slug = self.driver_slug_for_provider_limit(execution)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let detail_signal = crate::driver_transcript::driver_for_spawned_execution(&self.work_db, &execution.id)
            .and_then(|driver| driver.extract_provider_limit(detail, now))
            .filter(|signal| signal.worker_error_class(now) == crate::driver::WorkerErrorClass::QuotaExhausted);
        let (signal, from_existing_hold) = match detail_signal {
            Some(signal) => (signal, false),
            None => match self
                .work_db
                .active_driver_quota_exhaustion_signal(&driver_slug, &execution.id, now)
            {
                Ok(Some(signal)) => (signal, true),
                Ok(None) => return None,
                Err(err) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        driver = %driver_slug,
                        ?err,
                        "auto-nudge: could not check driver quota exhaustion after failed nudge delivery",
                    );
                    return None;
                }
            },
        };
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            driver = %driver_slug,
            provider_message = %signal.provider_message,
            reset_epoch_s = ?signal.reset_epoch_s,
            from_existing_hold,
            delivery_failure = detail,
            "auto-nudge: nudge delivery failed while driver is quota-exhausted; classifying run as \
             stopped by a provider limit and requeuing",
        );
        if from_existing_hold {
            self.try_requeue_live_provider_limited_from_existing_hold(&execution.id, &driver_slug, signal, now)
                .await
        } else {
            self.try_requeue_live_provider_limited(&execution.id, &driver_slug, signal, now)
                .await
        }
    }

    /// Surface repeated auto-nudge delivery failures for a worker that is still
    /// alive and making progress without failing the execution or discarding
    /// its workspace.
    async fn surface_undeliverable_nudges_without_failing(
        &self,
        execution: &crate::work::WorkExecution,
        failures: u32,
        detail: &str,
    ) -> StopOutcome {
        let body = format!(
            "Auto-nudge delivery failed {failures} times in a row for live execution `{}` \
             (last delivery failure: {detail}), while the worker is still active and making \
             progress. The execution and its in-progress workspace were kept alive rather than \
             failed for delivery bookkeeping.",
            execution.id,
        );
        tracing::warn!(
            execution_id = %execution.id,
            failures,
            detail,
            "auto-nudge: delivery failed repeatedly while worker is alive and making progress; \
             raising attention without failing the execution or releasing its workspace",
        );
        let already_filed = self
            .work_db
            .reraise_open_execution_attention(&execution.id, NUDGE_BREAKER_ATTENTION_KIND)
            .unwrap_or(None)
            .is_some();
        if !already_filed
            && let Err(err) = self
                .file_execution_attention(
                    execution,
                    NUDGE_BREAKER_ATTENTION_KIND,
                    "Auto-nudges could not be delivered to live worker",
                    body,
                )
                .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "nudge breaker: failed to file non-fatal delivery attention item",
            );
        }
        StopOutcome::NudgeDebounced
    }

    /// Fail an attempt whose nudges keep failing to arrive.
    ///
    /// The same terminal as [`Self::fail_for_unproductive_nudges`], reached
    /// for the opposite reason, and worded so the two cannot be confused: a
    /// worker that was shown nothing has not been unresponsive, and reporting
    /// "no new commit, PR, or state change" for it would send whoever reads
    /// the failure to the worker's transcript instead of to its pane.
    /// `detail` is the last delivery failure, as the delivery path recorded
    /// it.
    ///
    /// Only reached for a worker showing no sign of life: one that is mid-turn
    /// or has run tools since the nudge is surfaced by
    /// [`Self::surface_undeliverable_nudges_without_failing`] instead. The
    /// failure teardown still preserves the workspace's uncommitted work for
    /// the next attempt to resume.
    async fn fail_for_undeliverable_nudges(
        &self,
        execution: &crate::work::WorkExecution,
        failures: u32,
        bound_pr_url: Option<&str>,
        detail: &str,
    ) -> StopOutcome {
        let reason = format!(
            "Execution `{}` failed: auto-nudge delivery failed {failures} times in a row, so the \
             worker was never shown those nudges and had no chance to answer them. Last delivery \
             failure: {detail}. This is a delivery failure, not an unresponsive worker. {} No \
             automatic replacement will be started.",
            execution.id,
            Self::pr_clause(self.pr_url_for_failure_clause(execution, bound_pr_url).as_deref()),
        );
        self.fail_nudge_ladder(execution, reason, "Worker failed: auto-nudges could not be delivered")
            .await
    }

    fn pr_clause(bound_pr_url: Option<&str>) -> String {
        match bound_pr_url {
            Some(url) => format!("A PR already exists for this work: {url}."),
            None => "No PR was produced.".to_owned(),
        }
    }

    /// PR URL used in a breaker-trip failure sentence. Prefers current
    /// engine state (staged cache, then the bound work-item/execution URL)
    /// over a replayed argument, so a trip after a PR was opened never
    /// claims "No PR was produced".
    fn pr_url_for_failure_clause(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: Option<&str>,
    ) -> Option<String> {
        self.staged_pr_urls
            .get(&execution.id)
            .or_else(|| self.resolve_bound_pr_url(execution))
            .or_else(|| bound_pr_url.map(str::to_owned))
    }

    /// A staged or bound PR is the progress [`NO_PR_FINGERPRINT`] exists to
    /// detect. Drop any retained produce-a-PR intent and reset that breaker
    /// entry so a later quiet sweep cannot replay it. Leaves a later,
    /// unrelated cycle (run-done backstop, push-to-existing) intact.
    pub(super) fn retire_produce_pr_nudge(&self, execution_id: &str) {
        if self
            .background_children_tracker
            .intent(execution_id)
            .is_some_and(|intent| intent.fingerprint == NO_PR_FINGERPRINT)
        {
            self.background_children_tracker.forget_intent(execution_id);
        }
        self.drop_owed_nudge_matching(execution_id, NO_PR_FINGERPRINT);
        self.nudge_breaker
            .forget_if_fingerprint(execution_id, NO_PR_FINGERPRINT);
    }

    pub(super) fn is_pre_push_unpublished_fingerprint(fingerprint: &str) -> bool {
        fingerprint.starts_with("nocontribution:")
            || fingerprint.starts_with("push_existing:")
            || fingerprint.starts_with("completion-inconclusive:")
    }

    pub(super) fn execution_has_published_push_evidence(&self, execution: &crate::work::WorkExecution) -> bool {
        self.verified_push_evidence_enabled()
            && (self
                .staged_pr_urls
                .get_entry(&execution.id)
                .is_some_and(|entry| entry.finalization_armed)
                || self.work_db.execution_has_verified_push(&execution.id).unwrap_or(false))
    }

    /// Retire any retained pre-push revision nudge ("you haven't pushed to the
    /// PR yet") once the engine has verified push evidence for `execution_id`,
    /// so a later quiet sweep cannot trip `fail_for_unproductive_nudges` on a
    /// stale pre-push premise.
    pub(super) fn retire_pre_push_unpublished_nudge(&self, execution_id: &str) {
        if !self.verified_push_evidence_enabled() {
            return;
        }
        let Some(fingerprint) = self
            .background_children_tracker
            .intent(execution_id)
            .map(|intent| intent.fingerprint)
            .filter(|fp| Self::is_pre_push_unpublished_fingerprint(fp))
        else {
            return;
        };
        self.background_children_tracker.forget_intent(execution_id);
        self.drop_owed_nudge_matching(execution_id, &fingerprint);
        self.nudge_breaker.forget_if_fingerprint(execution_id, &fingerprint);
    }

    async fn redirect_stale_pre_push_revision_intent(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> Option<StopOutcome> {
        self.retire_pre_push_unpublished_nudge(&execution.id);
        tracing::info!(
            execution_id = %execution.id,
            "auto-nudge: dropping retained pre-push revision intent — push evidence is now recorded",
        );
        if self.feature_flags.worker_terminal_policy().inference_recovery_only {
            return Some(Box::pin(self.recheck_for_pr(&execution.id)).await);
        }
        if let Some(pr_url) = self.resolve_bound_pr_url(execution)
            && matches!(self.work_db.execution_run_done_outcome(&execution.id), Ok(None))
        {
            return Some(self.await_run_done_declaration(execution, &pr_url, false).await);
        }
        None
    }

    /// If a retained produce-a-PR intent is contradicted by a verified
    /// staged or bound PR, retire it and follow the staged-PR / run-done
    /// path instead of replaying.
    async fn redirect_stale_no_pr_intent(&self, execution: &crate::work::WorkExecution) -> StaleNoPr {
        let Some(pr_url) = self.current_verified_or_bound_pr_url(execution).await else {
            return StaleNoPr::StillNoPr;
        };
        self.retire_produce_pr_nudge(&execution.id);
        tracing::info!(
            execution_id = %execution.id,
            pr_url = %pr_url,
            "auto-nudge: dropping retained produce-a-PR intent — a PR is now staged or bound",
        );
        if self.feature_flags.worker_terminal_policy().inference_recovery_only {
            // PR discovery retires the stale nudge, but only the validated
            // shared decision can authorize recovery or retain a declaration
            // ask. Re-enter it instead of dropping the recurring intent.
            return StaleNoPr::Handled(Some(Box::pin(self.recheck_for_pr(&execution.id)).await));
        }
        if execution.kind != ExecutionKind::RevisionImplementation
            && !self.primary_staged_url_may_finalize(&execution.id, &pr_url, crate::recovery::RecoverySource::Poller)
        {
            return StaleNoPr::Handled(Some(self.await_run_done_declaration(execution, &pr_url, false).await));
        }
        // Declaration already present: finalization belongs to
        // `recheck_for_pr`. Do not replay.
        StaleNoPr::Handled(None)
    }

    /// Verified staged PR URL, else the work-item/execution bound URL.
    /// Unverified staged candidates are not progress: they may be a
    /// captured URL from an unrelated `gh pr view`.
    async fn current_verified_or_bound_pr_url(&self, execution: &crate::work::WorkExecution) -> Option<String> {
        if let Some(url) = self
            .verified_staged_pr_url(&execution.id, execution, "background-nudge-recheck")
            .await
        {
            return Some(url);
        }
        self.resolve_bound_pr_url(execution)
    }

    /// Terminal shared by both ways the nudge ladder ends an attempt: commit
    /// the failure with `reason`, then file one attention item for it.
    async fn fail_nudge_ladder(
        &self,
        execution: &crate::work::WorkExecution,
        reason: String,
        attention_title: &str,
    ) -> StopOutcome {
        if !self
            .finalize_worker_failure(execution, &reason, WorkerFailureBasis::NudgeBreaker)
            .await
        {
            return StopOutcome::DbError;
        }

        // Deduplicate: only one open attention item of this kind per
        // execution, so repeated Stops after the breaker trips don't
        // pile up identical items. Deduping *stamps* the existing row's
        // `last_raised_at` rather than merely observing it: the kind is
        // `ClearedBy::WorkResumed`, and a breaker that trips again while its
        // first row is still open must not then be resolved by a run that
        // started before the current trip.
        let already_filed = self
            .work_db
            .reraise_open_execution_attention(&execution.id, NUDGE_BREAKER_ATTENTION_KIND)
            .unwrap_or(None)
            .is_some();
        if !already_filed
            && let Err(err) = self
                .file_execution_attention(execution, NUDGE_BREAKER_ATTENTION_KIND, attention_title, reason.clone())
                .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "nudge breaker: failed to file attention item; task failure remains visible"
            );
        }

        StopOutcome::NudgeBreakerParked { reason }
    }

    /// Fail a worker whose pane is owned by an approval or trust dialog.
    ///
    /// A `progression` run is failed on its own row and nothing else: the work
    /// item it is bound to is the stuck item it was inspecting, which a
    /// failure of the inspector must not block, annotate or raise attention
    /// on. The failed run still counts toward that item's
    /// infrastructure-failure cap, like any other progression failure.
    pub async fn fail_blocking_dialog(&self, run_id: &str, detail: &str) -> anyhow::Result<()> {
        let execution = self.work_db.get_execution(run_id)?;
        if execution.kind == ExecutionKind::Progression {
            if execution.status.is_terminal() {
                return Ok(());
            }
            // A failed write returns before any teardown, so the caller still
            // owns the worker and can retry the write before releasing it.
            let outcome = self
                .finalize_progression_run(&execution, Some(format!("progression: {detail}")), true)
                .await;
            anyhow::ensure!(
                !matches!(outcome, StopOutcome::DbError) && self.work_db.get_execution(run_id)?.status.is_terminal(),
                "could not persist blocking-dialog failure for progression run {run_id}"
            );
            return Ok(());
        }
        anyhow::ensure!(
            self.finalize_worker_failure(&execution, detail, WorkerFailureBasis::BlockingDialogOnScreen)
                .await,
            "could not persist blocking-dialog failure for {run_id}"
        );
        Ok(())
    }

    /// Surface and fail a design (or design-revision) execution when a resolved
    /// project-plan editorial review result cannot be delivered to the live
    /// worker, releasing its pane and workspace lease so the worker never sits
    /// waiting idle.
    pub async fn fail_for_undeliverable_project_plan_review(&self, run_id: &str, detail: &str) -> bool {
        let Ok(execution) = self.work_db.get_execution(run_id) else {
            return false;
        };
        if execution.status.is_terminal() {
            return false;
        }
        let reason = format!(
            "Execution `{}` stuck: project-plan editorial review result could not be delivered to \
             the worker ({detail}). Failing the stuck run and releasing its slot so the worker \
             does not sit waiting idle. {}",
            execution.id,
            Self::pr_clause(
                self.pr_url_for_failure_clause(&execution, execution.pr_url.as_deref())
                    .as_deref()
            ),
        );
        !matches!(
            self.fail_nudge_ladder(
                &execution,
                reason,
                "Design worker stuck: project-plan review result could not be delivered",
            )
            .await,
            StopOutcome::DbError
        )
    }

    /// Commit the durable failure before resource teardown and publication.
    /// A database error must not be reported to the caller as successful completion.
    pub(super) async fn finalize_worker_failure(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        basis: WorkerFailureBasis,
    ) -> bool {
        self.finalize_worker_failure_or_question(execution, detail, None, basis)
            .await
    }

    pub(super) async fn finalize_worker_failure_or_question(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        question: Option<&boss_protocol::OperatorQuestion>,
        basis: WorkerFailureBasis,
    ) -> bool {
        self.finalize_worker_failure_or_question_with_gatekeeper(execution, detail, question, basis, false)
            .await
    }

    pub(super) async fn finalize_worker_failure_or_question_with_gatekeeper(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        question: Option<&boss_protocol::OperatorQuestion>,
        basis: WorkerFailureBasis,
        route_bare_blocked_to_gatekeeper: bool,
    ) -> bool {
        // Captured before `record_worker_failure` below nulls
        // `workspace_path` in the same transaction that terminalizes the
        // execution — this path terminalizes a live execution, so it
        // owns driver teardown.
        let workspace_path = execution.workspace_path.clone();
        // Marked before the terminalizing write — see `super::teardown`.
        let teardown = self.begin_teardown(&execution.id);
        let prerequisite_wait = match self.work_db.execution_run_done_outcome(&execution.id) {
            Ok(outcome) => outcome == Some(boss_protocol::RunDoneOutcome::WaitingPrerequisites),
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "worker stop: declaration lookup failed");
                return false;
            }
        };
        let recorded = if prerequisite_wait {
            self.work_db.record_prerequisite_wait(&execution.id)
        } else {
            match question {
                Some(question) => self
                    .work_db
                    .record_worker_awaiting_operator_answer(&execution.id, detail, question),
                None if route_bare_blocked_to_gatekeeper => {
                    self.work_db
                        .record_worker_failure_with_gatekeeper(&execution.id, detail, basis, true)
                }
                None => self
                    .work_db
                    .record_worker_failure_with_basis(&execution.id, detail, basis),
            }
        };
        let completion = match recorded {
            Ok(Some(completion)) => completion,
            Ok(None) => return true,
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "worker failure finalize: failed to record",
                );
                return false;
            }
        };
        let (label, event) = if prerequisite_wait {
            ("prerequisite_wait", "prerequisite_wait_finalized")
        } else if question.is_some() {
            ("worker_question", "worker_question_finalized")
        } else {
            ("worker_failure", "worker_failure_finalized")
        };
        self.publisher.publish_attention_batch(&completion.attentions).await;
        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        self.finish_worker_teardown(
            &execution.id,
            &completion.execution.work_item_id,
            completion.released_lease_id.as_deref(),
            workspace_path.as_deref().map(std::path::Path::new),
            label,
            teardown,
        )
        .await;
        let work_item_id = completion.execution.work_item_id.clone();
        self.publisher
            .publish(
                &completion.execution.id,
                &work_item_id,
                completion.execution.status.as_str(),
                event,
            )
            .await;
        match completion.work_item.as_ref() {
            Some(work_item) => {
                let product_id = work_item.product_id().to_string();
                self.publisher
                    .publish_work_item_changed(&product_id, &work_item_id, event)
                    .await;
            }
            None => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %work_item_id,
                    "worker failure finalize: task/chore row missing, skipping work-item-changed publish",
                );
            }
        }
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %work_item_id,
            "worker stop finalized: cube lease and worker slot released after durable state transition",
        );
        if prerequisite_wait {
            self.publisher.kick_scheduler();
        }
        true
    }
}
